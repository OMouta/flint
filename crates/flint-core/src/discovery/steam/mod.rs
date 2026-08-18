//! Steam (spec §6.2).
//!
//! Steam's local state is authoritative and works offline, which is what §35.5 needs: the
//! library index lists every configured library folder, and each folder holds one `.acf`
//! manifest per installed app.
//!
//! Games launch through `steam://rungameid/<app id>`. §6.3 is explicit about preferring the
//! officially supported mechanism, and running the game binary directly skips Steam's overlay,
//! cloud saves, DRM, and — for anything with anti-cheat — the thing that makes it work at all.
//!
//! A configured library folder that cannot be read fails the whole provider rather than being
//! skipped. That is deliberate: [`super::store`] treats a successful scan as the complete truth
//! for its source, so reporting a partial list would uninstall half the user's library from
//! search the moment an external drive is unplugged.

mod vdf;

use std::path::{Path, PathBuf};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use tracing::{debug, warn};

use super::util::{has_extension, hkcu, hklm_wow32, read_dir, string_value};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "steam";

/// `StateFlags` bit meaning "fully installed".
///
/// A manifest exists from the moment a download is queued, so without this a library would fill
/// with games that cannot be played yet.
const STATE_FULLY_INSTALLED: u32 = 4;

/// Apps that exist to support other apps and are never launched directly.
///
/// Kept as app ids rather than name matching: Valve ships these under stable ids, and matching
/// on "Redistributable" in a name would eventually hide a real game.
const NOT_A_GAME: &[&str] = &[
    "228980",  // Steamworks Common Redistributables
    "1070560", // Steam Linux Runtime
    "1391110", // Steam Linux Runtime - Soldier
    "1628350", // Steam Linux Runtime - Sniper
    "1493710", // Proton Experimental
];

#[derive(Debug, Default)]
pub struct SteamProvider {
    /// Overridden by tests so the parser runs against a fixture rather than the real install.
    install_dir: Option<PathBuf>,
}

impl SteamProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn installed_at(install_dir: PathBuf) -> Self {
        Self {
            install_dir: Some(install_dir),
        }
    }

    fn install_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.install_dir {
            return Some(dir.clone()).filter(|dir| dir.is_dir());
        }

        steam_install_dir()
    }
}

/// Where Steam is installed, from the registry.
///
/// `HKCU` first: it records the install the current user actually runs, which is what matters on
/// a machine where more than one person has Steam.
fn steam_install_dir() -> Option<PathBuf> {
    let from_user = hkcu(r"Software\Valve\Steam")
        .as_ref()
        .and_then(|key| string_value(key, "SteamPath"));

    let from_machine = || {
        hklm_wow32(r"SOFTWARE\Valve\Steam")
            .as_ref()
            .and_then(|key| string_value(key, "InstallPath"))
    };

    from_user
        .or_else(from_machine)
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
}

impl Provider for SteamProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Steam"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let install_dir = self.install_dir().ok_or_else(|| {
            DiscoveryError::Unavailable("Steam is not installed on this machine".to_owned())
        })?;

        let mut items = Vec::new();

        for library in library_folders(&install_dir)? {
            let steamapps = library.join("steamapps");
            if !steamapps.is_dir() {
                // A configured library on a drive that is not mounted. Failing is the honest
                // answer: those games are not gone, they are unreachable, and pretending
                // otherwise would delete them from search.
                return Err(DiscoveryError::Unavailable(format!(
                    "the Steam library at {} is not currently reachable",
                    library.display()
                )));
            }

            for entry in read_dir(&steamapps)? {
                let path = entry.path();
                if !has_extension(&path, "acf") {
                    continue;
                }

                match read_manifest(&path, &install_dir) {
                    Ok(Some(item)) => items.push(item),
                    Ok(None) => {}
                    // One unreadable manifest must not hide the other forty games (spec §32).
                    Err(error) => {
                        warn!(manifest = %path.display(), %error, "skipped an unreadable Steam manifest");
                    }
                }
            }
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        let Some(install_dir) = self.install_dir() else {
            return Vec::new();
        };

        // Every library's `steamapps` directory: that is where the manifests are written on
        // install and removed on uninstall, and where `libraryfolders.vdf` itself lives, so a
        // newly added library folder is noticed too.
        library_folders(&install_dir)
            .unwrap_or_default()
            .into_iter()
            .map(|library| Target::directory(library.join("steamapps")))
            .collect()
    }
}

