//! What a search returns.
//!
//! Results arrive as pages rather than as one list, because they do not all arrive at once: the
//! local index answers immediately and anything slower — an extension searching a remote
//! service — sends its own page when it has one. The palette shows the first page as soon as it
//! lands, which is the whole reason the query is a stream and not a call.

use serde::{Deserialize, Serialize};

use crate::library::ItemKind;

/// The origin of results produced by the in-memory index. Anything else is an extension or
/// integration id.
pub const LOCAL_ORIGIN: &str = "local";

/// One batch of results from one producer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchPage {
    /// Who produced this page: [`LOCAL_ORIGIN`], or an extension id.
    ///
    /// The client replaces the local page and appends the rest, so a slow producer can never
    /// displace the results the user is already looking at.
    pub origin: String,

    /// Already ranked, best first.
    pub results: Vec<SearchResult>,
}

/// One row in the palette.
///
/// Deliberately presentation-shaped: the core decides what a result *is* and where it ranks,
/// and the UI is handed exactly what it needs to draw a row. Adding a field here should mean a
/// row shows something new, not that a client can compute something itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Stable id of the matched item. Sent back to invoke it.
    pub id: String,
    pub title: String,

    /// Secondary line: a path, a URL — whatever identifies this among similar names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,

    /// Where it came from, for display: `Steam`, `Start Menu`.
    pub source: String,
    pub kind: ItemKind,

    /// Cached artwork, if any has been extracted yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<String>,

    /// What Enter will do, e.g. `Play`. Shown on the selected row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_hint: Option<String>,

    /// The rank score. Carried for diagnostics — the order is already the answer.
    pub score: f32,
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use serde_json::json;

    /// The C# side reads this shape, so the JSON is the contract.
    #[test]
    fn a_page_serializes_to_the_documented_shape() {
        let page = SearchPage {
            origin: LOCAL_ORIGIN.to_owned(),
            results: vec![SearchResult {
                id: "steam:730".to_owned(),
                title: "Counter-Strike 2".to_owned(),
                subtitle: None,
                source: "Steam".to_owned(),
                kind: ItemKind::Game,
                icon_path: None,
                action_hint: Some("Play".to_owned()),
                score: 1.0,
            }],
        };

        assert_eq!(
            serde_json::to_value(&page).expect("should serialize"),
            json!({
                "origin": "local",
                "results": [{
                    "id": "steam:730",
                    "title": "Counter-Strike 2",
                    "source": "Steam",
                    "kind": "game",
                    "action_hint": "Play",
                    "score": 1.0
                }]
            })
        );
    }
}
