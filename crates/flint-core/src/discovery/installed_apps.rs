//! Registered installed applications (spec §6.1).
//!
//! The Windows uninstall registry is an inventory, not a launcher: it records what is installed
//! and how to remove it, and says nothing reliable about how to *start* anything. So this
//! provider only emits an item when a real entry point can be established — `DisplayIcon`
//! pointing at an executable, or an unambiguous executable inside `InstallLocation`.
//!
//! Skipping the rest is the point. Surfacing "Microsoft Visual C++ 2015 Redistributable" or an
//! entry whose only known command is its uninstaller would be worse than not surfacing it: a
//! search result that does nothing useful, or does something destructive, costs more trust than
//! a missing one. The Start menu already covers most of what this would otherwise add.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use winreg::HKEY;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::util::{
    dword_value, find_primary_executable, is_plausible_entry_point, string_value, subkey_names,
};
use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "installed_app";

const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

/// Publishers whose entries are runtimes and drivers rather than applications a person starts.
const NOISE_IN_NAME: &[&str] = &[
    "redistributable",
    "runtime",
    "driver",
    "sdk",
    "hotfix",
    "update for",
    "security update",
    "language pack",
    "windows software development kit",
];

#[derive(Debug, Default)]
pub struct InstalledAppsProvider;

impl InstalledAppsProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// One place in the registry where installers register themselves.
///
/// Both registry views of `HKLM` are read: 32-bit installers land under the redirected view,
/// and asking for the view explicitly is more robust than hard-coding `WOW6432Node`.
struct Hive {
    tag: &'static str,
    root: HKEY,
    flags: u32,
}

const HIVES: &[Hive] = &[
    Hive {
        tag: "hklm64",
        root: HKEY_LOCAL_MACHINE,
        flags: KEY_READ,
    },
    Hive {
        tag: "hklm32",
        root: HKEY_LOCAL_MACHINE,
        flags: KEY_READ | KEY_WOW64_32KEY,
    },
    Hive {
        tag: "hkcu",
        root: HKEY_CURRENT_USER,
        flags: KEY_READ,
    },
];

impl Provider for InstalledAppsProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Installed applications"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        let mut items = Vec::new();
        // The same product often registers in more than one view. One executable is one item.
        let mut seen_targets = HashSet::new();
        let mut readable_hives = 0;

        for hive in HIVES {
            let Ok(uninstall) =
                RegKey::predef(hive.root).open_subkey_with_flags(UNINSTALL_KEY, hive.flags)
            else {
                continue;
            };
            readable_hives += 1;

            for name in subkey_names(&uninstall) {
                let Ok(key) = uninstall.open_subkey_with_flags(&name, hive.flags) else {
                    continue;
                };

                if let Some(item) = entry_item(hive.tag, &name, &key)
                    && seen_targets.insert(item.launch.target().to_ascii_lowercase())
                {
                    items.push(item);
                }
            }
        }

        if readable_hives == 0 {
            return Err(DiscoveryError::Platform {
                operation: "opening the uninstall registry".to_owned(),
                detail: "no registry view could be read".to_owned(),
            });
        }

        Ok(items)
    }

    fn watch_targets(&self) -> Vec<Target> {
        // The same three views this provider reads. Nearly every Windows installer writes here,
        // so this one set covers installs and uninstalls for most of the machine — including
        // several launchers, whose own keys appear only once they are installed.
        vec![
            Target::machine_key(UNINSTALL_KEY),
            Target::machine_key_wow32(UNINSTALL_KEY),
            Target::user_key(UNINSTALL_KEY),
        ]
    }
}

fn entry_item(hive_tag: &str, key_name: &str, key: &RegKey) -> Option<LibraryItem> {
    let display_name = string_value(key, "DisplayName")?;

    if is_noise(key, &display_name) {
        return None;
    }

    let executable = entry_point(key, &display_name)?;
    let path = executable.to_str()?.to_owned();
    let working_dir = executable
        .parent()
        .and_then(Path::to_str)
        .map(str::to_owned);

    let mut item = LibraryItem::new(
        format!("{SOURCE}:{hive_tag}\\{}", key_name.to_ascii_lowercase()),
        SOURCE,
        ItemKind::Application,
        display_name,
        LaunchTarget::Executable {
            path,
            args: None,
            working_dir,
        },
    );

    for (name, key_in_metadata) in [
        ("Publisher", "publisher"),
        ("DisplayVersion", "version"),
        ("InstallLocation", "install_location"),
    ] {
        if let Some(value) = string_value(key, name) {
            item.metadata.insert(key_in_metadata.to_owned(), value);
        }
    }

    Some(item)
}

