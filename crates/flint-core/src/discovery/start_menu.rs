//! Start menu shortcuts (spec §6.1).
//!
//! The Start menu is the closest thing Windows has to a curated list of "things the user
//! installed and might want to run", which makes it the broadest single source in the product.
//!
//! Shortcuts are surfaced as `.lnk` invocations rather than resolved to their targets. That
//! keeps the arguments, working directory, icon, and elevation flag the installer chose, and it
//! avoids needing COM to read a shortcut at discovery time — a resolved path that drifts from
//! the shortcut is a bug this simply cannot have.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use tracing::warn;

use super::util::{env_dir, has_extension, read_dir};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "start_menu";

/// How deep to walk. Real Start menus are two or three levels; the bound exists so a directory
/// junction loop cannot turn a background scan into an infinite one.
const MAX_DEPTH: usize = 8;

/// Shortcut names that are never what someone means to launch.
///
/// Matched as substrings against the lowercased name. Deliberately short: the Start menu is
/// noisy, but a filter that guesses wrong hides an application the user does want, and §6.4
/// already lets them hide things themselves.
const NOISE: &[&str] = &[
    "uninstall",
    "uninstaller",
    "unins000",
    "modify or repair",
    "repair ",
];

#[derive(Debug, Default)]
pub struct StartMenuProvider {
    /// Overridden by tests so the walk runs against a fixture instead of the real machine.
    roots: Option<Vec<PathBuf>>,
}

impl StartMenuProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn rooted_at(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }

    fn roots(&self) -> Vec<PathBuf> {
        if let Some(roots) = &self.roots {
            return roots.clone();
        }

        // All users first, then the current user. Order decides which of two identical relative
        // paths wins the deduplication below; the machine-wide copy is the more canonical one.
        [
            env_dir("ProgramData").map(|dir| dir.join(START_MENU_TAIL)),
            env_dir("APPDATA").map(|dir| dir.join(START_MENU_TAIL)),
        ]
        .into_iter()
        .flatten()
        .filter(|root| root.is_dir())
        .collect()
    }
}

const START_MENU_TAIL: &str = r"Microsoft\Windows\Start Menu\Programs";

impl Provider for StartMenuProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Start menu"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let roots = self.roots();
        if roots.is_empty() {
            return Err(DiscoveryError::Unavailable(
                "no Start menu directory exists on this machine".to_owned(),
            ));
        }

        // Keyed by the path relative to its root, lowercased. The all-users and per-user menus
        // routinely hold the same `Vendor\App.lnk`, and that is one application, not two.
        let mut found: BTreeMap<String, LibraryItem> = BTreeMap::new();

        for root in &roots {
            walk(root, root, 0, &mut found)?;
        }

        Ok(found.into_values().collect())
    }

    fn watch_targets(&self) -> Vec<Target> {
        // Installers write here as the last step, which makes this the earliest reliable signal
        // that something new is available.
        self.roots().into_iter().map(Target::directory).collect()
    }
}

fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    found: &mut BTreeMap<String, LibraryItem>,
) -> Result<(), DiscoveryError> {
    if depth > MAX_DEPTH {
        warn!(dir = %dir.display(), "stopped walking the Start menu at the depth limit");
        return Ok(());
    }

    for entry in read_dir(dir)? {
        let path = entry.path();

        // A directory that vanished between listing and reading is not a reason to fail the
        // whole provider — installers rewrite these folders while we walk them.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if file_type.is_dir() {
            if let Err(error) = walk(root, &path, depth + 1, found) {
                warn!(dir = %path.display(), %error, "skipped an unreadable Start menu folder");
            }
            continue;
        }

        let Some(item) = shortcut_item(root, &path) else {
            continue;
        };

        found.entry(relative_key(root, &path)).or_insert(item);
    }

    Ok(())
}

fn shortcut_item(root: &Path, path: &Path) -> Option<LibraryItem> {
    let name = path.file_stem()?.to_str()?;
    let lowercased = name.to_ascii_lowercase();

    if NOISE.iter().any(|noise| lowercased.contains(noise)) {
        return None;
    }

    let stable_id = format!("{SOURCE}:{}", relative_key(root, path));
    let target = path.to_str()?.to_owned();

    if has_extension(path, "lnk") {
        return Some(LibraryItem::new(
            stable_id,
            SOURCE,
            ItemKind::Application,
            name,
            LaunchTarget::Shortcut { path: target },
        ));
    }

    if has_extension(path, "url") {
        // Internet shortcuts are an INI-shaped file; the only field that matters is the URL.
        let url = read_internet_shortcut(path)?;
        return Some(LibraryItem::new(
            stable_id,
            SOURCE,
            ItemKind::Website,
            name,
            LaunchTarget::Url { url },
        ));
    }

    None
}

