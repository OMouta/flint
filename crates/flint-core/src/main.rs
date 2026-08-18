//! Flint core: the background process that owns system behavior and product state.
//!
//! This process stays alive for the whole session, so the entry point does as little as
//! possible and hands off to the library.

use std::process::ExitCode;
use std::sync::Arc;

use flint_core::context::CoreContext;
use flint_core::db::{Database, SharedDatabase};
use flint_core::discovery::icons::IconCache;
use flint_core::discovery::{self, ProviderRegistry};
use flint_core::hotkey::HotkeyRegistration;
use flint_core::ipc::{self, IpcError, ServerConfig};
use flint_core::paths::AppPaths;
use flint_core::search::{self, SearchIndex, SharedIndex};
use flint_core::{logging, shutdown};
use flint_proto::hotkey::Hotkey;
use tracing::{error, info, warn};

/// Returned when another core already owns the pipe. Distinct from a real failure so a
/// launcher can tell "already running" from "broken".
const EXIT_ALREADY_RUNNING: u8 = 2;

/// Overrides the palette shortcut, so a test can use a combination that will not disturb the
/// desktop it runs on. Replaced by a stored setting once settings exist.
const HOTKEY_ENV: &str = "FLINT_HOTKEY";

fn configured_hotkey() -> Hotkey {
    let Some(text) = std::env::var_os(HOTKEY_ENV).filter(|value| !value.is_empty()) else {
        return Hotkey::default_palette();
    };

    match text.to_string_lossy().parse::<Hotkey>() {
        Ok(hotkey) => hotkey,
        Err(error) => {
            // A typo in configuration should not leave the palette unreachable.
            error!(%error, "ignoring an unparseable hotkey override");
            Hotkey::default_palette()
        }
    }
}

/// Extracts artwork for newly discovered items, after each scan that changed something.
///
/// Deliberately downstream of storage rather than part of it: by the time this runs the items
/// are already in the database and already searchable, so "artwork must not block text" holds
/// by construction instead of by care.
async fn extract_artwork_after_scans(
    mut reports: tokio::sync::broadcast::Receiver<discovery::ScanReport>,
    database: SharedDatabase,
    index: SharedIndex,
    cache: IconCache,
) {
    loop {
        match reports.recv().await {
            Ok(report) if !report.changed_the_library() => continue,
            Ok(_) => {}
            // Scans finished faster than artwork could be extracted. The next pass covers
            // whatever was missed, because it looks at what is missing rather than at what
            // changed.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                warn!(missed, "artwork extraction fell behind discovery");
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }

        let database = Arc::clone(&database);
        let index = Arc::clone(&index);
        let cache = cache.clone();

        // Shell icon extraction is blocking and can wait on the shell's own cache, so it does
        // not belong on a runtime worker.
        if let Err(error) = tokio::task::spawn_blocking(move || {
            if discovery::icons::refresh_missing(&database, &cache) == 0 {
                return;
            }

            // The items were indexed before their artwork existed, so the entries now hold a
            // stale "no icon". Results were usable throughout; this is what makes them
            // eventually pretty.
            let db = flint_core::db::lock(&database);
            if let Err(error) = search::update::refresh_icons(&index, db.connection()) {
                warn!(%error, "extracted artwork did not reach the index");
            }
        })
        .await
        {
            error!(%error, "artwork extraction failed");
        }
    }
}

/// Keeps the index in step with what discovery finds.
///
/// Only the providers whose scan actually moved something are reindexed, and each is reread on
/// its own. A pass that changed nothing — the common case on an idle machine — costs one
/// comparison.
async fn update_index_after_scans(
    mut reports: tokio::sync::broadcast::Receiver<discovery::ScanReport>,
    database: SharedDatabase,
    index: SharedIndex,
) {
    loop {
        let report = match reports.recv().await {
            Ok(report) => report,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                warn!(missed, "index updates fell behind discovery");
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        };

        let changed: Vec<&'static str> = report
            .outcomes
            .iter()
            .filter(|(_, outcome)| match outcome {
                discovery::ScanOutcome::Succeeded { diff, .. } => !diff.is_empty(),
                _ => false,
            })
            .map(|(id, _)| *id)
            .collect();

        if changed.is_empty() {
            continue;
        }

        let database = Arc::clone(&database);
        let index = Arc::clone(&index);

        // Reading the library is blocking, and the index write is short enough to belong in
        // the same closure rather than crossing back to a worker for it.
        if let Err(error) = tokio::task::spawn_blocking(move || {
            let db = flint_core::db::lock(&database);
            for source in changed {
                if let Err(error) = search::update::reindex_source(&index, db.connection(), source)
                {
                    // One source failing to reindex leaves that source stale, not the palette
                    // broken.
                    error!(source, %error, "could not reindex a source");
                }
            }
        })
        .await
        {
            error!(%error, "index update failed");
        }
    }
}

