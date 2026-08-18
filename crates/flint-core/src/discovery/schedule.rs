//! Running providers in the background, and reporting how each one went (spec §32).
//!
//! The scheduler's whole job is isolation. Providers run concurrently, each on its own blocking
//! thread, and a provider that fails, hangs, or panics is recorded as failed while the others
//! finish and persist normally. Nothing in this file knows what any particular launcher is —
//! that is what makes "Steam discovery fails → other applications still work" a property of the
//! design rather than a promise.
//!
//! Discovery also must not delay the desktop session (spec §15.4): the first scan starts after
//! the core is already serving, and the palette is usable throughout.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, broadcast, mpsc};
use tracing::{debug, error, info, warn};

use super::Provider;
use super::store::{self, ScanDiff};
use crate::db::SharedDatabase;

/// How long one provider may take before the scheduler stops waiting for it.
///
/// Generous, because a first Start-menu walk on a cold cache is not fast. A blocking thread
/// cannot be cancelled, so this bounds the *scan*, not the thread: the straggler finishes in
/// its own time and its result is discarded.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);

/// Backstop rescan interval.
///
/// Long on purpose. Installs and uninstalls arrive through the watchers in [`super::watch`];
/// this only exists to catch what a watcher cannot see, and §15.3 asks for negligible idle
/// CPU rather than a library that is at most a minute stale.
const BACKSTOP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long to wait after a change request before scanning.
///
/// An install writes to the Start menu, the uninstall registry, and a launcher's manifests over
/// several seconds. Coalescing avoids scanning three times for one install.
const REQUEST_DEBOUNCE: Duration = Duration::from_secs(3);

/// How many scan reports queue for a subscriber before the oldest is dropped.
const REPORT_BUFFER: usize = 8;

/// What triggered a scan. Carried into logs and reports so a surprising rescan is explicable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanReason {
    /// The first scan after the core started.
    Startup,
    /// The backstop interval elapsed.
    Backstop,
    /// A watcher saw the machine change (spec §5.3, §9.2).
    Watch { detail: String },
    /// Something asked explicitly — the configuration app, or a test.
    Requested,
}

impl ScanReason {
    fn as_str(&self) -> &str {
        match self {
            Self::Startup => "startup",
            Self::Backstop => "backstop",
            Self::Watch { .. } => "watch",
            Self::Requested => "requested",
        }
    }
}

/// How one provider's scan ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// It ran and its results were persisted.
    Succeeded { items: usize, diff: ScanDiff },
    /// The source is not on this machine. Not a fault (spec §32).
    Unavailable { reason: String },
    /// It ran and failed. `category` comes from [`DiscoveryError::category`].
    Failed { category: String, message: String },
}

impl ScanOutcome {
    #[must_use]
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// The last thing a provider did. Feeds the diagnostics page (spec §23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub id: &'static str,
    pub display_name: &'static str,
    /// `None` until the provider has run once.
    pub last_outcome: Option<ScanOutcome>,
    pub last_duration_ms: Option<u64>,
    pub last_finished_ms: Option<i64>,
    /// Resets on any non-failing outcome. A climbing count is the signal that a launcher has
    /// changed its format (spec §6.2), which is exactly what a support request needs to say.
    pub consecutive_failures: u32,
}

impl ProviderStatus {
    fn new(provider: &dyn Provider) -> Self {
        Self {
            id: provider.id(),
            display_name: provider.display_name(),
            last_outcome: None,
            last_duration_ms: None,
            last_finished_ms: None,
            consecutive_failures: 0,
        }
    }

    fn record(&mut self, outcome: ScanOutcome, duration: Duration, finished_ms: i64) {
        if outcome.is_failure() {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.consecutive_failures = 0;
        }

        self.last_duration_ms = Some(duration.as_millis().min(u128::from(u64::MAX)) as u64);
        self.last_finished_ms = Some(finished_ms);
        self.last_outcome = Some(outcome);
    }
}