/// Every library folder Steam is configured to use, including its own.
fn library_folders(install_dir: &Path) -> Result<Vec<PathBuf>, DiscoveryError> {
    let index = install_dir.join("steamapps").join("libraryfolders.vdf");

    let text = match std::fs::read_to_string(&index) {
        Ok(text) => text,
        // A Steam install that has never run has no index yet. Its own directory is still a
        // library, so fall back to that rather than reporting a failure.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            debug!(index = %index.display(), "no Steam library index yet; using the install directory only");
            return Ok(vec![install_dir.to_path_buf()]);
        }
        Err(error) => return Err(DiscoveryError::io(&index, error)),
    };

    let document =
        vdf::parse(&text).map_err(|error| DiscoveryError::malformed(&index, error.to_string()))?;

    let folders = document
        .block("libraryfolders")
        .ok_or_else(|| DiscoveryError::malformed(&index, "no 'libraryfolders' block"))?;

    // The install directory goes first, because Steam has shipped versions whose index omitted
    // it. Deduplication is by a normalized key rather than by `PathBuf`: the registry records
    // `c:/program files (x86)/steam` while the index writes `C:\Program Files (x86)\Steam`, and
    // treating those as two libraries scans the same folder twice and reports every game in it
    // twice.
    let listed = folders.entries().filter_map(|(_, value)| match value {
        vdf::Value::Block(folder) => folder.string("path").map(PathBuf::from),
        vdf::Value::String(_) => None,
    });

    let mut seen = std::collections::HashSet::new();
    let paths = std::iter::once(install_dir.to_path_buf())
        .chain(listed)
        .filter(|path| seen.insert(normalize(path)))
        .collect();

    Ok(paths)
}

