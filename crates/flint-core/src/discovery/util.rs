//! Small helpers shared by providers.
//!
//! Everything here is the kind of thing several launchers need in the same way: reading a
//! registry string, deriving a readable name from a folder, guessing which executable in an
//! install directory is the game. Launcher-specific knowledge stays in the provider.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY};

use super::DiscoveryError;

/// Opens a 64-bit-view key under `HKLM`, or `None` if it does not exist.
pub fn hklm(subkey: &str) -> Option<RegKey> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(subkey, KEY_READ)
        .ok()
}

/// Opens a key under `HKLM` through the 32-bit registry view.
///
/// Most launchers are 32-bit installers, so their keys land under `WOW6432Node`. Asking for the
/// 32-bit view is more robust than hard-coding that path, which is not guaranteed to be where
/// the redirection lands.
pub fn hklm_wow32(subkey: &str) -> Option<RegKey> {
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(subkey, KEY_READ | KEY_WOW64_32KEY)
        .ok()
}

/// Opens a key under `HKCU`, or `None` if it does not exist.
pub fn hkcu(subkey: &str) -> Option<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(subkey, KEY_READ)
        .ok()
}

/// Reads a string value, treating an empty string as absent.
///
/// Launchers write empty values fairly often; a caller that has to check for both `None` and
/// `Some("")` every time will eventually forget one.
pub fn string_value(key: &RegKey, name: &str) -> Option<String> {
    let value: String = key.get_value(name).ok()?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Reads a `REG_DWORD`.
pub fn dword_value(key: &RegKey, name: &str) -> Option<u32> {
    key.get_value(name).ok()
}

/// Names of the direct subkeys, skipping any that cannot be read.
pub fn subkey_names(key: &RegKey) -> Vec<String> {
    key.enum_keys().filter_map(Result::ok).collect()
}

/// An environment variable interpreted as a directory, or `None` when unset or empty.
pub fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Lists a directory, mapping the failure to a [`DiscoveryError`] that names the path.
pub fn read_dir(path: &Path) -> Result<Vec<std::fs::DirEntry>, DiscoveryError> {
    let entries = std::fs::read_dir(path).map_err(|source| DiscoveryError::io(path, source))?;

    Ok(entries.filter_map(Result::ok).collect())
}

/// Whether a path has the given extension, ignoring case.
pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|found| found.eq_ignore_ascii_case(extension))
}