/// The result of one full pass over every provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub reason: ScanReason,
    pub duration_ms: u64,
    /// Per provider, keyed by provider id.
    pub outcomes: BTreeMap<&'static str, ScanOutcome>,
}

impl ScanReport {
    /// Whether anything about the library actually changed. Consumers that rebuild state — the
    /// search index in T040 — use this to stay idle when nothing moved.
    #[must_use]
    pub fn changed_the_library(&self) -> bool {
        self.outcomes.values().any(|outcome| match outcome {
            ScanOutcome::Succeeded { diff, .. } => !diff.is_empty(),
            _ => false,
        })
    }

    #[must_use]
    pub fn failures(&self) -> usize {
        self.outcomes
            .values()
            .filter(|outcome| outcome.is_failure())
            .count()
    }
}

/// The set of sources this build can discover from.
///
/// A registry rather than a hard-coded list so a test can run one provider in isolation, and so
/// §35.7's "replaceable independently" stays true at the type level.
#[derive(Debug)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn Provider>>,
}

impl ProviderRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    /// Every provider this build ships.
    #[must_use]
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        for provider in super::default_providers() {
            registry.register_boxed(provider);
        }
        registry
    }

    pub fn register(&mut self, provider: impl Provider + 'static) -> &mut Self {
        self.register_boxed(Box::new(provider))
    }

    pub fn register_boxed(&mut self, provider: Box<dyn Provider>) -> &mut Self {
        self.providers.push(Arc::from(provider));
        self
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared, live view of discovery. Cloneable; every clone talks to the same scheduler.
#[derive(Debug, Clone)]
pub struct DiscoveryHandle {
    status: Arc<Mutex<BTreeMap<&'static str, ProviderStatus>>>,
    requests: mpsc::Sender<ScanReason>,
    reports: broadcast::Sender<ScanReport>,
    /// Signalled after every completed pass, so a test can wait for one without polling.
    completed: Arc<Notify>,
}

impl DiscoveryHandle {
    /// Asks for a scan. Requests within the debounce window collapse into one.
    ///
    /// Never blocks and never fails loudly: if the scheduler is gone, discovery has stopped and
    /// a caller that cannot start it has nothing useful to do about that.
    pub fn request_scan(&self, reason: ScanReason) {
        if self.requests.try_send(reason).is_err() {
            debug!("a scan request was dropped; one is already pending");
        }
    }

    /// Current status of every provider, ordered by id.
    #[must_use]
    pub fn statuses(&self) -> Vec<ProviderStatus> {
        lock(&self.status).values().cloned().collect()
    }

    /// Subscribes to completed scan reports.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ScanReport> {
        self.reports.subscribe()
    }

    /// Waits for the next pass to finish. Used by tests and by the startup path.
    pub async fn wait_for_pass(&self) {
        self.completed.notified().await;
    }
}

/// Starts the background scheduler and returns a handle to it.
///
/// The returned future is the scheduler itself; the caller spawns it. Handing it back rather
/// than spawning internally keeps shutdown in one place — dropping the task stops discovery.
pub fn spawn(
    registry: ProviderRegistry,
    database: SharedDatabase,
) -> (DiscoveryHandle, impl Future<Output = ()> + Send + 'static) {
    let status = Arc::new(Mutex::new(
        registry
            .providers
            .iter()
            .map(|provider| (provider.id(), ProviderStatus::new(provider.as_ref())))
            .collect::<BTreeMap<_, _>>(),
    ));

    // Depth 1: a queued request already covers everything a second one would ask for.
    let (requests, request_rx) = mpsc::channel(1);
    let (reports, _) = broadcast::channel(REPORT_BUFFER);
    let completed = Arc::new(Notify::new());

    let handle = DiscoveryHandle {
        status: Arc::clone(&status),
        requests,
        reports: reports.clone(),
        completed: Arc::clone(&completed),
    };

    let scheduler = Scheduler {
        providers: registry.providers,
        database,
        status,
        reports,
        completed,
    };

    (handle, scheduler.run(request_rx))
}

