//! The normalized shape every discovery source produces (spec §4.1, §6.1).
//!
//! This lives in the wire crate because the same shape travels to the UI, but nothing here is
//! specific to any launcher. That is the point of §35.6 and §35.7: Steam's `.acf` files, Epic's
//! JSON manifests, and the Windows uninstall registry all collapse into one representation
//! before anything downstream sees them, so adding a launcher never touches search, ranking, or
//! the palette.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// What a library item fundamentally is.
///
/// Deliberately coarse. This drives presentation and filtering, not behavior — behavior comes
/// from [`LaunchTarget`]. Mirrors the `kind` CHECK constraint on `library_items`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Game,
    Application,
    Website,
    Utility,
}

impl ItemKind {
    /// The string stored in the database and sent on the wire.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Application => "application",
            Self::Website => "website",
            Self::Utility => "utility",
        }
    }

    /// Parses the stored form. `None` for anything this build does not know.
    #[must_use]
    pub fn from_stored(text: &str) -> Option<Self> {
        match text {
            "game" => Some(Self::Game),
            "application" => Some(Self::Application),
            "website" => Some(Self::Website),
            "utility" => Some(Self::Utility),
            _ => None,
        }
    }
}

impl fmt::Display for ItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How an item is started (spec §6.3).
///
/// Each variant is an *officially supported* entry point for some class of software. The spec
/// is explicit that Flint should not reach past a launcher to the game executable, because
/// doing so breaks authentication, anti-cheat, updates, cloud saves, and DRM. Modeling the
/// mechanism as a closed set is what keeps that from being a matter of discipline: a provider
/// cannot express "run this exe directly" for something that needs a protocol URL without
/// choosing the wrong variant on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchTarget {
    /// Run an executable. `args` is a raw Windows command-line tail, not a token list —
    /// splitting and requoting a command line loses information that the callee may care about.
    Executable {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
    },

    /// Hand a URL to the shell. Covers both launcher protocols (`steam://rungameid/730`) and
    /// ordinary websites — from the launch path's perspective they are the same operation.
    Url { url: String },

    /// Activate a packaged app by its Application User Model ID (spec §6.3, "application
    /// identity invocation"). The only correct way to start an MSIX/Store app.
    AppIdentity { app_user_model_id: String },

    /// Invoke a `.lnk`. Launching the shortcut rather than its resolved target preserves the
    /// arguments, working directory, and `runas` flag its author chose.
    Shortcut { path: String },
}

impl LaunchTarget {
    /// The primary string form, for storage and for showing in diagnostics.
    #[must_use]
    pub fn target(&self) -> &str {
        match self {
            Self::Executable { path, .. } | Self::Shortcut { path } => path,
            Self::Url { url } => url,
            Self::AppIdentity { app_user_model_id } => app_user_model_id,
        }
    }

    /// Discriminator stored alongside [`LaunchTarget::target`] in the database.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Executable { .. } => "executable",
            Self::Url { .. } => "url",
            Self::AppIdentity { .. } => "app_identity",
            Self::Shortcut { .. } => "shortcut",
        }
    }
}

