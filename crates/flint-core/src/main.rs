//! Flint core: the background process that owns system behavior and product state.

use flint_core::paths::AppPaths;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = AppPaths::resolve()?;
    paths.ensure_dirs()?;

    println!(
        "flint-core {} (protocol v{})",
        env!("CARGO_PKG_VERSION"),
        flint_proto::PROTOCOL_VERSION
    );
    println!("data directory: {}", paths.root().display());

    Ok(())
}