/// A path in a form two spellings of the same directory share.
fn normalize(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Artwork Steam has already downloaded for an app, if any (spec §15.5).
///
/// A `steam://` item has no local file to extract an icon from, so without this every Steam game
/// would be iconless. Steam's own client caches this artwork under `appcache/librarycache`, so
/// pointing at it costs nothing and gives the palette the image the user recognizes.
///
/// Preference order is most-to-least recognizable: the vertical capsule is what the Steam
/// library grid shows, the header is the horizontal banner, and the logo is a transparent
/// wordmark that only reads well over a background.
fn library_artwork(steam_dir: &Path, app_id: &str) -> Option<String> {
    let dir = steam_dir.join("appcache").join("librarycache").join(app_id);

    ["library_600x900.jpg", "header.jpg", "logo.png"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .and_then(|path| path.to_str().map(str::to_owned))
}

/// Reads one `appmanifest_*.acf`, or `None` if it is not something to surface.
fn read_manifest(path: &Path, steam_dir: &Path) -> Result<Option<LibraryItem>, DiscoveryError> {
    let text = std::fs::read_to_string(path).map_err(|error| DiscoveryError::io(path, error))?;
    let document =
        vdf::parse(&text).map_err(|error| DiscoveryError::malformed(path, error.to_string()))?;

    let state = document
        .block("AppState")
        .ok_or_else(|| DiscoveryError::malformed(path, "no 'AppState' block"))?;

    let Some(app_id) = state.string("appid") else {
        return Err(DiscoveryError::malformed(path, "no 'appid'"));
    };

    if NOT_A_GAME.contains(&app_id) {
        return Ok(None);
    }

    let installed = state
        .string("StateFlags")
        .and_then(|flags| flags.parse::<u32>().ok())
        .is_some_and(|flags| flags & STATE_FULLY_INSTALLED != 0);

    if !installed {
        return Ok(None);
    }

    let name = state.string("name").filter(|name| !name.is_empty());
    let Some(name) = name else {
        return Err(DiscoveryError::malformed(path, "no 'name'"));
    };

    let mut item = LibraryItem::new(
        format!("{SOURCE}:{app_id}"),
        SOURCE,
        ItemKind::Game,
        name,
        LaunchTarget::Url {
            url: format!("steam://rungameid/{app_id}"),
        },
    )
    .with_metadata("app_id", app_id);

    if let Some(artwork) = library_artwork(steam_dir, app_id) {
        item.icon_path = Some(artwork);
    }

    // The install directory is relative to the library's `common` folder. Recording the resolved
    // path gives "open installation folder" (T052) and artwork extraction somewhere to start.
    if let Some(install_dir) = state.string("installdir")
        && let Some(common) = path.parent().map(|steamapps| steamapps.join("common"))
    {
        let resolved = common.join(install_dir);
        if let Some(resolved) = resolved.to_str() {
            item.metadata
                .insert("install_location".to_owned(), resolved.to_owned());
        }
    }

    Ok(Some(item))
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
                std::env::temp_dir().join(format!("flint-steam-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("steamapps")).expect("fixture should be creatable");
            Self { root }
        }

        fn index(&self, contents: &str) -> &Self {
            self.write(
                self.root.join("steamapps").join("libraryfolders.vdf"),
                contents,
            )
        }

        fn manifest(&self, library: &Path, app_id: &str, contents: &str) -> &Self {
            let steamapps = library.join("steamapps");
            std::fs::create_dir_all(&steamapps).expect("library should be creatable");
            self.write(
                steamapps.join(format!("appmanifest_{app_id}.acf")),
                contents,
            )
        }

        fn write(&self, path: PathBuf, contents: &str) -> &Self {
            std::fs::write(path, contents).expect("file should be writable");
            self
        }

        fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
            SteamProvider::installed_at(self.root.clone()).discover()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn installed_manifest(app_id: &str, name: &str) -> String {
        format!(
            r#"
            "AppState"
            {{
                "appid"       "{app_id}"
                "name"        "{name}"
                "StateFlags"  "4"
                "installdir"  "{name}"
            }}
            "#
        )
    }

    #[test]
    fn installed_games_launch_through_the_steam_protocol() {
        let fixture = Fixture::new("basic");
        let root = fixture.root.clone();
        fixture.index(&format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.to_string_lossy().replace('\\', r"\\")
        ));
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "steam:730");
        assert_eq!(items[0].display_name, "Counter-Strike 2");
        assert_eq!(items[0].kind, ItemKind::Game);
        assert_eq!(
            items[0].launch,
            LaunchTarget::Url {
                url: "steam://rungameid/730".to_owned()
            },
            "§6.3: a Steam game must go through Steam, not straight to the binary"
        );
    }

    #[test]
    fn a_download_that_has_not_finished_is_not_offered() {
        let fixture = Fixture::new("downloading");
        let root = fixture.root.clone();
        fixture.manifest(
            &root,
            "570",
            r#""AppState" { "appid" "570" "name" "Dota 2" "StateFlags" "1026" }"#,
        );

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    #[test]
    fn redistributables_are_not_games() {
        let fixture = Fixture::new("redist");
        let root = fixture.root.clone();
        fixture.manifest(
            &root,
            "228980",
            &installed_manifest("228980", "Steamworks Common Redistributables"),
        );

        assert!(fixture.discover().expect("should succeed").is_empty());
    }

    #[test]
    fn games_in_a_second_library_folder_are_found() {
        let fixture = Fixture::new("multi");
        let second = fixture.root.join("second-library");
        std::fs::create_dir_all(&second).expect("second library should be creatable");

        fixture.index(&format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            second.to_string_lossy().replace('\\', r"\\")
        ));
        fixture.manifest(
            &second,
            "440",
            &installed_manifest("440", "Team Fortress 2"),
        );

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "steam:440");
    }

    /// §32 wants graceful degradation, but not at the cost of correctness: a library on an
    /// unplugged drive means the answer is unknown, and [`super::store`] would read an
    /// incomplete list as "these games were uninstalled".
    #[test]
    fn an_unreachable_library_fails_rather_than_reporting_a_partial_list() {
        let fixture = Fixture::new("unreachable");
        let missing = fixture.root.join("not-mounted");

        fixture.index(&format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            missing.to_string_lossy().replace('\\', r"\\")
        ));
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let error = fixture
            .discover()
            .expect_err("should refuse a partial answer");
        assert!(error.is_unavailable());
    }

    /// §6.2 warns that launchers change formats. When one manifest does, the rest must survive.
    #[test]
    fn one_corrupt_manifest_does_not_hide_the_others() {
        let fixture = Fixture::new("corrupt");
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));
        fixture.manifest(&root, "999", r#""AppState" { "appid" "999""#);

        let items = fixture.discover().expect("discovery should still succeed");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "steam:730");
    }

    #[test]
    fn an_install_that_has_never_run_still_reports_its_own_library() {
        let fixture = Fixture::new("no-index");
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1);
    }

    #[test]
    fn the_install_location_is_resolved_for_later_use() {
        let fixture = Fixture::new("installdir");
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let items = fixture.discover().expect("should succeed");
        let location = items[0]
            .metadata
            .get("install_location")
            .expect("install location should be recorded");

        assert!(location.ends_with(r"steamapps\common\Counter-Strike 2"));
    }

    /// Steam's registry key spells its own path `c:/program files (x86)/steam` while the index
    /// writes `C:\Program Files (x86)\Steam`. Reading those as two libraries reports every game
    /// in the main library twice.
    #[test]
    fn the_install_directory_spelled_two_ways_is_one_library() {
        let fixture = Fixture::new("respelled");
        let root = fixture.root.clone();
        fixture.index(&format!(
            r#""libraryfolders" {{ "0" {{ "path" "{}" }} }}"#,
            root.to_string_lossy()
                .to_ascii_uppercase()
                .replace('\\', "/")
        ));
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let items = fixture.discover().expect("discovery should succeed");

        assert_eq!(items.len(), 1, "the same library was scanned twice");
    }

    /// A `steam://` item has no file to extract an icon from, so Steam's own cached artwork is
    /// the only thing standing between the library and a wall of blank rows (spec §15.5).
    #[test]
    fn steams_own_cached_artwork_is_used_when_it_is_there() {
        let fixture = Fixture::new("artwork");
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let cache = root.join("appcache").join("librarycache").join("730");
        std::fs::create_dir_all(&cache).expect("cache should be creatable");
        std::fs::write(cache.join("library_600x900.jpg"), b"").expect("artwork should be writable");

        let items = fixture.discover().expect("should succeed");

        assert!(
            items[0]
                .icon_path
                .as_deref()
                .is_some_and(|path| path.ends_with("library_600x900.jpg"))
        );
    }

    #[test]
    fn a_game_with_no_cached_artwork_is_still_reported() {
        let fixture = Fixture::new("no-artwork");
        let root = fixture.root.clone();
        fixture.manifest(&root, "730", &installed_manifest("730", "Counter-Strike 2"));

        let items = fixture.discover().expect("should succeed");

        assert_eq!(
            items.len(),
            1,
            "§32: missing artwork must not hide the game"
        );
        assert_eq!(items[0].icon_path, None);
    }

    #[test]
    fn a_machine_without_steam_reports_itself_unavailable() {
        let missing = std::env::temp_dir().join("flint-steam-absent");
        let _ = std::fs::remove_dir_all(&missing);

        let error = SteamProvider::installed_at(missing)
            .discover()
            .expect_err("should be unavailable");

        assert!(error.is_unavailable());
    }
}
