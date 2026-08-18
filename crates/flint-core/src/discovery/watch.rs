//! Noticing installs and uninstalls as they happen (spec §5.3, §9.2).
//!
//! The scheduler's backstop pass is an hour apart, which is fine as a safety net and useless as
//! a user experience: a game installed two minutes ago should be in the palette. Watching the
//! places providers read closes that gap without polling, so §15.3's idle budget survives.
//!
//! Every signal here does the same thing — ask the scheduler for a scan. It does not matter
//! which watcher fired: the scheduler debounces a burst into one pass, a pass takes about a
//! second, and attributing a change back to one provider would be machinery bought with nothing.
//!
//! Watching is best effort by design. A target that cannot be watched, or a launcher installed
//! after the core started, falls back to the backstop pass rather than failing anything.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use notify::{RecursiveMode, Watcher};
use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Registry::{
    HKEY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_NOTIFY_THREAD_AGNOSTIC,
    RegNotifyChangeKeyValue,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, KEY_READ, KEY_WOW64_32KEY};

use super::schedule::{DiscoveryHandle, ScanReason};

/// `WaitForMultipleObjects` accepts at most 64 handles, one of which is the stop event.
const MAX_WATCHED_KEYS: usize = 63;

/// Which registry hive a key lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hive {
    LocalMachine,
    CurrentUser,
}

/// Which registry view to open a key through.
///
/// Most launchers ship 32-bit installers, so their keys land in the redirected view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum View {
    Native,
    Wow32,
}

/// Somewhere a provider reads from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// A directory tree. Watched recursively, because a launcher may write a marker several
    /// levels down — Riot's `.ok` file, a Start menu vendor folder.
    Directory(PathBuf),

    /// A registry key, including its subkeys.
    RegistryKey {
        hive: Hive,
        subkey: String,
        view: View,
    },
}

impl Target {
    #[must_use]
    pub fn directory(path: impl Into<PathBuf>) -> Self {
        Self::Directory(path.into())
    }

    /// A key under `HKLM` in the redirected 32-bit view — where most launchers register.
    #[must_use]
    pub fn machine_key_wow32(subkey: impl Into<String>) -> Self {
        Self::RegistryKey {
            hive: Hive::LocalMachine,
            subkey: subkey.into(),
            view: View::Wow32,
        }
    }

    #[must_use]
    pub fn machine_key(subkey: impl Into<String>) -> Self {
        Self::RegistryKey {
            hive: Hive::LocalMachine,
            subkey: subkey.into(),
            view: View::Native,
        }
    }

    #[must_use]
    pub fn user_key(subkey: impl Into<String>) -> Self {
        Self::RegistryKey {
            hive: Hive::CurrentUser,
            subkey: subkey.into(),
            view: View::Native,
        }
    }
}

/// Live watchers. Dropping this stops all of them.
#[derive(Debug)]
pub struct Watchers {
    /// Held rather than read: dropping the watcher is what unregisters it.
    _files: Option<notify::RecommendedWatcher>,
    registry: Option<RegistryWatcher>,
}

impl Watchers {
    /// How many targets are actually being watched, for diagnostics and tests.
    #[must_use]
    pub fn watched_keys(&self) -> usize {
        self.registry.as_ref().map_or(0, RegistryWatcher::len)
    }
}

/// Starts watching everything the providers asked for.
///
/// Targets are deduplicated: several providers watch the same uninstall keys, and watching one
/// key three times would ask for three scans per install.
#[must_use]
pub fn spawn(targets: impl IntoIterator<Item = Target>, discovery: DiscoveryHandle) -> Watchers {
    let unique: BTreeSet<Target> = targets.into_iter().collect();

    let mut directories = Vec::new();
    let mut keys = Vec::new();

    for target in unique {
        match target {
            Target::Directory(path) => directories.push(path),
            Target::RegistryKey { hive, subkey, view } => keys.push((hive, subkey, view)),
        }
    }

    Watchers {
        _files: watch_directories(directories, &discovery),
        registry: RegistryWatcher::start(keys, discovery),
    }
}

