//! Wire contract between the Flint core and the native UI.
//!
//! Everything here is serialized across a process boundary, so it must stay free of
//! Rust-specific representations (spec §10.2) and must not reach into core internals.

pub mod hotkey;
pub mod ipc;
pub mod library;

/// Version of the internal IPC protocol this build speaks.
///
/// Bumped when the wire contract changes in a way older clients cannot handle. Deliberately
/// separate from the application release version and the extension SDK version (spec §31).
pub const PROTOCOL_VERSION: u32 = 1;

/// Oldest protocol version this build still accepts.
///
/// Raising this drops support for clients that have not been updated, so it moves only when
/// keeping the old shape alive costs more than the compatibility is worth (spec §10.3).
pub const MIN_PROTOCOL_VERSION: u32 = 1;

// Caught at build time rather than by a test, because an inverted range would make
// `negotiate_protocol_version` reject every client.
const _: () = assert!(
    MIN_PROTOCOL_VERSION <= PROTOCOL_VERSION,
    "the minimum supported protocol version cannot exceed the current one"
);

/// Decides which protocol version a connection should use, or `None` if it cannot be served.
///
/// Both sides link this so the rule cannot drift between them. A client older than
/// [`MIN_PROTOCOL_VERSION`] speaks a shape this build has dropped; one newer than
/// [`PROTOCOL_VERSION`] speaks a shape it has not learned yet. Anything in between is served at
/// the client's own version, so an updated core keeps working with a UI that has not restarted.
#[must_use]
pub fn negotiate_protocol_version(client_version: u32) -> Option<u32> {
    if (MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&client_version) {
        Some(client_version)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_version_is_supported() {
        assert_eq!(
            negotiate_protocol_version(PROTOCOL_VERSION),
            Some(PROTOCOL_VERSION)
        );
    }

    #[test]
    fn a_client_from_the_future_is_refused() {
        assert_eq!(negotiate_protocol_version(PROTOCOL_VERSION + 1), None);
    }

    #[test]
    fn a_client_older_than_the_floor_is_refused() {
        assert_eq!(negotiate_protocol_version(MIN_PROTOCOL_VERSION - 1), None);
    }
}
