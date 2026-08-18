//! EA app (spec §6.2).
//!
//! EA titles register under `HKLM\SOFTWARE\EA Games\<title>` with an install directory, and
//! separately under the uninstall registry with an `origin2://` command carrying the offer id.
//! The offer id is what the launch protocol takes, so this joins the two: the `EA Games` key
//! says what is installed, the uninstall entry says how EA identifies it.
//!
//! `origin2://game/launch?offerIds=<id>` is the protocol EA's own shortcuts use. Running the
//! game executable directly skips EA's entitlement check and, for titles that need it, the EA
//! anti-cheat service — the failure §6.3 warns about.
//!
//! **Unverified against a real install.** No machine used during development had the EA app.
//! Titles whose offer id cannot be established are dropped rather than launched by executable,
//! because a game that starts and immediately fails an entitlement check is a worse result than
//! one that is missing.

use std::collections::HashMap;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{readable_name, string_value, subkey_names};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "ea";

const GAMES_KEY: &str = r"SOFTWARE\EA Games";
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

/// The protocol scheme EA registers, and the marker for an entry this provider owns.
const LAUNCH_SCHEME: &str = "origin2://";

#[derive(Debug, Default)]
pub struct EaProvider;

impl EaProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for EaProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "EA app"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let games = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(GAMES_KEY, KEY_READ | KEY_WOW64_32KEY)
            .map_err(|_| DiscoveryError::Unavailable("no EA games are registered".to_owned()))?;

        let offers = offer_ids_by_name();
        let mut items = Vec::new();

        for key_name in subkey_names(&games) {
            let Ok(key) = games.open_subkey_with_flags(&key_name, KEY_READ | KEY_WOW64_32KEY)
            else {
                continue;
            };

            let name =
                string_value(&key, "DisplayName").unwrap_or_else(|| readable_name(&key_name));

            // No offer id means no supported way to start it. Dropping the item is better than
            // launching past EA's entitlement check and failing in the game's own error dialog.
            let Some(offer_id) = offers.get(&name.to_ascii_lowercase()) else {
                continue;
            };

            let mut item = LibraryItem::new(
                format!("{SOURCE}:{offer_id}"),
                SOURCE,
                ItemKind::Game,
                &name,
                LaunchTarget::Url {
                    url: format!("{LAUNCH_SCHEME}game/launch?offerIds={offer_id}"),
                },
            )
            .with_metadata("offer_id", offer_id);

            if let Some(install_dir) =
                string_value(&key, "Install Dir").or_else(|| string_value(&key, "InstallDir"))
            {
                item.metadata
                    .insert("install_location".to_owned(), install_dir);
            }

            items.push(item);
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // The uninstall key too, because that is where the offer id lives -- a title can
        // appear in one and not yet the other.
        vec![
            Target::machine_key_wow32(GAMES_KEY),
            Target::machine_key_wow32(UNINSTALL_KEY),
        ]
    }
}

/// Offer ids from the uninstall registry, keyed by lowercased display name.
///
/// The `EA Games` key holds no offer id and the uninstall entry holds no reliable install
/// directory, so the display name is the only thing the two share.
fn offer_ids_by_name() -> HashMap<String, String> {
    let Ok(uninstall) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(UNINSTALL_KEY, KEY_READ | KEY_WOW64_32KEY)
    else {
        return HashMap::new();
    };

    let mut offers = HashMap::new();

    for name in subkey_names(&uninstall) {
        let Ok(key) = uninstall.open_subkey_with_flags(&name, KEY_READ | KEY_WOW64_32KEY) else {
            continue;
        };

        let (Some(display_name), Some(command)) = (
            string_value(&key, "DisplayName"),
            string_value(&key, "UninstallString"),
        ) else {
            continue;
        };

        if let Some(offer_id) = offer_id(&command) {
            offers.insert(display_name.to_ascii_lowercase(), offer_id);
        }
    }

    offers
}

/// Pulls the offer id out of an `origin2://game/uninstall?offerIds=<id>` command.
fn offer_id(uninstall_command: &str) -> Option<String> {
    if !uninstall_command.contains(LAUNCH_SCHEME) {
        return None;
    }

    let after = uninstall_command.split("offerIds=").nth(1)?;

    let id: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();

    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn the_offer_id_comes_out_of_the_uninstall_command() {
        assert_eq!(
            offer_id(r#""C:\EA\EADesktop.exe" origin2://game/uninstall?offerIds=1042083"#),
            Some("1042083".to_owned())
        );
        assert_eq!(
            offer_id("origin2://game/uninstall?offerIds=OFB-EAST123&foo=bar"),
            Some("OFB".to_owned()),
            "the id stops at the first separator"
        );
    }

    #[test]
    fn a_command_from_another_installer_yields_nothing() {
        assert_eq!(offer_id("MsiExec.exe /X{GUID}"), None);
        assert_eq!(offer_id(r"C:\Steam\steam.exe steam://uninstall/730"), None);
    }

    #[test]
    fn discovery_either_finds_launchable_titles_or_reports_itself_unavailable() {
        let items = match EaProvider::new().discover() {
            Ok(items) => items,
            Err(error) if error.is_unavailable() => return,
            Err(error) => panic!("unexpected failure: {error}"),
        };

        for item in &items {
            assert_eq!(item.kind, ItemKind::Game);
            assert!(
                item.launch.target().starts_with(LAUNCH_SCHEME),
                "{} does not go through the EA app",
                item.display_name
            );
        }
    }
}