fn read_internet_shortcut(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;

    text.lines()
        .find_map(|line| line.strip_prefix("URL="))
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

/// Path relative to its Start menu root, normalized for comparison across roots.
fn relative_key(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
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
                std::env::temp_dir().join(format!("flint-startmenu-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture root should be creatable");
            Self { root }
        }

        fn file(&self, relative: &str, contents: &str) -> &Self {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent should be creatable");
            }
            std::fs::write(path, contents).expect("file should be writable");
            self
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn discover(roots: Vec<PathBuf>) -> Vec<LibraryItem> {
        StartMenuProvider::rooted_at(roots)
            .discover()
            .expect("discovery should succeed")
    }

    #[test]
    fn shortcuts_become_items_that_launch_the_lnk_itself() {
        let fixture = Fixture::new("basic");
        fixture.file(r"Discord Inc\Discord.lnk", "");

        let items = discover(vec![fixture.root.clone()]);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].display_name, "Discord");
        assert_eq!(items[0].source, SOURCE);
        assert_eq!(items[0].kind, ItemKind::Application);
        assert!(
            matches!(&items[0].launch, LaunchTarget::Shortcut { path } if path.ends_with("Discord.lnk"))
        );
    }

    #[test]
    fn internet_shortcuts_become_websites() {
        let fixture = Fixture::new("url");
        fixture.file(
            "Docs.url",
            "[InternetShortcut]\r\nURL=https://example.com/docs\r\n",
        );

        let items = discover(vec![fixture.root.clone()]);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, ItemKind::Website);
        assert_eq!(
            items[0].launch,
            LaunchTarget::Url {
                url: "https://example.com/docs".to_owned()
            }
        );
    }

    #[test]
    fn uninstallers_are_left_out() {
        let fixture = Fixture::new("noise");
        fixture
            .file(r"Vendor\Cool App.lnk", "")
            .file(r"Vendor\Uninstall Cool App.lnk", "")
            .file(
                r"Vendor\Cool App Website.url",
                "[InternetShortcut]\r\nURL=https://x\r\n",
            );

        let items = discover(vec![fixture.root.clone()]);
        let names: Vec<_> = items.iter().map(|i| i.display_name.as_str()).collect();

        assert!(names.contains(&"Cool App"));
        assert!(!names.iter().any(|name| name.contains("Uninstall")));
    }

    /// The all-users and per-user menus carry the same shortcut constantly.
    #[test]
    fn the_same_shortcut_in_two_roots_is_one_item() {
        let common = Fixture::new("common");
        let user = Fixture::new("user");
        common.file(r"Vendor\App.lnk", "");
        user.file(r"Vendor\App.lnk", "");

        let items = discover(vec![common.root.clone(), user.root.clone()]);

        assert_eq!(items.len(), 1);
        // The machine-wide copy wins, because it was offered first.
        assert!(
            items[0]
                .launch
                .target()
                .starts_with(common.root.to_str().expect("fixture path is valid utf-8"))
        );
    }

    #[test]
    fn different_folders_with_the_same_name_stay_distinct() {
        let fixture = Fixture::new("collision");
        fixture
            .file(r"Vendor A\Settings.lnk", "")
            .file(r"Vendor B\Settings.lnk", "");

        let items = discover(vec![fixture.root.clone()]);

        assert_eq!(items.len(), 2, "these are two different applications");
    }

    #[test]
    fn nesting_is_walked_and_other_files_are_ignored() {
        let fixture = Fixture::new("nested");
        fixture
            .file(r"A\B\C\Deep.lnk", "")
            .file(r"A\readme.txt", "not a shortcut")
            .file(r"A\thing.dll", "");

        let items = discover(vec![fixture.root.clone()]);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].display_name, "Deep");
    }

    #[test]
    fn stable_ids_survive_a_rescan_and_stay_namespaced() {
        let fixture = Fixture::new("stable");
        fixture.file(r"Vendor\App.lnk", "");

        let first = discover(vec![fixture.root.clone()]);
        let second = discover(vec![fixture.root.clone()]);

        assert_eq!(first[0].stable_id, second[0].stable_id);
        assert_eq!(first[0].stable_id, "start_menu:vendor/app.lnk");
    }

    #[test]
    fn a_machine_with_no_start_menu_reports_itself_unavailable() {
        let missing = std::env::temp_dir().join("flint-start-menu-does-not-exist");
        let provider = StartMenuProvider::rooted_at(vec![]);

        let error = provider.discover().expect_err("should be unavailable");
        assert!(error.is_unavailable());
        assert!(!missing.exists());
    }
}
