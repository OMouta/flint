//! Flint core: the background process that owns system behavior and product state.
//!
//! This process stays alive for the whole session (spec §9.3), so the entry point does as
//! little as possible and hands off to the library.

use std::process::ExitCode;

use flint_core::db::Database;
use flint_core::ipc::{self, IpcError, ServerConfig};
use flint_core::paths::AppPaths;
use flint_core::{logging, shutdown};
use tracing::{error, info};

/// Returned when another core already owns the pipe. Distinct from a real failure so a
/// launcher can tell "already running" from "broken".
const EXIT_ALREADY_RUNNING: u8 = 2;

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

    // Subsystems are attached here as they land: the search index (T039) and discovery (T029).
    let result = ipc::serve(ServerConfig::from_env(), async {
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
