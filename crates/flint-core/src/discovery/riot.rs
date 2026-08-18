//! Riot Games (spec §6.2).
//!
//! Riot's installer writes a metadata directory per installed product and patchline, named
//! `<product>.<patchline>` — `valorant.live`, `league_of_legends.pbe`. A `.ok` marker file
//! inside means the install finished; the directory exists without it for products the client
//! merely knows about, which is why the marker rather than the directory is the signal.
//!
//! Everything launches through `RiotClientServices.exe --launch-product=… --launch-patchline=…`,
//! the same command Riot's own shortcuts use. For VALORANT this is not a preference: the game
//! requires the Vanguard anti-cheat driver, which the client is responsible for bringing up.
//! Running `VALORANT.exe` directly is the exact failure §6.3 warns about.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use serde::Deserialize;
use tracing::debug;

use super::util::{env_dir, read_dir, readable_name};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "riot";

/// Riot's shared data directory, relative to `%ProgramData%`.
const RIOT_TAIL: &str = "Riot Games";

/// The client's own metadata directory, which is not a game.
const CLIENT_PRODUCT: &str = "riot client";

/// Names Riot's product ids do not spell out.
///
/// A short table rather than a lookup: these are the products Riot ships, they change rarely,
/// and the alternative — `readable_name("league_of_legends")` giving "league of legends" — is
/// a visibly worse result for the four titles most users have.
const PRODUCT_NAMES: &[(&str, &str)] = &[
    ("valorant", "VALORANT"),
    ("league_of_legends", "League of Legends"),
    ("bacon", "Legends of Runeterra"),
    ("lor", "Legends of Runeterra"),
    ("teamfighttactics", "Teamfight Tactics"),
    ("lion", "2XKO"),
];

/// Patchlines other than this one get their name in the title, because they are a deliberate
/// choice the user made and two identically named entries would be unusable.
const DEFAULT_PATCHLINE: &str = "live";

/// `RiotClientInstalls.json`: where the client executable lives.
#[derive(Debug, Deserialize)]
struct ClientInstalls {
    #[serde(default)]
    rc_default: Option<String>,
    #[serde(default)]
    rc_live: Option<String>,
}

#[derive(Debug, Default)]
pub struct RiotProvider {
    /// Overridden by tests so the walk runs against a fixture.
    riot_dir: Option<PathBuf>,
}

impl RiotProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn rooted_at(riot_dir: PathBuf) -> Self {
        Self {
            riot_dir: Some(riot_dir),
        }
    }

    fn riot_dir(&self) -> Option<PathBuf> {
        self.riot_dir
            .clone()
            .or_else(|| env_dir("ProgramData").map(|dir| dir.join(RIOT_TAIL)))
            .filter(|dir| dir.is_dir())
    }
}

impl Provider for RiotProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Riot Games"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let riot_dir = self.riot_dir().ok_or_else(|| {
            DiscoveryError::Unavailable("Riot Games is not installed on this machine".to_owned())
        })?;

        let client = client_path(&riot_dir).ok_or_else(|| {
            DiscoveryError::Unavailable(
                "the Riot client executable could not be located".to_owned(),
            )
        })?;

        let metadata_dir = riot_dir.join("Metadata");
        if !metadata_dir.is_dir() {
            // The client is installed but has never fetched anything.
            return Ok(Vec::new());
        }

        let mut items = Vec::new();

        for entry in read_dir(&metadata_dir)? {
            let path = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }

            let Some(dir_name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };

            match product_item(&client, &path, dir_name) {
                Some(item) => items.push(item),
                None => debug!(
                    product = dir_name,
                    "skipped a Riot product that is not installed"
                ),
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // Watched recursively, because the signal is the `.ok` marker one level down: the
        // metadata directory itself appears before the install has finished.
        match self.riot_dir() {
            Some(dir) => vec![Target::directory(dir.join("Metadata"))],
            None => Vec::new(),
        }
    }
}

