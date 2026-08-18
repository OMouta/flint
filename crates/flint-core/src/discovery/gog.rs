//! GOG (spec §6.2).
//!
//! GOG registers each installed game under `HKLM\SOFTWARE\GOG.com\Games\<product id>` with the
//! title, the install path, and the executable — the most complete registration of any launcher
//! here, so nothing has to be inferred.
//!
//! Launching goes through GOG Galaxy when it is installed and falls back to the executable when
//! it is not. That fallback is not a bypass: GOG games are DRM-free by policy and their
//! installers create desktop shortcuts to the executable, so running it directly is a supported
//! way to start them. When Galaxy is present it still gets to do the launching, because that is
//! what keeps playtime tracking, cloud saves, and the overlay working (spec §6.3).
//!
//! **Unverified against a real install.** No machine used during development had GOG, so the
//! value names here come from GOG's documented registry layout rather than from observation.

use std::path::PathBuf;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{hklm_wow32, is_plausible_entry_point, string_value, subkey_names};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "gog";

const GAMES_KEY: &str = r"SOFTWARE\GOG.com\Games";
const GALAXY_KEY: &str = r"SOFTWARE\GOG.com\GalaxyClient\paths";

#[derive(Debug, Default)]
pub struct GogProvider;

impl GogProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for GogProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "GOG"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let games = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(GAMES_KEY, KEY_READ | KEY_WOW64_32KEY)
            .map_err(|_| DiscoveryError::Unavailable("no GOG games are registered".to_owned()))?;

        let galaxy_installed = hklm_wow32(GALAXY_KEY)
            .as_ref()
            .and_then(|key| string_value(key, "client"))
            .is_some_and(|path| PathBuf::from(path).is_dir());

        let mut items = Vec::new();

        for product_id in subkey_names(&games) {
            let Ok(key) = games.open_subkey_with_flags(&product_id, KEY_READ | KEY_WOW64_32KEY)
            else {
                continue;
            };

            if let Some(item) = game_item(&product_id, &key, galaxy_installed) {
                items.push(item);
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        vec![Target::machine_key_wow32(GAMES_KEY)]
    }
}

fn game_item(product_id: &str, key: &RegKey, galaxy_installed: bool) -> Option<LibraryItem> {
    let name = string_value(key, "gameName").or_else(|| string_value(key, "startMenu"))?;
    let install_dir = string_value(key, "path")
        .map(|dir| PathBuf::from(dir.trim_end_matches(['\\', '/'])))
        .filter(|dir| dir.is_dir())?;

    let launch = if galaxy_installed {
        LaunchTarget::Url {
            url: format!("goggalaxy://openGameView/{product_id}"),
        }
    } else {
        let executable = string_value(key, "exe")
            .map(PathBuf::from)
            // `exe` is recorded relative to `path` on some titles and absolute on others.
            .map(|exe| {
                if exe.is_absolute() {
                    exe
                } else {
                    install_dir.join(exe)
                }
            })
            .filter(|exe| is_plausible_entry_point(exe) && exe.is_file())?;

        LaunchTarget::Executable {
            path: executable.to_str()?.to_owned(),
            args: None,
            working_dir: install_dir.to_str().map(str::to_owned),
        }
    };

    Some(
        LibraryItem::new(
            format!("{SOURCE}:{product_id}"),
            SOURCE,
            ItemKind::Game,
            name,
            launch,
        )
        .with_metadata("product_id", product_id)
        .with_metadata("install_location", install_dir.to_str()?),
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn discovery_either_finds_launchable_games_or_reports_itself_unavailable() {
        let items = match GogProvider::new().discover() {
            Ok(items) => items,
            Err(error) if error.is_unavailable() => return,
            Err(error) => panic!("unexpected failure: {error}"),
        };

        for item in &items {
            assert_eq!(item.source, SOURCE);
            assert_eq!(item.kind, ItemKind::Game);
            assert!(!item.display_name.is_empty());

            match &item.launch {
                LaunchTarget::Url { url } => assert!(url.starts_with("goggalaxy://")),
                LaunchTarget::Executable { path, .. } => {
                    assert!(std::path::Path::new(path).is_file(), "{path} is missing");
                }
                other => panic!("unexpected launch target: {other:?}"),
            }
        }
    }
}
