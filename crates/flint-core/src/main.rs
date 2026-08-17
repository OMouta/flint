//! Flint core: the background process that owns system behavior and product state.

fn main() {
    println!(
        "flint-core {} (protocol v{})",
        env!("CARGO_PKG_VERSION"),
        flint_proto::PROTOCOL_VERSION
    );
}
