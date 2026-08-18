//! Flint core: system behavior and product state.
//!
//! The binary in `main.rs` is a thin entry point over this library so the pieces stay
//! independently testable.

pub mod clock;
pub mod context;
pub mod db;
pub mod discovery;
pub mod foreground;
pub mod hotkey;
pub mod ipc;
pub mod logging;
pub mod paths;
pub mod search;
pub mod shutdown;
