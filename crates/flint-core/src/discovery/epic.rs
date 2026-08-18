//! Epic Games (spec §6.2).
//!
//! The Epic launcher writes one JSON manifest per installed title into a shared directory, and
//! that directory is the whole source — no registry, no network, so §35.5's offline requirement
//! holds.
//!
//! Titles launch through `com.epicgames.launcher://apps/<namespace>:<catalog item>:<app name>`.
//! The triple is what Epic's own shortcuts use; the launcher resolves it, handles entitlement
//! and updates, and starts the game. §6.3 rules out running `LaunchExecutable` directly for
//! exactly those reasons.

use std::path::{Path, PathBuf};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use serde::Deserialize;
use tracing::warn;

use super::util::{env_dir, has_extension, read_dir};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "epic";

/// Where the launcher keeps its per-title manifests, relative to `%ProgramData%`.
const MANIFESTS_TAIL: &str = r"Epic\EpicGamesLauncher\Data\Manifests";

/// The category Epic tags playable titles with. Its absence means an engine, a plugin, or an
/// asset pack — things that are installed but are not launched from a palette.
const GAME_CATEGORY: &str = "games";

/// The fields this build reads from a `.item` manifest.
///
/// Deserializing a subset on purpose: Epic adds fields regularly, and a strict shape would turn
/// every launcher update into a broken provider (spec §6.2).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    display_name: Option<String>,
    /// Epic's identifier for the installed artifact. Stable across updates and reinstalls.
    app_name: Option<String>,
    catalog_namespace: Option<String>,
    catalog_item_id: Option<String>,
    install_location: Option<String>,
    /// Set on downloadable content, naming the base game. DLC is not separately launchable.
    #[serde(default)]
    main_game_app_name: Option<String>,
    #[serde(default)]
    app_categories: Vec<String>,
    #[serde(default, rename = "bIsIncompleteInstall")]
    is_incomplete_install: bool,
}

#[derive(Debug, Default)]
pub struct EpicProvider {
    /// Overridden by tests so the parser runs against a fixture.
    manifests_dir: Option<PathBuf>,
}

impl EpicProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn rooted_at(manifests_dir: PathBuf) -> Self {
        Self {
            manifests_dir: Some(manifests_dir),
        }
    }

    fn manifests_dir(&self) -> Option<PathBuf> {
        self.manifests_dir
            .clone()
            .or_else(|| env_dir("ProgramData").map(|dir| dir.join(MANIFESTS_TAIL)))
            .filter(|dir| dir.is_dir())
    }
}

impl Provider for EpicProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Epic Games"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let manifests_dir = self.manifests_dir().ok_or_else(|| {
            DiscoveryError::Unavailable("the Epic Games launcher is not installed".to_owned())
        })?;

        let mut items = Vec::new();

        for entry in read_dir(&manifests_dir)? {
            let path = entry.path();
            if !has_extension(&path, "item") {
                continue;
            }

            match read_manifest(&path) {
                Ok(Some(item)) => items.push(item),
                Ok(None) => {}
                // One manifest Epic wrote in a shape this build does not know must not hide
                // the rest of the library (spec §32).
                Err(error) => {
                    warn!(manifest = %path.display(), %error, "skipped an unreadable Epic manifest");
                }
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // The launcher writes and deletes one manifest per title here.
        self.manifests_dir()
            .into_iter()
            .map(Target::directory)
            .collect()
    }
}

fn read_manifest(path: &Path) -> Result<Option<LibraryItem>, DiscoveryError> {
    let text = std::fs::read_to_string(path).map_err(|error| DiscoveryError::io(path, error))?;
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|error| DiscoveryError::malformed(path, error.to_string()))?;

    if manifest.is_incomplete_install {
        return Ok(None);
    }

    // Epic installs its own engine, plugins, and asset packs through the same mechanism.
    if !manifest
        .app_categories
        .iter()
        .any(|category| category.eq_ignore_ascii_case(GAME_CATEGORY))
    {
        return Ok(None);
    }

    let (Some(app_name), Some(namespace), Some(catalog_item_id)) = (
        manifest.app_name.as_deref(),
        manifest.catalog_namespace.as_deref(),
        manifest.catalog_item_id.as_deref(),
    ) else {
        return Err(DiscoveryError::malformed(
            path,
            "no launch identity (AppName, CatalogNamespace, CatalogItemId)",
        ));
    };

    // DLC carries the base game's name here. It installs like a title but is not one.
    if manifest
        .main_game_app_name
        .as_deref()
        .is_some_and(|base| !base.is_empty() && base != app_name)
    {
        return Ok(None);
    }

    let Some(display_name) = manifest
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return Err(DiscoveryError::malformed(path, "no DisplayName"));
    };

    let mut item = LibraryItem::new(
        format!("{SOURCE}:{app_name}"),
        SOURCE,
        ItemKind::Game,
        display_name,
        LaunchTarget::Url {
            url: launch_url(namespace, catalog_item_id, app_name),
        },
    )
    .with_metadata("app_name", app_name);

    if let Some(install_location) = manifest.install_location {
        item.metadata
            .insert("install_location".to_owned(), install_location);
    }

    Ok(Some(item))
}