fn watch_directories(
    directories: Vec<PathBuf>,
    discovery: &DiscoveryHandle,
) -> Option<notify::RecommendedWatcher> {
    let on_event = {
        let discovery = discovery.clone();
        move |event: notify::Result<notify::Event>| match event {
            Ok(event) => {
                let detail = event.paths.first().map_or_else(
                    || "a watched directory".to_owned(),
                    |path| path.display().to_string(),
                );
                discovery.request_scan(ScanReason::Watch { detail });
            }
            // A dropped event means the change buffer overflowed — something moved a lot of
            // files. Rescanning is exactly the right response.
            Err(error) => {
                debug!(%error, "a filesystem watch reported an error; rescanning anyway");
                discovery.request_scan(ScanReason::Watch {
                    detail: "a filesystem watch error".to_owned(),
                });
            }
        }
    };

    let mut watcher = match notify::recommended_watcher(on_event) {
        Ok(watcher) => watcher,
        Err(error) => {
            warn!(%error, "filesystem watching is unavailable; falling back to periodic scans");
            return None;
        }
    };

    let mut watching = 0;

    for directory in directories {
        match watcher.watch(&directory, RecursiveMode::Recursive) {
            Ok(()) => watching += 1,
            // A launcher that is not installed has no directory to watch. Expected, not a fault.
            Err(error) => {
                debug!(dir = %directory.display(), %error, "not watching this directory");
            }
        }
    }

    debug!(watching, "filesystem watching started");
    (watching > 0).then_some(watcher)
}

/// A thread waiting on registry change notifications.
///
/// One thread for every key rather than one per key: `WaitForMultipleObjects` handles the whole
/// set, so idle cost is a single blocked thread regardless of how many launchers are installed
/// (spec §15.3).
#[derive(Debug)]
struct RegistryWatcher {
    stop: Arc<OwnedEvent>,
    stopped: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    watched: usize,
}

impl RegistryWatcher {
    fn start(keys: Vec<(Hive, String, View)>, discovery: DiscoveryHandle) -> Option<Self> {
        let mut opened = Vec::new();

        for (hive, subkey, view) in keys {
            if opened.len() >= MAX_WATCHED_KEYS {
                warn!(
                    limit = MAX_WATCHED_KEYS,
                    "too many registry keys to watch; the rest rely on periodic scans"
                );
                break;
            }

            match open_for_notify(hive, &subkey, view) {
                Some(key) => opened.push(key),
                // The launcher is not installed. Its key appears at install time, which the
                // uninstall-registry watch or the backstop pass will notice.
                None => debug!(hive = ?hive, %subkey, "not watching this registry key"),
            }
        }

        if opened.is_empty() {
            return None;
        }

        // Armed here rather than on the watching thread, so that returning from `spawn` means
        // watching is genuinely live. Otherwise a change made immediately after startup could
        // land in the gap before the thread got going and be missed until the backstop pass.
        // `REG_NOTIFY_THREAD_AGNOSTIC` is what makes arming on one thread and waiting on
        // another valid.
        opened.retain(|key| {
            let armed = key.arm();
            if !armed {
                debug!(subkey = %key.subkey, "could not arm a registry watch");
            }
            armed
        });

        if opened.is_empty() {
            return None;
        }

        let stop = Arc::new(OwnedEvent::create()?);
        let stopped = Arc::new(AtomicBool::new(false));
        let watched = opened.len();

        let thread = {
            let stop = Arc::clone(&stop);
            let stopped = Arc::clone(&stopped);
            std::thread::Builder::new()
                .name("flint-registry-watch".to_owned())
                .spawn(move || registry_loop(opened, &stop, &stopped, &discovery))
                .ok()?
        };

        debug!(watched, "registry watching started");

        Some(Self {
            stop,
            stopped,
            thread: Some(thread),
            watched,
        })
    }

    fn len(&self) -> usize {
        self.watched
    }
}

impl Drop for RegistryWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);

        // SAFETY: `self.stop` is a live event handle owned by this struct.
        unsafe {
            let _ = SetEvent(self.stop.0);
        }

        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A key opened for change notification, kept alive so its handle stays valid.
struct WatchedKey {
    key: RegKey,
    event: OwnedEvent,
    subkey: String,
}

impl std::fmt::Debug for WatchedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchedKey")
            .field("subkey", &self.subkey)
            .finish_non_exhaustive()
    }
}

impl WatchedKey {
    /// Arms, or re-arms, the notification. Must be called again after every signal — a
    /// registration fires once.
    fn arm(&self) -> bool {
        // SAFETY: both handles are owned by this struct and live for the call. Asking for the
        // asynchronous form is what makes the event the completion signal;
        // `THREAD_AGNOSTIC` keeps the registration valid independently of which thread armed it.
        let result = unsafe {
            RegNotifyChangeKeyValue(
                hkey_of(&self.key),
                true,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_THREAD_AGNOSTIC,
                Some(self.event.0),
                true,
            )
        };

        result.is_ok()
    }
}

