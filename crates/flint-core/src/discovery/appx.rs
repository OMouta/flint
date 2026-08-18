//! Packaged applications: AppX and MSIX (spec §6.1).
//!
//! Packaged apps have no executable a launcher can sensibly run. They are activated by
//! Application User Model ID, which is what [`LaunchTarget::AppIdentity`] exists for — the
//! "application identity invocation" §6.3 names. Reaching into `WindowsApps` for the binary
//! would break the package's identity, its capabilities, and its update path.
//!
//! Enumeration goes through the WinRT `PackageManager` rather than the registry. The registry
//! layout under `ActivatableClasses` is undocumented and has changed between Windows releases;
//! `PackageManager` is the supported interface and gives the display name and AUMID directly.

use std::path::PathBuf;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use tracing::debug;
use windows::Management::Deployment::{PackageManager, PackageTypes};
use windows::core::HSTRING;

use super::watch::Target;
use super::{DiscoveryError, Provider};

pub const SOURCE: &str = "appx";

/// Where Windows records the packages activatable by the current user.
///
/// There is no supported change notification for `PackageManager`, and this key gains and loses
/// a subkey as packages are installed and removed. Watching it is the closest thing to an
/// install event that does not require polling the enumeration itself.
const ACTIVATABLE_CLASSES: &str = r"Software\Classes\ActivatableClasses\Package";

/// One activatable entry point inside an installed package.
///
/// A package can expose several — Office ships one package with many apps — so the unit here is
/// the entry, not the package.
#[derive(Debug, Clone)]
pub struct PackageEntry {
    pub family_name: String,
    pub install_path: Option<PathBuf>,
    /// Application User Model ID: `<family name>!<application id>`.
    pub app_user_model_id: String,
    pub display_name: String,
}

impl PackageEntry {
    /// Turns the entry into a library item under the given source and kind.
    ///
    /// Shared with [`super::xbox`], which surfaces the subset of packages that are games. Both
    /// providers building their items the same way is what keeps a package from being described
    /// two different ways depending on which one found it.
    pub fn into_item(self, source: &str, kind: ItemKind) -> LibraryItem {
        let mut item = LibraryItem::new(
            format!("{source}:{}", self.app_user_model_id),
            source,
            kind,
            self.display_name,
            LaunchTarget::AppIdentity {
                app_user_model_id: self.app_user_model_id,
            },
        )
        .with_metadata("package_family", self.family_name);

        if let Some(path) = self
            .install_path
            .and_then(|path| path.into_os_string().into_string().ok())
        {
            item.metadata.insert("install_location".to_owned(), path);
        }

        item
    }
}

/// Every activatable app installed for the current user.
///
/// Framework, resource, and background-only packages are left out: they have no entry a person
/// can start, and a package with no app list entries is precisely how Windows says so.
pub fn entries() -> Result<Vec<PackageEntry>, DiscoveryError> {
    let manager = PackageManager::new().map_err(|error| DiscoveryError::Platform {
        operation: "creating the package manager".to_owned(),
        detail: error.message(),
    })?;

    // An empty security id means "the user this process is running as" — the enumeration that
    // covers every package a person can actually start, and the one that does not need
    // administrator rights. `Main` drops framework, resource, and bundle packages, none of
    // which have anything to launch.
    let packages = manager
        .FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), PackageTypes::Main)
        .map_err(|error| DiscoveryError::Platform {
            operation: "enumerating packages".to_owned(),
            detail: error.message(),
        })?;

    let mut entries = Vec::new();

    for package in packages {
        // A package can be removed while this iterates, and a malformed one can fail any of
        // these calls. Neither is a reason to report the whole source as broken (spec §32).
        let Ok(family_name) = package.Id().and_then(|id| id.FamilyName()) else {
            continue;
        };
        let family_name = family_name.to_string();

        let install_path = package
            .InstalledPath()
            .ok()
            .map(|path| PathBuf::from(path.to_string()))
            .filter(|path| !path.as_os_str().is_empty());

        let app_entries = match package.GetAppListEntries() {
            Ok(app_entries) => app_entries,
            Err(error) => {
                debug!(package = %family_name, error = %error.message(), "skipped a package whose entries could not be read");
                continue;
            }
        };

        for app in app_entries {
            let Ok(app_user_model_id) = app.AppUserModelId() else {
                continue;
            };
            let Ok(display_name) = app
                .DisplayInfo()
                .and_then(|info| info.DisplayName())
                .map(|name| name.to_string())
            else {
                continue;
            };

            // A package that resolves its name from a resource file it no longer has reports an
            // `ms-resource:` token. Showing that in search would be worse than omitting the app.
            if display_name.is_empty() || display_name.starts_with("ms-resource:") {
                continue;
            }

            entries.push(PackageEntry {
                family_name: family_name.clone(),
                install_path: install_path.clone(),
                app_user_model_id: app_user_model_id.to_string(),
                display_name,
            });
        }
    }

    Ok(entries)
}

#[derive(Debug, Default)]
pub struct AppxProvider;

impl AppxProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Provider for AppxProvider {
    fn id(&self) -> &'static str {
        SOURCE
    }

    fn display_name(&self) -> &'static str {
        "Packaged applications"
    }

    fn discover(&self) -> Result<Vec<LibraryItem>, DiscoveryError> {
        Ok(entries()?
            .into_iter()
            // Xbox titles are packages too, and its provider surfaces them as games with the
            // right kind. Sharing one predicate is what keeps them from being either duplicated
            // or dropped by both.
            .filter(|entry| !super::xbox::is_game(entry))
            .map(|entry| entry.into_item(SOURCE, ItemKind::Application))
            .collect())
    }

    fn watch_targets(&self) -> Vec<Target> {
        vec![Target::user_key(ACTIVATABLE_CLASSES)]
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Reads the real machine: every Windows install has packaged apps, so this asserts on
    /// invariants rather than on a fixture that could not represent WinRT anyway.
    #[test]
    fn packaged_apps_are_discovered_and_launched_by_identity() {
        let items = AppxProvider::new()
            .discover()
            .expect("package enumeration should work on Windows");

        assert!(
            !items.is_empty(),
            "a Windows install always has at least one packaged app"
        );

        for item in &items {
            assert_eq!(item.source, SOURCE);
            assert!(!item.display_name.is_empty());
            match &item.launch {
                LaunchTarget::AppIdentity { app_user_model_id } => {
                    assert!(
                        app_user_model_id.contains('!'),
                        "{app_user_model_id} is not a well-formed AUMID"
                    );
                }
                other => panic!("packaged apps must launch by identity, got {other:?}"),
            }
        }
    }

    #[test]
    fn every_entry_has_its_own_stable_id() {
        let items = AppxProvider::new().discover().expect("should discover");
        let mut ids = HashSet::new();

        for item in &items {
            assert!(
                ids.insert(item.stable_id.clone()),
                "{} was reported twice",
                item.stable_id
            );
        }
    }

    #[test]
    fn unresolved_resource_names_are_not_surfaced() {
        let items = AppxProvider::new().discover().expect("should discover");

        for item in &items {
            assert!(
                !item.display_name.starts_with("ms-resource:"),
                "{} leaked an unresolved resource token",
                item.stable_id
            );
        }
    }
}
