//! Flint core: the background process that owns system behavior and product state.
//!
//! This process stays alive for the whole session (spec §9.3), so the entry point does as
//! little as possible and hands off to the library.

use flint_core::paths::AppPaths;
use flint_core::{logging, shutdown};
use tracing::info;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = AppPaths::resolve()?;
    paths.ensure_dirs()?;

    // Held for the life of the process: dropping it flushes buffered log lines.
    let _log_guard = logging::init(&paths)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(run(&paths));

    Ok(())
}

async fn run(paths: &AppPaths) {
    info!(
        version = env!("CARGO_PKG_VERSION"),
        protocol = flint_proto::PROTOCOL_VERSION,
        data_dir = %paths.root().display(),
        "flint core starting"
    );

    // Nothing to do yet beyond staying alive. Subsystems are attached here as they land:
    // the IPC server (T015), the search index (T039), and discovery (T029).
    let reason = shutdown::wait_for_signal().await;

    info!(%reason, "flint core stopping");
}
