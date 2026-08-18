//! Battle.net (spec §6.2).
//!
//! Blizzard's own product database is an undocumented binary format that has changed shape more
//! than once, so this reads the uninstall registry instead: every Battle.net product registers
//! there with `Publisher = Blizzard Entertainment` and an uninstall command carrying its product
//! code, `Battle.net.exe --uninstall --uid=<code>_<locale>`.
//!
//! Titles launch through `battlenet://<product code>`, which the client registers as a protocol
//! handler. That is the mechanism Blizzard's own web "Play" buttons use, and it keeps the
//! client's update, entitlement, and anti-cheat path intact (spec §6.3).
//!
//! **Unverified against a real install.** No machine used during development had Battle.net, so
//! the registry shape here is from Blizzard's documented uninstall command and the launcher's
//! registered protocol, not from observation. The provider fails closed — an entry it cannot
//! read produces nothing rather than a guess.

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::RegKey;
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{string_value, subkey_names};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "battle_net";

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

/// The publisher every Battle.net product registers under.
const PUBLISHER: &str = "Blizzard Entertainment";

/// The client itself, which is an application rather than a game.
const CLIENT_NAMES: &[&str] = &["battle.net", "blizzard battle.net"];

#[derive(Debug, Default)]
pub struct BattleNetProvider;

impl BattleNetProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for BattleNetProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Battle.net"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let uninstall = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(UNINSTALL_KEY, KEY_READ | KEY_WOW64_32KEY)
            .map_err(|error| DiscoveryError::Platform {
                operation: "opening the uninstall registry".to_owned(),
                detail: error.to_string(),
            })?;

        let mut items = Vec::new();
        let mut saw_blizzard = false;

        for name in subkey_names(&uninstall) {
            let Ok(key) = uninstall.open_subkey_with_flags(&name, KEY_READ | KEY_WOW64_32KEY)
            else {
                continue;
            };

            if !string_value(&key, "Publisher")
                .is_some_and(|publisher| publisher.eq_ignore_ascii_case(PUBLISHER))
            {
                continue;
            }
            saw_blizzard = true;

            if let Some(item) = product_item(&key) {
                items.push(item);
            }
        }

        if !saw_blizzard {
            return Err(DiscoveryError::Unavailable(
                "Battle.net is not installed on this machine".to_owned(),
            ));
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // Shared with the installed-applications provider; the union collapses them to one.
        vec![Target::machine_key_wow32(UNINSTALL_KEY)]
    }
}

fn product_item(key: &RegKey) -> Option<LibraryItem> {
    let display_name = string_value(key, "DisplayName")?;

    if CLIENT_NAMES
        .iter()
        .any(|client| display_name.eq_ignore_ascii_case(client))
    {
        return None;
    }

    let product_code = product_code(&string_value(key, "UninstallString")?)?;

    let mut item = LibraryItem::new(
        format!("{SOURCE}:{}", product_code.to_ascii_lowercase()),
        SOURCE,
        ItemKind::Game,
        display_name,
        LaunchTarget::Url {
            url: format!("battlenet://{product_code}"),
        },
    )
    .with_metadata("product_code", &product_code);

    if let Some(install_location) = string_value(key, "InstallLocation") {
        item.metadata
            .insert("install_location".to_owned(), install_location);
    }

    Some(item)
}

/// Extracts the product code from `… --uninstall --uid=<code>_<locale>`.
///
/// The locale suffix is dropped: `battlenet://` takes the product, not the localized install.
fn product_code(uninstall_command: &str) -> Option<String> {
    let after = uninstall_command.split("--uid=").nth(1)?;

    let value = after
        .split_whitespace()
        .next()?
        .trim_matches('"')
        .trim_end_matches(',');

    // Codes are short lowercase identifiers — `wow`, `pro` (Overwatch), `d3`. Anything with a
    // separator carries a locale or platform suffix that the protocol does not want.
    let code = value.split('_').next()?;

    (!code.is_empty()).then(|| code.to_owned())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn the_product_code_comes_out_of_the_uninstall_command() {
        assert_eq!(
            product_code(
                r#""C:\Program Files (x86)\Battle.net\Battle.net.exe" --uninstall --uid=wow_enus --lang=enUS"#
            ),
            Some("wow".to_owned())
        );
        assert_eq!(
            product_code(r"C:\Battle.net\Battle.net.exe --uninstall --uid=pro"),
            Some("pro".to_owned())
        );
    }

    #[test]
    fn a_command_without_a_product_code_yields_nothing() {
        assert_eq!(product_code("MsiExec.exe /X{GUID}"), None);
        assert_eq!(product_code("Battle.net.exe --uninstall --uid="), None);
    }

    #[test]
    fn the_client_itself_is_not_a_game() {
        for name in ["Battle.net", "Blizzard Battle.net", "BATTLE.NET"] {
            assert!(
                CLIENT_NAMES
                    .iter()
                    .any(|client| name.eq_ignore_ascii_case(client)),
                "{name} should be recognized as the client"
            );
        }
    }

    /// On a machine without Battle.net this asserts the graceful path; on one with it, that
    /// every item launches through the client (spec §6.3).
    #[test]
    fn discovery_either_finds_launchable_titles_or_reports_itself_unavailable() {
        match BattleNetProvider::new().discover() {
            Ok(items) => {
                for item in &items {
                    assert_eq!(item.kind, ItemKind::Game);
                    assert!(
                        item.launch.target().starts_with("battlenet://"),
                        "{} does not go through the client",
                        item.display_name
                    );
                }
            }
            Err(error) => assert!(error.is_unavailable(), "unexpected failure: {error}"),
        }
    }
}
