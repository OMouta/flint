//! Wire contract between the Flint core and the native UI.
//!
//! Everything here is serialized across a process boundary, so it must stay free of
//! Rust-specific representations (spec §10.2) and must not reach into core internals.

pub mod ipc;

/// Version of the internal IPC protocol.
///
/// Bumped when the wire contract changes in a way older clients cannot handle. Deliberately
/// separate from the application release version and the extension SDK version (spec §31).
pub const PROTOCOL_VERSION: u32 = 1;