struct Scheduler {
    providers: Vec<Arc<dyn Provider>>,
    database: SharedDatabase,
    status: Arc<Mutex<BTreeMap<&'static str, ProviderStatus>>>,
    reports: broadcast::Sender<ScanReport>,
    completed: Arc<Notify>,
}

impl Scheduler {
    async fn run(self, mut requests: mpsc::Receiver<ScanReason>) {
        self.scan(ScanReason::Startup).await;

        loop {
            let reason = tokio::select! {
                request = requests.recv() => match request {
                    Some(reason) => reason,
                    // Every handle is gone, so nothing can ask for a scan or read the result.
                    None => {
                        debug!("discovery scheduler stopping: no handles remain");
                        return;
                    }
                },
                () = tokio::time::sleep(BACKSTOP_INTERVAL) => ScanReason::Backstop,
            };

            // Let the burst of writes an install produces settle before reading them.
            if !matches!(reason, ScanReason::Backstop) {
                tokio::time::sleep(REQUEST_DEBOUNCE).await;
                // Anything that arrived while waiting is covered by the scan about to run.
                while requests.try_recv().is_ok() {}
            }

            self.scan(reason).await;
        }
    }

    async fn scan(&self, reason: ScanReason) {
        let started = Instant::now();
        debug!(reason = reason.as_str(), "discovery pass starting");

        let mut running = Vec::with_capacity(self.providers.len());
        for provider in &self.providers {
            let provider = Arc::clone(provider);
            let database = Arc::clone(&self.database);

            // One blocking thread per provider: discovery is registry and filesystem I/O, and
            // the persist happens on the same thread so a result never crosses back only to be
            // handed to another blocking task.
            running.push((
                provider.id(),
                provider.display_name(),
                tokio::task::spawn_blocking(move || scan_one(provider.as_ref(), &database)),
            ));
        }

        let mut outcomes = BTreeMap::new();

        for (id, display_name, task) in running {
            let provider_started = Instant::now();
            let outcome = match tokio::time::timeout(PROVIDER_TIMEOUT, task).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(join_error)) => {
                    // §35.11: one broken source must not take the product with it. A panicking
                    // provider is a bug, but it is recorded and survived rather than propagated.
                    error!(provider = id, %join_error, "a discovery provider panicked");
                    ScanOutcome::Failed {
                        category: "panic".to_owned(),
                        message: format!("{display_name} discovery panicked"),
                    }
                }
                Err(_) => {
                    warn!(
                        provider = id,
                        timeout_s = PROVIDER_TIMEOUT.as_secs(),
                        "a discovery provider did not finish in time"
                    );
                    ScanOutcome::Failed {
                        category: "timeout".to_owned(),
                        message: format!(
                            "{display_name} discovery did not finish within {}s",
                            PROVIDER_TIMEOUT.as_secs()
                        ),
                    }
                }
            };

            log_outcome(id, &outcome);

            if let Some(status) = lock(&self.status).get_mut(id) {
                status.record(outcome.clone(), provider_started.elapsed(), now_ms());
            }

            outcomes.insert(id, outcome);
        }

        let report = ScanReport {
            reason,
            duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            outcomes,
        };

        info!(
            reason = report.reason.as_str(),
            duration_ms = report.duration_ms,
            providers = report.outcomes.len(),
            failures = report.failures(),
            changed = report.changed_the_library(),
            "discovery pass finished"
        );

        // No subscribers yet is normal at startup, not a failure.
        let _ = self.reports.send(report);
        self.completed.notify_waiters();
    }
}