/// Entries that exist for Windows' benefit rather than the user's, or that belong to a launcher.
fn is_noise(key: &RegKey, display_name: &str) -> bool {
    // Components the installer itself marked as not belonging in Add/Remove Programs.
    if dword_value(key, "SystemComponent") == Some(1) {
        return true;
    }

    if managed_by_a_launcher(key) {
        return true;
    }

    // Patches and sub-entries of a suite; the suite itself is the interesting row.
    if string_value(key, "ParentKeyName").is_some()
        || string_value(key, "ParentDisplayName").is_some()
    {
        return true;
    }

    if let Some(release_type) = string_value(key, "ReleaseType")
        && !release_type.eq_ignore_ascii_case("Application")
    {
        return true;
    }

    let lowercased = display_name.to_ascii_lowercase();
    NOISE_IN_NAME.iter().any(|noise| lowercased.contains(noise))
}

/// Whether some launcher, rather than Windows, owns this product's lifecycle.
///
/// This matters more than deduplication. §6.3 is explicit that Flint must not bypass a launcher
/// in ways that break authentication, anti-cheat, updates, cloud saves, or DRM — and the entry
/// point this provider would derive for a launcher-managed game is exactly that bypass. Running
/// `VALORANT.exe` directly is not a duplicate of the Riot provider's item, it is a broken
/// version of it.
///
/// Two generic signals, neither of which names a launcher (§35.7):
///
/// - the uninstall command is a protocol URL — a Steam game registers `steam://uninstall/730`;
/// - the uninstaller lives outside the product's own install directory, which means another
///   installed program removes it — except when it lives in Windows' own installer machinery,
///   which owns nothing it uninstalls.
fn managed_by_a_launcher(key: &RegKey) -> bool {
    let Some(command) = string_value(key, "UninstallString") else {
        return false;
    };

    if command.contains("://") {
        return true;
    }

    let Some(install_location) = string_value(key, "InstallLocation") else {
        // Without an install directory there is nothing to compare against — and no entry point
        // will be derived from one either, so this entry is about to be dropped anyway.
        return false;
    };

    let Some(uninstaller) = uninstall_executable(&command) else {
        return false;
    };

    let uninstaller = normalize(uninstaller.to_string_lossy().as_ref());
    if is_installer_machinery(&uninstaller) {
        return false;
    }

    !uninstaller.starts_with(&normalize(trim_path(&install_location)))
}

/// Whether an uninstaller belongs to Windows' installer plumbing rather than to a product.
///
/// `msiexec` removes half the software on the machine. WiX bundles — Visual Studio, Python,
/// PowerToys — stage their uninstaller in the shared package cache. Both live outside the
/// install directory for reasons that have nothing to do with a launcher owning the product.
fn is_installer_machinery(uninstaller_path: &str) -> bool {
    uninstaller_path.ends_with("/msiexec.exe")
        || uninstaller_path == "msiexec.exe"
        || uninstaller_path.contains("/package cache/")
}

/// The executable an `UninstallString` invokes, ignoring its arguments.
fn uninstall_executable(command: &str) -> Option<PathBuf> {
    let command = command.trim();

    if let Some(rest) = command.strip_prefix('"') {
        let (quoted, _) = rest.split_once('"')?;
        return Some(PathBuf::from(quoted));
    }

    // Unquoted: the path runs to the end of the first `.exe`. Splitting on whitespace would
    // break every install directory with a space in it, which is most of them.
    let lowercased = command.to_ascii_lowercase();
    let end = lowercased.find(".exe")? + ".exe".len();
    Some(PathBuf::from(&command[..end]))
}

/// Lowercased with forward slashes, so paths from different installers compare.
///
/// Registry values mix separators freely — Riot writes `D:/riot/…` in one value and `D:\riot\…`
/// in the next, in the same key.
fn normalize(path: &str) -> String {
    path.replace('\\', "/").to_ascii_lowercase()
}

/// Strips the quoting and trailing separators installers wrap paths in.
///
/// `InstallLocation` is quoted often enough to matter — Modrinth writes
/// `"C:\Users\…\Modrinth App"`, quotes included — and a leading quote makes the value fail
/// every path comparison and directory check that follows.
fn trim_path(value: &str) -> &str {
    value.trim().trim_matches('"').trim_end_matches(['\\', '/'])
}

/// Establishes how the application actually starts, or gives up.
///
/// `DisplayIcon` is checked first because it is, in practice, the main executable far more
/// often than not — Windows draws the Add/Remove Programs icon from it, and that icon comes
/// from the program.
fn entry_point(key: &RegKey, display_name: &str) -> Option<PathBuf> {
    if let Some(icon) = string_value(key, "DisplayIcon") {
        let path = PathBuf::from(strip_icon_index(&icon));
        // Plenty of installers point `DisplayIcon` at their own uninstaller or setup stub —
        // Steam, Docker Desktop, and the AMD chipset package all do. Falling through to
        // `InstallLocation` finds the real program instead of offering to remove it.
        if is_plausible_entry_point(&path) && path.is_file() {
            return Some(path);
        }
    }

    let install_location = string_value(key, "InstallLocation")?;
    let dir = PathBuf::from(trim_path(&install_location));
    if !dir.is_dir() {
        return None;
    }

    find_primary_executable(&dir, display_name)
}

