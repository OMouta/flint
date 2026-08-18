//! Rockstar Games (spec §6.2).
//!
//! Each installed title registers `HKLM\SOFTWARE\Rockstar Games\<Title>` with an `InstallFolder`.
//! There is no protocol handler and no documented launcher command, so the entry point is the
//! title's own executable — which is the officially supported one: `PlayGTAV.exe` exists
//! precisely to hand off to the Rockstar launcher, and starting it is what a desktop shortcut
//! created by the installer does.
//!
//! The launcher and Social Club register under the same key and are skipped: they are
//! infrastructure, and the launcher already appears through the uninstall registry as the
//! application it is.

use std::path::PathBuf;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{find_primary_executable, string_value, subkey_names};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "rockstar";

const ROOT_KEY: &str = r"SOFTWARE\Rockstar Games";

/// Subkeys that are not titles.
const NOT_A_TITLE: &[&str] = &["launcher", "rockstar games social club", "social club"];

/// Values naming the install directory of a title the Rockstar launcher owns.
///
/// Only the unsuffixed names. Rockstar records copies bought elsewhere under a storefront
/// suffix — `InstallFolderEpic`, `InstallFolderSteam` — and those titles belong to that
/// storefront's provider, which knows the launch mechanism that keeps entitlement and updates
/// working. Reading a suffixed value here would produce a duplicate that launches the wrong way.
const INSTALL_VALUES: &[&str] = &["InstallFolder", "InstallLocation"];

#[derive(Debug, Default)]
pub struct RockstarProvider;

impl RockstarProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for RockstarProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Rockstar Games"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        // Rockstar installers are 32-bit, so the keys land in the redirected view.
        let root = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(ROOT_KEY, KEY_READ | KEY_WOW64_32KEY)
            .map_err(|_| {
                DiscoveryError::Unavailable("no Rockstar Games titles are registered".to_owned())
            })?;

        let mut items = Vec::new();

        for name in subkey_names(&root) {
            if NOT_A_TITLE
                .iter()
                .any(|skip| name.eq_ignore_ascii_case(skip))
            {
                continue;
            }

            let Ok(key) = root.open_subkey_with_flags(&name, KEY_READ | KEY_WOW64_32KEY) else {
                continue;
            };

            if let Some(item) = title_item(&name, &key) {
                items.push(item);
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        vec![Target::machine_key_wow32(ROOT_KEY)]
    }
}

fn title_item(name: &str, key: &RegKey) -> Option<LibraryItem> {
    let install_dir = INSTALL_VALUES
        .iter()
        .find_map(|value| string_value(key, value))
        .map(|dir| PathBuf::from(dir.trim_end_matches(['\\', '/'])))
        .filter(|dir| dir.is_dir())?;

    // Rockstar records no entry point, so it has to be inferred. `find_primary_executable`
    // returns nothing when the directory is ambiguous rather than guessing, which is the right
    // trade: a missing item is recoverable through §6.4, a wrong one is a broken result.
    let executable = find_primary_executable(&install_dir, name)?;

    Some(
        LibraryItem::new(
            format!("{SOURCE}:{}", name.to_ascii_lowercase()),
            SOURCE,
            ItemKind::Game,
            name,
            LaunchTarget::Executable {
                path: executable.to_str()?.to_owned(),
                args: None,
                working_dir: install_dir.to_str().map(str::to_owned),
            },
        )
        .with_metadata("install_location", install_dir.to_str()?),
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn infrastructure_keys_are_not_treated_as_titles() {
        for name in ["Launcher", "Rockstar Games Social Club", "social club"] {
            assert!(
                NOT_A_TITLE
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip)),
                "{name} should be skipped"
            );
        }

        for name in ["Grand Theft Auto V", "GTAV Enhanced", "Max Payne 3"] {
            assert!(
                !NOT_A_TITLE
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip)),
                "{name} should not be skipped"
            );
        }
    }

    /// A title bought on Epic or Steam registers under a suffixed value and is that
    /// storefront's to launch. Matching it here would duplicate the item and bypass the
    /// launcher that owns it.
    #[test]
    fn a_storefront_suffixed_install_value_is_not_one_of_ours() {
        for suffixed in [
            "InstallFolderEpic",
            "InstallFolderSteam",
            "InstallLocationEpic",
        ] {
            assert!(
                !INSTALL_VALUES.contains(&suffixed),
                "{suffixed} belongs to another storefront's provider"
            );
        }
    }

    /// Reads the real machine, so it asserts on invariants rather than on a fixed library.
    #[test]
    fn every_discovered_title_points_at_an_executable_that_exists() {
        let items = match RockstarProvider::new().discover() {
            Ok(items) => items,
            Err(error) if error.is_unavailable() => return,
            Err(error) => panic!("unexpected failure: {error}"),
        };

        for item in &items {
            assert_eq!(item.source, SOURCE);
            assert_eq!(item.kind, ItemKind::Game);
            match &item.launch {
                LaunchTarget::Executable { path, .. } => {
                    assert!(
                        std::path::Path::new(path).is_file(),
                        "{} points at a missing executable: {path}",
                        item.display_name
                    );
                }
                other => panic!("expected an executable, got {other:?}"),
            }
        }
    }
}