/// Where `RiotClientServices.exe` lives, from the installs index the client maintains.
fn client_path(riot_dir: &Path) -> Option<PathBuf> {
    let index = riot_dir.join("RiotClientInstalls.json");
    let text = std::fs::read_to_string(index).ok()?;
    let installs: ClientInstalls = serde_json::from_str(&text).ok()?;

    installs
        .rc_default
        .or(installs.rc_live)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

/// One `<product>.<patchline>` metadata directory, if it holds a finished install.
fn product_item(client: &Path, dir: &Path, dir_name: &str) -> Option<LibraryItem> {
    if dir_name.eq_ignore_ascii_case(CLIENT_PRODUCT) {
        return None;
    }

    // The marker Riot writes when an install completes. Metadata directories exist for products
    // the client knows about but has not installed, so the directory alone means nothing.
    if !dir.join(format!("{dir_name}.ok")).is_file() {
        return None;
    }

    let (product, patchline) = dir_name.split_once('.')?;

    let mut item = LibraryItem::new(
        format!("{SOURCE}:{dir_name}"),
        SOURCE,
        ItemKind::Game,
        title(product, patchline),
        LaunchTarget::Executable {
            path: client.to_str()?.to_owned(),
            args: Some(format!(
                "--launch-product={product} --launch-patchline={patchline}"
            )),
            working_dir: client.parent().and_then(Path::to_str).map(str::to_owned),
        },
    );

    item.metadata = BTreeMap::from([
        ("product".to_owned(), product.to_owned()),
        ("patchline".to_owned(), patchline.to_owned()),
    ]);

    // Riot caches the title's icon next to its metadata, which saves extracting one later.
    let icon = dir.join(format!("{dir_name}.ico"));
    if icon.is_file()
        && let Some(icon) = icon.to_str()
    {
        item.icon_path = Some(icon.to_owned());
    }

    Some(item)
}

fn title(product: &str, patchline: &str) -> String {
    let name = PRODUCT_NAMES
        .iter()
        .find(|(id, _)| *id == product)
        .map_or_else(|| readable_name(product), |(_, name)| (*name).to_owned());

    if patchline.eq_ignore_ascii_case(DEFAULT_PATCHLINE) {
        name
    } else {
        format!("{name} ({})", patchline.to_uppercase())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        /// The client path exactly as the installs index records it. Riot writes forward
        /// slashes there even on Windows, and the launch target carries that spelling through.
        client: String,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("flint-riot-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("Metadata")).expect("fixture should be creatable");

            let client_dir = root.join("Riot Client");
            std::fs::create_dir_all(&client_dir).expect("client dir should be creatable");
            let client = client_dir.join("RiotClientServices.exe");
            std::fs::write(&client, b"").expect("client should be writable");

            let recorded = client.to_string_lossy().replace('\\', "/");
            std::fs::write(
                root.join("RiotClientInstalls.json"),
                format!(r#"{{ "rc_default": "{recorded}" }}"#),
            )
            .expect("installs index should be writable");

            Self {
                root,
                client: recorded,
            }
        }

        /// A metadata directory. `installed` writes the `.ok` marker.
        fn product(&self, dir_name: &str, installed: bool) -> &Self {
            let dir = self.root.join("Metadata").join(dir_name);
            std::fs::create_dir_all(&dir).expect("product dir should be creatable");
            std::fs::write(dir.join(format!("{dir_name}.product_settings.yaml")), b"")
                .expect("settings should be writable");
            if installed {
                std::fs::write(dir.join(format!("{dir_name}.ok")), b"")
                    .expect("marker should be writable");
            }
            self
        }

        fn icon(&self, dir_name: &str) -> &Self {
            let dir = self.root.join("Metadata").join(dir_name);
            std::fs::write(dir.join(format!("{dir_name}.ico")), b"")
                .expect("icon should be writable");
            self
        }

        fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
            RiotProvider::rooted_at(self.root.clone()).discover()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn an_installed_title_launches_through_the_riot_client() {
        let fixture = Fixture::new("basic");
        fixture.product("valorant.live", true);

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "riot:valorant.live");
        assert_eq!(items[0].display_name, "VALORANT");
        assert_eq!(items[0].kind, ItemKind::Game);
        assert_eq!(
            items[0].launch,
            LaunchTarget::Executable {
                path: fixture.client.clone(),
                args: Some("--launch-product=valorant --launch-patchline=live".to_owned()),
                working_dir: Path::new(&fixture.client)
                    .parent()
                    .map(|dir| dir.to_string_lossy().into_owned()),
            },
            "§6.3: VALORANT needs the client to bring up Vanguard before the game starts"
        );
    }

    /// Metadata directories exist for products the client knows about but has not installed.
    #[test]
    fn a_product_without_the_completion_marker_is_not_offered() {
        let fixture = Fixture::new("not-installed");
        fixture
            .product("valorant.live", true)
            .product("league_of_legends.pbe", false);

        let items = fixture.discover().expect("should succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "riot:valorant.live");
    }

    #[test]
    fn the_client_itself_is_not_a_game() {
        let fixture = Fixture::new("client");
        fixture.product("Riot Client", true);

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    #[test]
    fn a_non_live_patchline_says_so_in_its_name() {
        let fixture = Fixture::new("patchline");
        fixture
            .product("league_of_legends.live", true)
            .product("league_of_legends.pbe", true);

        let items = fixture.discover().expect("should succeed");
        let names: Vec<_> = items
            .iter()
            .map(|item| item.display_name.as_str())
            .collect();

        assert!(names.contains(&"League of Legends"));
        assert!(names.contains(&"League of Legends (PBE)"));
    }

    #[test]
    fn the_cached_icon_is_picked_up_when_riot_has_written_one() {
        let fixture = Fixture::new("icon");
        fixture.product("valorant.live", true).icon("valorant.live");

        let items = fixture.discover().expect("should succeed");

        assert!(
            items[0]
                .icon_path
                .as_deref()
                .is_some_and(|path| path.ends_with("valorant.live.ico"))
        );
    }

    #[test]
    fn an_unknown_product_still_gets_a_usable_name() {
        let fixture = Fixture::new("unknown");
        fixture.product("some_new_game.live", true);

        let items = fixture.discover().expect("should succeed");

        assert_eq!(items[0].display_name, "some new game");
    }

    #[test]
    fn a_machine_without_riot_reports_itself_unavailable() {
        let missing = std::env::temp_dir().join("flint-riot-absent");
        let _ = std::fs::remove_dir_all(&missing);

        let error = RiotProvider::rooted_at(missing)
            .discover()
            .expect_err("should be unavailable");

        assert!(error.is_unavailable());
    }
}