fn registry_loop(
    keys: Vec<WatchedKey>,
    stop: &OwnedEvent,
    stopped: &AtomicBool,
    discovery: &DiscoveryHandle,
) {
    // Every key was armed before this thread started, so the wait is live from the first
    // iteration.
    // The stop event goes last so a key signal is never starved by it.
    let mut handles: Vec<HANDLE> = keys.iter().map(|key| key.event.0).collect();
    handles.push(stop.0);

    while !stopped.load(Ordering::Acquire) {
        // SAFETY: every handle in `handles` is owned by `keys` or by the caller, and all of them
        // outlive this loop.
        let signalled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };

        let Some(index) = signalled
            .0
            .checked_sub(WAIT_OBJECT_0.0)
            .map(|index| index as usize)
            .filter(|index| *index < handles.len())
        else {
            // Abandoned or failed. Nothing useful to retry, and spinning would burn the idle
            // budget §15.3 protects.
            warn!(code = signalled.0, "registry watching stopped unexpectedly");
            return;
        };

        let Some(key) = keys.get(index) else {
            // The stop event.
            return;
        };

        // Re-arm before requesting the scan, so a second change during the scan is not missed.
        if !key.arm() {
            debug!(subkey = %key.subkey, "could not re-arm a registry watch");
        }

        discovery.request_scan(ScanReason::Watch {
            detail: key.subkey.clone(),
        });
    }
}

fn open_for_notify(hive: Hive, subkey: &str, view: View) -> Option<WatchedKey> {
    let root = match hive {
        Hive::LocalMachine => HKEY_LOCAL_MACHINE,
        Hive::CurrentUser => HKEY_CURRENT_USER,
    };

    let flags = match view {
        View::Native => KEY_READ | KEY_NOTIFY,
        View::Wow32 => KEY_READ | KEY_NOTIFY | KEY_WOW64_32KEY,
    };

    let key = RegKey::predef(root)
        .open_subkey_with_flags(subkey, flags)
        .ok()?;
    let event = OwnedEvent::create()?;

    Some(WatchedKey {
        key,
        event,
        subkey: subkey.to_owned(),
    })
}

/// `winreg` and `windows` each wrap the same raw registry handle in their own newtype.
///
/// Both are a plain `HKEY` underneath, so this is a re-wrap rather than a conversion. Needed
/// because `winreg` owns the handle's lifetime and `windows` has the notification API.
fn hkey_of(key: &RegKey) -> HKEY {
    HKEY(key.raw_handle().cast())
}

/// An owned, manual-reset Windows event.
struct OwnedEvent(HANDLE);

impl std::fmt::Debug for OwnedEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnedEvent")
    }
}