/// Runs one provider and persists what it found. Never panics on a provider's behalf.
fn scan_one(provider: &dyn Provider, database: &SharedDatabase) -> ScanOutcome {
    let items = match provider.discover() {
        Ok(items) => items,
        Err(error) if error.is_unavailable() => {
            return ScanOutcome::Unavailable {
                reason: error.to_string(),
            };
        }
        Err(error) => {
            return ScanOutcome::Failed {
                category: error.category().to_owned(),
                message: error.to_string(),
            };
        }
    };

    let count = items.len();
    let mut db = crate::db::lock(database);

    match store::apply_scan(&mut db, provider.id(), &items, now_ms()) {
        Ok(diff) => ScanOutcome::Succeeded { items: count, diff },
        Err(error) => ScanOutcome::Failed {
            category: "storage".to_owned(),
            message: format!(
                "could not store {} results: {error}",
                provider.display_name()
            ),
        },
    }
}

fn log_outcome(id: &str, outcome: &ScanOutcome) {
    match outcome {
        ScanOutcome::Succeeded { items, diff } => {
            debug!(
                provider = id,
                items,
                added = diff.added,
                updated = diff.updated,
                removed = diff.removed,
                "provider scan finished"
            );
        }
        // Expected on most machines for most launchers — never a warning.
        ScanOutcome::Unavailable { reason } => {
            debug!(provider = id, %reason, "provider is not available on this machine");
        }
        ScanOutcome::Failed { category, message } => {
            warn!(provider = id, %category, %message, "provider scan failed");
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(i64::MAX as u128) as i64
        })
}