/// Something that can be launched, and that search can surface (spec §4.1).
///
/// Only discovered facts live here. User overrides — rename, custom artwork, hidden, favorite,
/// aliases — are stored separately and applied on read, because discovery reruns constantly and
/// must never be able to clobber what the user chose (spec §6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryItem {
    /// Identity that survives a rescan, namespaced by provider: `steam:730`, `epic:9d2d0eb6…`.
    ///
    /// Must be derived from something the source itself considers stable. A display name is
    /// not stable; an install path is not stable; an app id is.
    pub stable_id: String,

    /// The provider that found it. Matches [`Provider::id`](../../flint_core/discovery) and is
    /// free-form on the wire so a new launcher does not require a protocol bump.
    pub source: String,

    pub kind: ItemKind,
    pub display_name: String,
    pub launch: LaunchTarget,

    /// Cached artwork on disk, filled in asynchronously (spec §15.5). `None` means "not
    /// extracted yet or not available" — never a reason to withhold the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<String>,

    /// Provider-specific extras: install directory, launcher app id, publisher. Ordered so two
    /// scans of unchanged state serialize identically, which is what makes change detection a
    /// string comparison instead of a field-by-field diff.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl LibraryItem {
    /// A new item with no artwork and no metadata.
    pub fn new(
        stable_id: impl Into<String>,
        source: impl Into<String>,
        kind: ItemKind,
        display_name: impl Into<String>,
        launch: LaunchTarget,
    ) -> Self {
        Self {
            stable_id: stable_id.into(),
            source: source.into(),
            kind,
            display_name: display_name.into(),
            launch,
            icon_path: None,
            metadata: BTreeMap::new(),
        }
    }

    /// Attaches one piece of provider-specific context.
    #[must_use]
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn with_icon(mut self, icon_path: impl Into<String>) -> Self {
        self.icon_path = Some(icon_path.into());
        self
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_kind_round_trips_through_its_stored_form() {
        for kind in [
            ItemKind::Game,
            ItemKind::Application,
            ItemKind::Website,
            ItemKind::Utility,
        ] {
            assert_eq!(ItemKind::from_stored(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn an_unknown_kind_is_not_guessed() {
        assert_eq!(ItemKind::from_stored("spaceship"), None);
    }

    /// The C# side reads this shape, so the JSON is the contract.
    #[test]
    fn an_item_serializes_to_the_documented_shape() {
        let item = LibraryItem::new(
            "steam:730",
            "steam",
            ItemKind::Game,
            "Counter-Strike 2",
            LaunchTarget::Url {
                url: "steam://rungameid/730".to_owned(),
            },
        )
        .with_metadata("app_id", "730");

        assert_eq!(
            serde_json::to_value(&item).expect("should serialize"),
            json!({
                "stable_id": "steam:730",
                "source": "steam",
                "kind": "game",
                "display_name": "Counter-Strike 2",
                "launch": { "kind": "url", "url": "steam://rungameid/730" },
                "metadata": { "app_id": "730" }
            })
        );
    }

    #[test]
    fn absent_optional_fields_stay_out_of_the_payload() {
        let item = LibraryItem::new(
            "manual:notepad",
            "manual",
            ItemKind::Application,
            "Notepad",
            LaunchTarget::Executable {
                path: r"C:\Windows\notepad.exe".to_owned(),
                args: None,
                working_dir: None,
            },
        );

        let value = serde_json::to_value(&item).expect("should serialize");

        assert!(value.get("icon_path").is_none());
        assert!(value.get("metadata").is_none());
        assert!(value["launch"].get("args").is_none());
    }

    #[test]
    fn every_launch_target_round_trips() {
        let targets = [
            LaunchTarget::Executable {
                path: r"C:\game\game.exe".to_owned(),
                args: Some("-novid -high".to_owned()),
                working_dir: Some(r"C:\game".to_owned()),
            },
            LaunchTarget::Url {
                url: "uplay://launch/1234/0".to_owned(),
            },
            LaunchTarget::AppIdentity {
                app_user_model_id: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_owned(),
            },
            LaunchTarget::Shortcut {
                path: r"C:\ProgramData\…\Thing.lnk".to_owned(),
            },
        ];

        for target in targets {
            let text = serde_json::to_string(&target).expect("should serialize");
            let decoded: LaunchTarget = serde_json::from_str(&text).expect("should deserialize");
            assert_eq!(decoded, target);
        }
    }

    #[test]
    fn kind_and_target_agree_with_the_variant() {
        let shortcut = LaunchTarget::Shortcut {
            path: r"C:\a.lnk".to_owned(),
        };

        assert_eq!(shortcut.kind(), "shortcut");
        assert_eq!(shortcut.target(), r"C:\a.lnk");
    }
}
