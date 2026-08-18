//! Finding installed games and applications.
//!
//! Every source — the Start menu, the uninstall registry, Steam, Epic, Riot — implements
//! [`Provider`] and produces [`LibraryItem`]s. Nothing outside this module knows that Steam
//! stores its state in `.acf` files or that Epic uses JSON manifests, which is the isolation
//! this boundary exists for: launchers change their internal formats, and when one does, the
//! blast radius is a single file in this directory.
//!
//! Providers are synchronous and blocking. Discovery is registry and filesystem I/O, and
//! `spawn_blocking` handles that honestly; making the trait async would add lifetimes and
//! boxing to solve a problem this code does not have.

pub mod appx;
pub mod battle_net;
pub mod ea;
pub mod epic;
pub mod gog;
pub mod icons;
pub mod installed_apps;
pub mod riot;
pub mod rockstar;
pub mod schedule;
pub mod start_menu;
pub mod steam;
pub mod store;
pub mod ubisoft;
pub mod watch;
pub mod xbox;

mod util;

use std::io;

pub use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
pub use schedule::spawn as spawn_scheduler;
pub use schedule::{
    DiscoveryHandle, ProviderRegistry, ProviderStatus, ScanOutcome, ScanReason, ScanReport,
};

/// Why a provider produced nothing.
///
/// The distinction matters for diagnostics and for the promise that one failed source never
/// takes the rest down. "Steam is not installed" is a fact about the machine;
/// "Steam's library index would not parse" is something a user may need to act on, and the two
/// must not look the same on the diagnostics page.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// The source is not present on this machine. Expected, and logged quietly.
    #[error("{0}")]
    Unavailable(String),

    #[error("failed to read {path}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },

    /// The source is installed but its data did not look the way this build expects — the
    /// usual failure mode when a launcher changes format.
    #[error("{path} is not in a recognized format: {detail}")]
    Malformed { path: String, detail: String },

    /// A Windows API a provider depends on refused. Kept separate from `Io` because the fix is
    /// usually different (permissions, a missing component) and the path is not meaningful.
    #[error("{operation} failed: {detail}")]
    Platform { operation: String, detail: String },
}

impl DiscoveryError {
    /// Whether this means "nothing to do here" rather than "something went wrong".
    ///
    /// Drives log level and how the diagnostics page presents the provider — a user with no
    /// Epic install should not see a warning about Epic.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    /// Short machine-readable category, for the diagnostics payload.
    #[must_use]
    pub fn category(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "unavailable",
            Self::Io { .. } => "io",
            Self::Malformed { .. } => "malformed",
            Self::Platform { .. } => "platform",
        }
    }

    pub(crate) fn io(path: impl AsRef<std::path::Path>, source: io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }

    pub(crate) fn malformed(path: impl AsRef<std::path::Path>, detail: impl Into<String>) -> Self {
        Self::Malformed {
            path: path.as_ref().display().to_string(),
            detail: detail.into(),
        }
    }
}

/// One source of library items.
///
/// Implementations must be side-effect free apart from reading: discovery runs repeatedly and
/// in the background, so a provider that wrote to disk or started a launcher would be doing it
/// on a schedule the user never asked for.
pub trait Provider: Send + Sync + std::fmt::Debug {
    /// Stable identifier, used as the `source` on every item it produces and as the namespace
    /// of their `stable_id`s. Never change one after it ships — stored rows reference it.
    fn id(&self) -> &'static str;

    /// Human-readable name for diagnostics and the configuration app.
    fn display_name(&self) -> &'static str;

    /// Reads the machine and returns everything it found.
    ///
    /// A single unreadable entry should be skipped with a warning rather than failing the whole
    /// provider: one corrupt manifest must not hide the other forty games.
    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError>;

    /// Where a change means this provider's answer may have changed.
    ///
    /// Declared by the provider because knowing that Epic keeps its manifests in one directory
    /// and Ubisoft keeps its installs in one registry key is exactly the launcher-specific
    /// knowledge this interface keeps behind it. [`watch`] only takes the union.
    ///
    /// The default is nothing, which costs correctness only in latency: the scheduler's backstop
    /// pass still picks the change up.
    fn watch_targets(&self) -> Vec<watch::Target> {
        Vec::new()
    }
}

/// Every provider this build ships, in the order they are registered.
///
/// Ordering only affects log readability — scans run concurrently and results are keyed by
/// `stable_id`, so nothing here depends on it.
#[must_use]
pub fn default_providers() -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(start_menu::StartMenuProvider::new()),
        Box::new(installed_apps::InstalledAppsProvider::new()),
        Box::new(appx::AppxProvider::new()),
        Box::new(xbox::XboxProvider::new()),
        Box::new(steam::SteamProvider::new()),
        Box::new(epic::EpicProvider::new()),
        Box::new(riot::RiotProvider::new()),
        Box::new(rockstar::RockstarProvider::new()),
        Box::new(battle_net::BattleNetProvider::new()),
        Box::new(ubisoft::UbisoftProvider::new()),
        Box::new(ea::EaProvider::new()),
        Box::new(gog::GogProvider::new()),
    ]
}

/// The human-readable name for a provider id, or `None` for a source this build does not ship.
///
/// A row can outlive the provider that wrote it — an old profile, a build that dropped a
/// launcher — and such an item must still be findable, so callers fall back to the id rather
/// than hiding it.
#[must_use]
pub fn source_display_name(id: &str) -> Option<&'static str> {
    default_providers()
        .iter()
        .find(|provider| provider.id() == id)
        .map(|provider| provider.display_name())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn provider_ids_are_unique() {
        let providers = default_providers();
        let mut seen = HashSet::new();

        for provider in &providers {
            assert!(
                seen.insert(provider.id()),
                "two providers claim the id {}",
                provider.id()
            );
        }
    }

    #[test]
    fn provider_ids_are_usable_as_a_stable_id_namespace() {
        for provider in default_providers() {
            let id = provider.id();
            assert!(!id.is_empty(), "a provider has an empty id");
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{id} is not a plain lowercase identifier"
            );
            assert!(
                !provider.display_name().is_empty(),
                "{id} has no display name"
            );
        }
    }

    /// An unavailable source is a fact about the machine, not a fault to report.
    #[test]
    fn unavailable_is_distinguished_from_failure() {
        assert!(DiscoveryError::Unavailable("no steam".to_owned()).is_unavailable());
        assert!(
            !DiscoveryError::Malformed {
                path: "x".to_owned(),
                detail: "y".to_owned()
            }
            .is_unavailable()
        );
    }
}