/// Turns a folder or file stem into something worth showing.
///
/// Several launchers record no display name at all and the install directory is the only human
/// signal available — `Assassins Creed Odyssey`, `RocketLeague`. This unpacks the common
/// separators and splits runs of camel case, and deliberately does not try to be clever beyond
/// that: a wrong guess is more annoying than an unpolished one, and §6.4 lets the user rename.
pub fn readable_name(raw: &str) -> String {
    let spaced = raw.replace(['_', '-'], " ");
    let mut out = String::with_capacity(spaced.len());
    let mut chars = spaced.chars().peekable();
    let mut previous: Option<char> = None;

    while let Some(current) = chars.next() {
        if let Some(previous) = previous {
            let boundary = current.is_uppercase()
                && (previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || chars.peek().is_some_and(|next| next.is_lowercase())
                        && previous.is_uppercase());
            if boundary && !previous.is_whitespace() {
                out.push(' ');
            }
        }

        out.push(current);
        previous = Some(current);
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Executables that appear in install directories but are never what the user meant.
const NEVER_THE_GAME: &[&str] = &[
    "unins",
    "uninstall",
    "setup",
    "installer",
    "crashreport",
    "crashhandler",
    "crashpad",
    "vcredist",
    "dxsetup",
    "dotnetfx",
    "redist",
    "activation",
    "cleanup",
    "repair",
    "updater",
    "update",
    "launcherpatcher",
    "easyanticheat",
    "battleye",
    "config",
    "settings",
    "benchmark",
    "editor",
    "server",
];

/// Whether an executable could plausibly be the thing a user meant to start.
///
/// Installers, uninstallers, crash handlers, and redistributable bootstrappers all sit in the
/// same directories as the real program and are regularly what a registry entry points at.
/// Launching one is worse than showing nothing: at best it does nothing useful, at worst it
/// starts an uninstall.
pub fn is_plausible_entry_point(path: &Path) -> bool {
    if !has_extension(path, "exe") {
        return false;
    }

    let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
        return false;
    };

    let stem = stem.to_ascii_lowercase();
    !NEVER_THE_GAME.iter().any(|bad| stem.contains(bad))
}

/// Picks the executable in `dir` most likely to be the thing the user wants to start.
///
/// Used by the launchers that record an install directory but no entry point (Rockstar, EA,
/// GOG). The preference order is: an executable whose name resembles `name_hint`, then the only
/// candidate if there is exactly one. Anything more speculative returns `None` — surfacing a
/// wrong executable is worse than surfacing nothing, because the user then has to discover that
/// the item is broken rather than simply missing.
pub fn find_primary_executable(dir: &Path, name_hint: &str) -> Option<PathBuf> {
    let hint = squash(name_hint);
    let mut candidates = Vec::new();

    for entry in std::fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        let path = entry.path();
        if !is_plausible_entry_point(&path) {
            continue;
        }

        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)?
            .to_ascii_lowercase();
        candidates.push((squash(&stem), path));
    }

    if let Some((_, path)) = candidates
        .iter()
        .find(|(stem, _)| !hint.is_empty() && (stem.contains(&hint) || hint.contains(stem)))
    {
        return Some(path.clone());
    }

    match candidates.as_slice() {
        [(_, only)] => Some(only.clone()),
        _ => None,
    }
}

/// Lowercase alphanumerics only, so `Grand Theft Auto V` and `GTA5` compare on equal footing.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn readable_name_unpacks_the_usual_separators() {
        assert_eq!(readable_name("Rocket_League"), "Rocket League");
        assert_eq!(readable_name("counter-strike"), "counter strike");
        assert_eq!(readable_name("  Doom   Eternal "), "Doom Eternal");
    }

    #[test]
    fn readable_name_splits_camel_case() {
        assert_eq!(readable_name("RocketLeague"), "Rocket League");
        assert_eq!(readable_name("HalfLife2"), "Half Life2");
    }

    #[test]
    fn readable_name_leaves_acronyms_alone() {
        assert_eq!(readable_name("GTAV"), "GTAV");
        assert_eq!(readable_name("VALORANT"), "VALORANT");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("flint-util-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir should be creatable");
        dir
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").expect("file should be creatable");
    }

    #[test]
    fn the_primary_executable_prefers_a_name_match() {
        let dir = temp_dir("name-match");
        touch(&dir, "RocketLeague.exe");
        touch(&dir, "Launcher.exe");
        touch(&dir, "readme.txt");

        let found = find_primary_executable(&dir, "Rocket League").expect("should find one");
        assert_eq!(found.file_name().expect("has a name"), "RocketLeague.exe");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_primary_executable_ignores_installers_and_crash_handlers() {
        let dir = temp_dir("noise");
        touch(&dir, "unins000.exe");
        touch(&dir, "CrashReportClient.exe");
        touch(&dir, "Game.exe");

        let found = find_primary_executable(&dir, "Something Unrelated").expect("should find one");
        assert_eq!(found.file_name().expect("has a name"), "Game.exe");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ambiguous_directory_yields_nothing_rather_than_a_guess() {
        let dir = temp_dir("ambiguous");
        touch(&dir, "AlphaTool.exe");
        touch(&dir, "BetaTool.exe");

        assert!(find_primary_executable(&dir, "Gamma").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extensions_compare_without_regard_to_case() {
        assert!(has_extension(Path::new(r"C:\a\b.EXE"), "exe"));
        assert!(has_extension(Path::new(r"C:\a\b.Lnk"), "lnk"));
        assert!(!has_extension(Path::new(r"C:\a\b.dll"), "exe"));
    }
}