fn main() -> ExitCode {
    match start() {
        Ok(code) => code,
        Err(error) => {
            // Logging may not be up yet, so this also goes to stderr.
            eprintln!("flint-core failed to start: {error}");
            error!(%error, "flint core failed to start");
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let paths = AppPaths::resolve()?;
    paths.ensure_dirs()?;

    // Held for the life of the process: dropping it flushes buffered log lines.
    let _log_guard = logging::init(&paths)?;

    // Opened before the runtime starts: if the schema cannot be brought up to date there is
    // nothing useful to serve, and failing here is clearer than failing on first query.
    let database = Database::open(&paths.database_file())?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    Ok(runtime.block_on(run(&paths, database)))
}

async fn run(paths: &AppPaths, database: Database) -> ExitCode {
    info!(
        version = env!("CARGO_PKG_VERSION"),
        protocol = flint_proto::PROTOCOL_VERSION,
        schema = database.schema_version().unwrap_or(-1),
        data_dir = %paths.root().display(),
        "flint core starting"
    );

    // A shortcut the user cannot register is worth reporting but not worth refusing to start
    // over: everything except palette activation still works. The configurable
    // source becomes a stored setting later; until then it is the default or the env override.
    let hotkey = match HotkeyRegistration::register(configured_hotkey()) {
        Ok(registration) => Some(registration),
        Err(error) => {
            error!(%error, "the global hotkey is unavailable; the palette cannot be summoned");
            None
        }
    };

    // Built once, here, and held for the life of the process. The palette never triggers a
    // build: by the time a hotkey can arrive, this is already populated and stays current
    // through incremental updates.
    let index = search::shared(match SearchIndex::build(database.connection()) {
        Ok(index) => {
            info!(entries = index.len(), "search index built");
            index
        }
        Err(error) => {
            // An empty index means search finds nothing until the first scan repopulates it,
            // which is a bad session — but a core that refuses to start is a worse one.
            error!(%error, "the search index could not be built; starting empty");
            SearchIndex::default()
        }
    });

    let context = Arc::new(CoreContext::new(hotkey).with_index(Arc::clone(&index)));

    let database = flint_core::db::shared(database);

    // Discovery starts after the core is otherwise ready and runs in the background from
    // there: the palette is usable while the first scan is still going.
    let (discovery, scheduler) =
        discovery::spawn_scheduler(ProviderRegistry::with_defaults(), Arc::clone(&database));
    tokio::spawn(scheduler);

    // Held for the life of the process: dropping this stops watching, and the library would
    // then only refresh on the hourly backstop pass.
    let _watchers = discovery::watch::spawn(
        discovery::default_providers()
            .iter()
            .flat_map(|provider| provider.watch_targets()),
        discovery.clone(),
    );

    tokio::spawn(update_index_after_scans(
        discovery.subscribe(),
        Arc::clone(&database),
        Arc::clone(&index),
    ));

    tokio::spawn(extract_artwork_after_scans(
        discovery.subscribe(),
        Arc::clone(&database),
        index,
        IconCache::new(&paths.cache_dir()),
    ));

    let result = ipc::serve(ServerConfig::from_env(), context, async {
        let reason = shutdown::wait_for_signal().await;
        info!(%reason, "shutdown requested");
    })
    .await;

    match result {
        Ok(()) => {
            info!("flint core stopped");
            ExitCode::SUCCESS
        }
        Err(IpcError::AlreadyRunning) => {
            // Not an error: the running instance is the one that should serve.
            info!("another flint core is already running; exiting");
            ExitCode::from(EXIT_ALREADY_RUNNING)
        }
        Err(error) => {
            error!(%error, "ipc server failed");
            ExitCode::FAILURE
        }
    }
}