/// `DisplayIcon` is a shell icon reference: a path, optionally followed by `,<index>`.
///
/// Quotes are stripped too, because plenty of installers write `"C:\…\app.exe",0`.
fn strip_icon_index(value: &str) -> &str {
    let unquoted = value.trim().trim_matches('"');

    match unquoted.rfind(',') {
        // Only a trailing `,<digits>` is an index. A comma inside a directory name is not.
        Some(comma) if unquoted[comma + 1..].trim().parse::<i32>().is_ok() => {
            unquoted[..comma].trim().trim_matches('"')
        }
        _ => unquoted,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn an_icon_index_is_stripped_but_a_comma_in_a_path_is_not() {
        assert_eq!(strip_icon_index(r"C:\App\app.exe,0"), r"C:\App\app.exe");
        assert_eq!(strip_icon_index(r#""C:\App\app.exe",0"#), r"C:\App\app.exe");
        assert_eq!(strip_icon_index(r"C:\App\app.exe"), r"C:\App\app.exe");
        assert_eq!(
            strip_icon_index(r"C:\Vendor, Inc\app.exe"),
            r"C:\Vendor, Inc\app.exe"
        );
    }

    #[test]
    fn an_uninstall_command_yields_its_executable_without_arguments() {
        assert_eq!(
            uninstall_executable(r#""C:\Program Files\App\uninstall.exe" --silent"#),
            Some(PathBuf::from(r"C:\Program Files\App\uninstall.exe"))
        );
        // Unquoted, with a space in the directory — splitting on whitespace would get this wrong.
        assert_eq!(
            uninstall_executable(r"C:\Program Files\App\unins000.exe /S"),
            Some(PathBuf::from(r"C:\Program Files\App\unins000.exe"))
        );
        assert_eq!(
            uninstall_executable("MsiExec.exe /X{GUID}"),
            Some(PathBuf::from("MsiExec.exe"))
        );
    }

    #[test]
    fn quoted_and_trailing_separator_paths_normalize_to_the_same_thing() {
        assert_eq!(trim_path(r#""C:\Users\Me\App""#), r"C:\Users\Me\App");
        assert_eq!(trim_path(r"C:\Users\Me\App\"), r"C:\Users\Me\App");
        assert_eq!(trim_path("C:/Users/Me/App/"), "C:/Users/Me/App");
    }

    #[test]
    fn windows_installer_machinery_is_not_mistaken_for_a_launcher() {
        assert!(is_installer_machinery("c:/windows/system32/msiexec.exe"));
        assert!(is_installer_machinery("msiexec.exe"));
        assert!(is_installer_machinery(
            "c:/programdata/package cache/{guid}/vs_setup.exe"
        ));
        assert!(!is_installer_machinery(
            "d:/riot/riot games/riot client/riotclientservices.exe"
        ));
    }

    #[test]
    fn runtimes_and_updates_are_recognized_as_noise_by_name() {
        for name in [
            "Microsoft Visual C++ 2015 Redistributable (x64)",
            "Security Update for Windows",
            "Windows Software Development Kit",
        ] {
            let lowercased = name.to_ascii_lowercase();
            assert!(
                NOISE_IN_NAME.iter().any(|noise| lowercased.contains(noise)),
                "{name} should have been filtered"
            );
        }

        for name in ["Discord", "Visual Studio Code", "OBS Studio"] {
            let lowercased = name.to_ascii_lowercase();
            assert!(
                !NOISE_IN_NAME.iter().any(|noise| lowercased.contains(noise)),
                "{name} should not have been filtered"
            );
        }
    }

    /// Reads the real machine. Asserts on invariants rather than on contents, because what is
    /// installed differs per developer and per CI runner.
    #[test]
    fn discovery_on_this_machine_produces_only_launchable_items() {
        let items = InstalledAppsProvider::new()
            .discover()
            .expect("the uninstall registry should be readable");

        for item in &items {
            assert_eq!(item.source, SOURCE);
            assert!(item.stable_id.starts_with("installed_app:"));
            assert!(!item.display_name.is_empty());

            match &item.launch {
                LaunchTarget::Executable { path, .. } => {
                    assert!(
                        Path::new(path).is_file(),
                        "{} points at a missing executable: {path}",
                        item.display_name
                    );
                }
                other => panic!("this provider should only produce executables, got {other:?}"),
            }
        }
    }

    #[test]
    fn nothing_is_reported_twice() {
        let items = InstalledAppsProvider::new()
            .discover()
            .expect("should discover");

        let mut ids = HashSet::new();
        for item in &items {
            assert!(ids.insert(item.stable_id.clone()), "duplicate stable id");
        }
    }
}
