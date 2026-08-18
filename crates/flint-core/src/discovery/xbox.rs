//! Xbox and Game Pass titles (spec §6.2).
//!
//! Xbox PC games are MSIX packages, so they arrive through the same WinRT enumeration as every
//! other packaged app and launch the same way — by Application User Model ID. What this
//! provider adds is that they are *games*, which changes how they rank and how they present.
//!
//! The signal is the install location. Titles installed through the Xbox app go to
//! `<drive>:\XboxGames\<Title>\Content`, a location nothing else uses. Known limitation: a game
//! bought from the Microsoft Store and installed as an ordinary package is indistinguishable
//! from an application here and will appear as one. That is a smaller wrong answer than
//! guessing from a package name, and §6.4 lets the user correct it.

use std::ffi::OsStr;

use flint_proto::library::{ItemKind, LibraryItem};

use super::appx::{self, PackageEntry};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "xbox";

/// The directory Xbox app installs live under.
const GAMES_ROOT: &str = "XboxGames";

/// The Xbox app's own package family prefix, used only to tell "no games installed" apart from
/// "the Xbox app is not on this machine".
const XBOX_APP_FAMILY_PREFIX: &str = "Microsoft.GamingApp_";

/// Whether a packaged app is an Xbox title.
///
/// Shared with [`super::appx`], which excludes exactly what this includes. One predicate, so the
/// two providers cannot disagree and produce a duplicate or a hole.
#[must_use]
pub fn is_game(entry: &PackageEntry) -> bool {
    entry.install_path.as_ref().is_some_and(|path| {
        path.components().any(|component| {
            component
                .as_os_str()
                .eq_ignore_ascii_case(OsStr::new(GAMES_ROOT))
        })
    })
}

#[derive(Debug, Default)]
pub struct XboxProvider;

impl XboxProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for XboxProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Xbox"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let entries = appx::entries()?;

        let xbox_app_installed = entries
            .iter()
            .any(|entry| entry.family_name.starts_with(XBOX_APP_FAMILY_PREFIX));

        let items: Vec<_> = entries
            .into_iter()
            .filter(is_game)
            .map(|entry| entry.into_item(SOURCE, ItemKind::Game))
            .collect();

        if items.is_empty() && !xbox_app_installed {
            return Err(DiscoveryError::Unavailable(
                "the Xbox app is not installed".to_owned(),
            ));
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // The same packaged-app signal `appx` uses; the union collapses them to one watch.
        super::appx::AppxProvider::new().watch_targets()
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(install_path: Option<&str>) -> PackageEntry {
        PackageEntry {
            family_name: "Publisher.Title_abc123".to_owned(),
            install_path: install_path.map(PathBuf::from),
            app_user_model_id: "Publisher.Title_abc123!Game".to_owned(),
            display_name: "Title".to_owned(),
        }
    }

    #[test]
    fn a_title_under_the_xbox_games_root_is_a_game() {
        assert!(is_game(&entry(Some(
            r"C:\XboxGames\Forza Horizon 5\Content"
        ))));
        assert!(is_game(&entry(Some(r"D:\xboxgames\Halo Infinite\Content"))));
    }

    #[test]
    fn an_ordinary_package_is_not_a_game() {
        assert!(!is_game(&entry(Some(
            r"C:\Program Files\WindowsApps\Publisher.Title_1.0.0.0_x64__abc123"
        ))));
        assert!(!is_game(&entry(None)));
    }

    /// The two providers partition the same set; anything else means a duplicate or a hole.
    #[test]
    fn appx_and_xbox_never_claim_the_same_package() {
        let appx_items = super::super::appx::AppxProvider::new()
            .discover()
            .expect("packages should enumerate");

        let xbox_items = match XboxProvider::new().discover() {
            Ok(items) => items,
            // No Xbox app on this machine, so there is nothing to overlap with.
            Err(error) if error.is_unavailable() => return,
            Err(error) => panic!("unexpected failure: {error}"),
        };

        for xbox in &xbox_items {
            let aumid = xbox.launch.target();
            assert!(
                !appx_items.iter().any(|item| item.launch.target() == aumid),
                "{aumid} was reported by both providers"
            );
            assert_eq!(xbox.kind, ItemKind::Game);
        }
    }
}
