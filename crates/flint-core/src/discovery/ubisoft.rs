//! Ubisoft Connect (spec §6.2).
//!
//! Ubisoft registers one key per installed title under
//! `HKLM\SOFTWARE\Ubisoft\Launcher\Installs\<game id>`, holding the install directory. The key
//! name is the launcher's own game id, which is what `uplay://launch/<id>/0` takes — the
//! protocol Ubisoft's own shortcuts use, and the one that keeps Connect's overlay, cloud saves,
//! and update path intact (spec §6.3).
//!
//! The registry records no display name, so it comes from the install directory. That is
//! usually the title spelled out (`Assassin's Creed Odyssey`) and occasionally not; §6.4 lets
//! the user rename, and a plausible name is worth more than no item.

use std::path::PathBuf;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{readable_name, string_value, subkey_names};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "ubisoft";

const INSTALLS_KEY: &str = r"SOFTWARE\Ubisoft\Launcher\Installs";

#[derive(Debug, Default)]
pub struct UbisoftProvider;

impl UbisoftProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for UbisoftProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Ubisoft Connect"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let installs = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(INSTALLS_KEY, KEY_READ | KEY_WOW64_32KEY)
            .map_err(|_| {
                DiscoveryError::Unavailable("Ubisoft Connect is not installed".to_owned())
            })?;

        let mut items = Vec::new();

        for game_id in subkey_names(&installs) {
            let Ok(key) = installs.open_subkey_with_flags(&game_id, KEY_READ | KEY_WOW64_32KEY)
            else {
                continue;
            };

            if let Some(item) = title_item(&game_id, &key) {
                items.push(item);
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        vec![Target::machine_key_wow32(INSTALLS_KEY)]
    }
}

fn title_item(game_id: &str, key: &RegKey) -> Option<LibraryItem> {
    let install_dir = string_value(key, "InstallDir")
        .map(|dir| PathBuf::from(dir.trim_end_matches(['\\', '/'])))
        .filter(|dir| dir.is_dir())?;

    let name = install_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(readable_name)
        .filter(|name| !name.is_empty())?;

    Some(
        LibraryItem::new(
            format!("{SOURCE}:{game_id}"),
            SOURCE,
            ItemKind::Game,
            name,
            LaunchTarget::Url {
                // The trailing `0` is the launch-parameter slot; Ubisoft's own shortcuts pass it.
                url: format!("uplay://launch/{game_id}/0"),
            },
        )
        .with_metadata("game_id", game_id)
        .with_metadata("install_location", install_dir.to_str()?),
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    /// Reads the real machine, so it asserts on invariants rather than on a fixed library.
    #[test]
    fn every_discovered_title_launches_through_ubisoft_connect() {
        let items = match UbisoftProvider::new().discover() {
            Ok(items) => items,
            Err(error) if error.is_unavailable() => return,
            Err(error) => panic!("unexpected failure: {error}"),
        };

        for item in &items {
            assert_eq!(item.source, SOURCE);
            assert_eq!(item.kind, ItemKind::Game);
            assert!(!item.display_name.is_empty());
            assert!(
                item.launch.target().starts_with("uplay://launch/"),
                "{} does not go through Ubisoft Connect",
                item.display_name
            );
            assert!(item.metadata.contains_key("game_id"));
        }
    }
}