/// The URL Epic's own desktop shortcuts use.
///
/// The colons separating the triple are percent-encoded because the launcher parses the path
/// segment, and an unencoded colon there is read as part of the scheme by some shell handlers.
/// `silent=true` suppresses the launcher window Epic would otherwise raise over the game.
fn launch_url(namespace: &str, catalog_item_id: &str, app_name: &str) -> String {
    format!(
        "com.epicgames.launcher://apps/{namespace}%3A{catalog_item_id}%3A{app_name}?action=launch&silent=true"
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("flint-epic-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture should be creatable");
            Self { root }
        }

        fn manifest(&self, name: &str, contents: &str) -> &Self {
            std::fs::write(self.root.join(format!("{name}.item")), contents)
                .expect("manifest should be writable");
            self
        }

        fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
            EpicProvider::rooted_at(self.root.clone()).discover()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Shaped after a real manifest, including the fields this build ignores.
    const GTA_V: &str = r#"{
        "FormatVersion": 0,
        "bIsIncompleteInstall": false,
        "DisplayName": "Grand Theft Auto V",
        "InstallLocation": "D:\\Epic\\GTAV",
        "LaunchExecutable": "PlayGTAV.exe",
        "AppName": "9d2d0eb64d5c44529cece33fe2a46482",
        "CatalogNamespace": "0584d2013f0149a791e7b9bad0eec102",
        "CatalogItemId": "6e563a2c0f5f46e3b4e88b5f4ed50cca",
        "MainGameAppName": "",
        "AppCategories": ["public", "games", "applications"]
    }"#;

    #[test]
    fn a_title_launches_through_the_epic_launcher() {
        let fixture = Fixture::new("basic");
        fixture.manifest("gtav", GTA_V);

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "epic:9d2d0eb64d5c44529cece33fe2a46482");
        assert_eq!(items[0].display_name, "Grand Theft Auto V");
        assert_eq!(items[0].kind, ItemKind::Game);
        assert_eq!(
            items[0].launch,
            LaunchTarget::Url {
                url: "com.epicgames.launcher://apps/0584d2013f0149a791e7b9bad0eec102%3A6e563a2c0f5f46e3b4e88b5f4ed50cca%3A9d2d0eb64d5c44529cece33fe2a46482?action=launch&silent=true".to_owned()
            },
            "§6.3: the launcher owns entitlement and updates, so it must do the launching"
        );
        assert_eq!(
            items[0]
                .metadata
                .get("install_location")
                .map(String::as_str),
            Some(r"D:\Epic\GTAV")
        );
    }

    #[test]
    fn an_unfinished_install_is_not_offered() {
        let fixture = Fixture::new("incomplete");
        fixture.manifest(
            "partial",
            &GTA_V.replace(
                r#""bIsIncompleteInstall": false"#,
                r#""bIsIncompleteInstall": true"#,
            ),
        );

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    #[test]
    fn the_engine_and_asset_packs_are_not_games() {
        let fixture = Fixture::new("engine");
        fixture.manifest(
            "ue",
            r#"{
                "DisplayName": "Unreal Engine",
                "AppName": "UE_5.4",
                "CatalogNamespace": "ue",
                "CatalogItemId": "abc",
                "AppCategories": ["engines", "public"]
            }"#,
        );

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    #[test]
    fn downloadable_content_is_not_a_separate_item() {
        let fixture = Fixture::new("dlc");
        fixture.manifest(
            "dlc",
            r#"{
                "DisplayName": "Some Expansion",
                "AppName": "expansion-app",
                "MainGameAppName": "base-game-app",
                "CatalogNamespace": "ns",
                "CatalogItemId": "cid",
                "AppCategories": ["games"]
            }"#,
        );

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    /// §6.2: Epic adds fields to these manifests regularly; unknown ones must be ignored.
    #[test]
    fn unknown_fields_do_not_break_a_manifest() {
        let fixture = Fixture::new("forward-compat");
        fixture.manifest(
            "future",
            r#"{
                "DisplayName": "Future Game",
                "AppName": "future",
                "CatalogNamespace": "ns",
                "CatalogItemId": "cid",
                "AppCategories": ["games"],
                "SomethingEpicAddedLater": { "nested": [1, 2, 3] }
            }"#,
        );

        let items = fixture.discover().expect("should succeed");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn one_corrupt_manifest_does_not_hide_the_others() {
        let fixture = Fixture::new("corrupt");
        fixture
            .manifest("gtav", GTA_V)
            .manifest("broken", "{ not json");

        let items = fixture.discover().expect("discovery should still succeed");

        assert_eq!(items.len(), 1);
    }

    #[test]
    fn a_machine_without_epic_reports_itself_unavailable() {
        let missing = std::env::temp_dir().join("flint-epic-absent");
        let _ = std::fs::remove_dir_all(&missing);

        let error = EpicProvider::rooted_at(missing)
            .discover()
            .expect_err("should be unavailable");

        assert!(error.is_unavailable());
    }
}