/// Takes a lock, recovering from poisoning.
///
/// A poisoned status map means some thread panicked while holding it. The map is a plain
/// collection of plain values, so it cannot be left inconsistent by that — refusing to read it
/// afterwards would turn one provider's bug into permanently missing diagnostics.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::discovery::DiscoveryError;
    use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};

    fn shared_database() -> SharedDatabase {
        Arc::new(Mutex::new(
            Database::open_in_memory().expect("database should open"),
        ))
    }

    fn item(source: &str, id: &str) -> LibraryItem {
        LibraryItem::new(
            format!("{source}:{id}"),
            source,
            ItemKind::Game,
            id,
            LaunchTarget::Url {
                url: format!("{source}://{id}"),
            },
        )
    }

    #[derive(Debug)]
    struct Fixed {
        id: &'static str,
        result: fn() -> Result<Vec<LibraryItem>, DiscoveryError>,
    }

    impl Provider for Fixed {
        fn id(&self) -> &'static str {
            self.id
        }

        fn display_name(&self) -> &'static str {
            "Fixed"
        }

        fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
            (self.result)()
        }
    }

    #[derive(Debug)]
    struct Panicking;

    impl Provider for Panicking {
        fn id(&self) -> &'static str {
            "panicking"
        }

        fn display_name(&self) -> &'static str {
            "Panicking"
        }

        fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
            panic!("this provider is broken")
        }
    }

    async fn run_once(registry: ProviderRegistry, database: SharedDatabase) -> ScanReport {
        let (handle, scheduler) = spawn(registry, database);
        let mut reports = handle.subscribe();
        let task = tokio::spawn(scheduler);

        let report = tokio::time::timeout(Duration::from_secs(30), reports.recv())
            .await
            .expect("the startup pass should finish")
            .expect("a report should be published");

        task.abort();
        report
    }

    #[tokio::test]
    async fn a_startup_pass_runs_every_provider_and_persists() {
        let mut registry = ProviderRegistry::new();
        registry.register(Fixed {
            id: "alpha",
            result: || Ok(vec![item("alpha", "one"), item("alpha", "two")]),
        });
        registry.register(Fixed {
            id: "beta",
            result: || Ok(vec![item("beta", "one")]),
        });

        let database = shared_database();
        let report = run_once(registry, Arc::clone(&database)).await;

        assert_eq!(report.reason, ScanReason::Startup);
        assert_eq!(report.failures(), 0);
        assert!(report.changed_the_library());

        let db = crate::db::lock(&database);
        let stored = store::load_all(db.connection()).expect("should load");
        assert_eq!(stored.len(), 3);
    }

    /// The §32 promise, as a test: a failing source must not affect a working one.
    #[tokio::test]
    async fn a_failing_provider_does_not_stop_the_others() {
        let mut registry = ProviderRegistry::new();
        registry.register(Fixed {
            id: "broken",
            result: || {
                Err(DiscoveryError::Malformed {
                    path: r"C:\steam\libraryfolders.vdf".to_owned(),
                    detail: "unexpected token".to_owned(),
                })
            },
        });
        registry.register(Fixed {
            id: "working",
            result: || Ok(vec![item("working", "one")]),
        });

        let database = shared_database();
        let report = run_once(registry, Arc::clone(&database)).await;

        assert_eq!(report.failures(), 1);
        assert!(matches!(
            report.outcomes["broken"],
            ScanOutcome::Failed { .. }
        ));
        assert!(matches!(
            report.outcomes["working"],
            ScanOutcome::Succeeded { items: 1, .. }
        ));

        let db = crate::db::lock(&database);
        assert_eq!(
            store::load_all(db.connection()).expect("should load").len(),
            1
        );
    }

    /// §35.11: a broken provider is a bug to record, not a reason to take the process down.
    #[tokio::test]
    async fn a_panicking_provider_is_recorded_and_survived() {
        let mut registry = ProviderRegistry::new();
        registry.register(Panicking);
        registry.register(Fixed {
            id: "working",
            result: || Ok(vec![item("working", "one")]),
        });

        let report = run_once(registry, shared_database()).await;

        match &report.outcomes["panicking"] {
            ScanOutcome::Failed { category, .. } => assert_eq!(category, "panic"),
            other => panic!("expected a recorded failure, got {other:?}"),
        }
        assert!(matches!(
            report.outcomes["working"],
            ScanOutcome::Succeeded { .. }
        ));
    }

    /// An absent launcher is the common case and must not look like a fault (spec §32).
    #[tokio::test]
    async fn an_unavailable_provider_is_not_counted_as_a_failure() {
        let mut registry = ProviderRegistry::new();
        registry.register(Fixed {
            id: "absent",
            result: || {
                Err(DiscoveryError::Unavailable(
                    "Epic is not installed".to_owned(),
                ))
            },
        });

        let report = run_once(registry, shared_database()).await;

        assert_eq!(report.failures(), 0);
        assert!(!report.changed_the_library());
        assert!(matches!(
            report.outcomes["absent"],
            ScanOutcome::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn status_records_what_each_provider_last_did() {
        let mut registry = ProviderRegistry::new();
        registry.register(Fixed {
            id: "alpha",
            result: || Ok(vec![item("alpha", "one")]),
        });
        registry.register(Fixed {
            id: "broken",
            result: || {
                Err(DiscoveryError::Platform {
                    operation: "RegOpenKeyEx".to_owned(),
                    detail: "access denied".to_owned(),
                })
            },
        });

        let (handle, scheduler) = spawn(registry, shared_database());
        let task = tokio::spawn(scheduler);

        tokio::time::timeout(Duration::from_secs(30), handle.wait_for_pass())
            .await
            .expect("the startup pass should finish");

        let statuses = handle.statuses();
        assert_eq!(statuses.len(), 2);

        let alpha = statuses.iter().find(|s| s.id == "alpha").expect("present");
        assert_eq!(alpha.consecutive_failures, 0);
        assert!(alpha.last_finished_ms.is_some());

        let broken = statuses.iter().find(|s| s.id == "broken").expect("present");
        assert_eq!(broken.consecutive_failures, 1);
        match &broken.last_outcome {
            Some(ScanOutcome::Failed { category, .. }) => assert_eq!(category, "platform"),
            other => panic!("expected a platform failure, got {other:?}"),
        }

        task.abort();
    }

    #[test]
    fn the_default_registry_holds_every_shipped_provider() {
        let registry = ProviderRegistry::with_defaults();

        assert_eq!(registry.len(), super::super::default_providers().len());
        assert!(!registry.is_empty());
    }
}