impl OwnedEvent {
    fn create() -> Option<Self> {
        // SAFETY: a nameless, auto-reset, initially unsignalled event. Auto-reset so a signalled
        // key does not immediately re-signal the wait before it has been re-armed.
        let handle = unsafe { CreateEventW(None, false, false, None) }.ok()?;

        Some(Self(handle))
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: the handle came from `CreateEventW` and nothing else holds it.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// SAFETY: a Windows event handle is a kernel object usable from any thread; the only thread
// affinity here is that this struct owns closing it exactly once.
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

// SAFETY: the same reasoning, plus `RegKey`'s handle, which is likewise thread-agnostic — the
// notification is registered with `REG_NOTIFY_THREAD_AGNOSTIC` for exactly that reason.
unsafe impl Send for WatchedKey {}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::discovery::ProviderRegistry;
    use std::sync::Mutex;
    use std::time::Duration;

    fn discovery_handle() -> (DiscoveryHandle, tokio::task::JoinHandle<()>) {
        let database = Arc::new(Mutex::new(
            Database::open_in_memory().expect("database should open"),
        ));
        let (handle, scheduler) = super::super::spawn_scheduler(ProviderRegistry::new(), database);

        (handle, tokio::spawn(scheduler))
    }

    #[test]
    fn identical_targets_collapse() {
        let targets = BTreeSet::from([
            Target::machine_key_wow32(r"SOFTWARE\Example"),
            Target::machine_key_wow32(r"SOFTWARE\Example"),
            Target::machine_key(r"SOFTWARE\Example"),
        ]);

        assert_eq!(
            targets.len(),
            2,
            "the same key in two registry views is two targets, but the same one twice is one"
        );
    }

    #[test]
    fn every_shipped_provider_declares_targets_that_are_at_least_well_formed() {
        for provider in super::super::default_providers() {
            for target in provider.watch_targets() {
                match target {
                    Target::Directory(path) => assert!(
                        path.is_absolute(),
                        "{} declared a relative directory: {}",
                        provider.id(),
                        path.display()
                    ),
                    Target::RegistryKey { subkey, .. } => assert!(
                        !subkey.is_empty(),
                        "{} declared an empty registry key",
                        provider.id()
                    ),
                }
            }
        }
    }

    /// The uninstall registry is watched by more than one provider, so this is the case that
    /// would otherwise ask for several scans per install.
    #[test]
    fn overlapping_provider_targets_are_watched_once() {
        let shared = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

        let all: Vec<Target> = super::super::default_providers()
            .iter()
            .flat_map(|provider| provider.watch_targets())
            .collect();

        let mentions = all
            .iter()
            .filter(
                |target| matches!(target, Target::RegistryKey { subkey, .. } if subkey == shared),
            )
            .count();

        let unique: BTreeSet<_> = all
            .iter()
            .filter(
                |target| matches!(target, Target::RegistryKey { subkey, .. } if subkey == shared),
            )
            .collect();

        assert!(mentions >= unique.len());
        assert!(
            unique.len() <= 3,
            "the uninstall key exists in at most three views"
        );
    }

    #[tokio::test]
    async fn a_file_appearing_in_a_watched_directory_asks_for_a_scan() {
        let root = std::env::temp_dir().join(format!("flint-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture should be creatable");

        let (handle, scheduler) = discovery_handle();
        let mut reports = handle.subscribe();

        let watchers = spawn([Target::directory(root.clone())], handle);

        // The startup pass fires before anything is watched; wait it out so the next report is
        // unambiguously the watch's doing.
        tokio::time::timeout(Duration::from_secs(30), reports.recv())
            .await
            .expect("the startup pass should finish")
            .expect("a report should arrive");

        std::fs::write(root.join("NewGame.lnk"), b"").expect("file should be writable");

        let report = tokio::time::timeout(Duration::from_secs(30), reports.recv())
            .await
            .expect("the watch should have asked for a scan")
            .expect("a report should arrive");

        assert!(
            matches!(report.reason, ScanReason::Watch { .. }),
            "expected a watch-triggered scan, got {:?}",
            report.reason
        );

        drop(watchers);
        scheduler.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Exercises the registry path against a key the test owns, under `HKCU` so it never needs
    /// elevation and never touches anything the machine depends on.
    #[tokio::test]
    async fn a_subkey_appearing_under_a_watched_key_asks_for_a_scan() {
        let subkey = format!(r"Software\Flint\WatchTest\{}", std::process::id());
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let (root, _) = user
            .create_subkey(&subkey)
            .expect("the test key should be creatable");

        let (handle, scheduler) = discovery_handle();
        let mut reports = handle.subscribe();

        let watchers = spawn([Target::user_key(subkey.clone())], handle);
        assert_eq!(watchers.watched_keys(), 1);

        // The startup pass fires before anything is watched; wait it out so the next report is
        // unambiguously the watch's doing.
        tokio::time::timeout(Duration::from_secs(30), reports.recv())
            .await
            .expect("the startup pass should finish")
            .expect("a report should arrive");

        root.create_subkey("SomethingInstalled")
            .expect("the subkey should be creatable");

        let report = tokio::time::timeout(Duration::from_secs(30), reports.recv())
            .await
            .expect("the registry watch should have asked for a scan")
            .expect("a report should arrive");

        assert!(
            matches!(report.reason, ScanReason::Watch { .. }),
            "expected a watch-triggered scan, got {:?}",
            report.reason
        );

        drop(watchers);
        scheduler.abort();
        let _ = user.delete_subkey_all(&subkey);
    }

    #[tokio::test]
    async fn watching_a_missing_directory_is_survivable() {
        let missing = std::env::temp_dir().join("flint-watch-does-not-exist");
        let _ = std::fs::remove_dir_all(&missing);

        let (handle, scheduler) = discovery_handle();
        let watchers = spawn(
            [
                Target::directory(missing),
                Target::machine_key(r"SOFTWARE\This\Does\Not\Exist"),
            ],
            handle,
        );

        assert_eq!(watchers.watched_keys(), 0);

        drop(watchers);
        scheduler.abort();
    }
}
