//! Runs discovery once and prints what it found.
//!
//! `cargo run -p flint-core --example discover` — the fastest way to see what a provider does
//! on a real machine, which matters because every launcher's data looks different in the wild
//! than it does in a fixture.

use std::collections::BTreeMap;

use flint_core::discovery::default_providers;

fn main() {
    let filter = std::env::args().nth(1);
    let mut totals = BTreeMap::new();

    for provider in default_providers() {
        if filter.as_deref().is_some_and(|want| provider.id() != want) {
            continue;
        }

        let started = std::time::Instant::now();
        let result = provider.discover();
        let elapsed = started.elapsed();

        match result {
            Ok(items) => {
                println!(
                    "\n== {} ({}) — {} items in {:?}",
                    provider.display_name(),
                    provider.id(),
                    items.len(),
                    elapsed
                );
                for item in items.iter().take(200) {
                    println!(
                        "  {:<45} {:<12} {:<4} {}",
                        item.display_name,
                        item.kind.as_str(),
                        if item.icon_path.is_some() { "art" } else { "" },
                        item.launch.target()
                    );
                }
                if items.len() > 200 {
                    println!("  … and {} more", items.len() - 200);
                }
                totals.insert(provider.id(), items.len());
            }
            Err(error) if error.is_unavailable() => {
                println!("\n== {} — unavailable: {error}", provider.display_name());
            }
            Err(error) => {
                println!("\n== {} — FAILED: {error}", provider.display_name());
            }
        }
    }

    println!("\ntotals: {totals:?}");
}
