//! Persisting what discovery found.
//!
//! A scan by one provider is authoritative for that provider: whatever it returned is the
//! complete set of items from that source, so anything else still carrying that source is gone
//! and the row goes with it. That rule is only safe because [`Provider::discover`] is required
//! to fail rather than return a partial list — a provider that cannot see all of its libraries
//! must say so, not quietly report half of them.
//!
//! Nothing here touches `library_item_overrides`, `aliases`, or `usage_events`. Rediscovery
//! happens constantly and must never be able to undo a rename, an alias, or a favorite; the
//! foreign keys only cascade when an item genuinely disappears.
//!
//! [`Provider::discover`]: super::Provider::discover

use std::collections::BTreeMap;

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use rusqlite::{Connection, Transaction, params};
use tracing::warn;

use crate::db::{Database, DbError};

/// What one provider's scan changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanDiff {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
}

impl ScanDiff {
    /// Whether the library actually moved. A scan that changed nothing should not wake the
    /// index or the UI.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.added == 0 && self.updated == 0 && self.removed == 0
    }
}

/// Writes one provider's results, replacing everything previously known from that source.
///
/// The whole scan lands in a single transaction, so a crash halfway through leaves the previous
/// library intact rather than a half-replaced one.
pub fn apply_scan(
    db: &mut Database,
    source: &str,
    items: &[LibraryItem],
    now_ms: i64,
) -> Result<ScanDiff, DbError> {
    db.with_transaction(|tx| write_scan(tx, source, items, now_ms))
}

fn write_scan(
    tx: &Transaction<'_>,
    source: &str,
    items: &[LibraryItem],
    now_ms: i64,
) -> rusqlite::Result<ScanDiff> {
    let mut diff = ScanDiff::default();

    let mut existing = tx.prepare(
        "SELECT display_name, launch_target, launch_kind, launch_args, working_dir, metadata
         FROM library_items WHERE stable_id = ?1",
    )?;

    let mut insert = tx.prepare(
        "INSERT INTO library_items
             (stable_id, source, kind, display_name, launch_target, launch_kind,
              launch_args, working_dir, icon_path, metadata, discovered_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
    )?;

    // `icon_path` is coalesced rather than overwritten: artwork is extracted on its own
    // schedule, and a rescan that ran before the icon job finished must not throw away the
    // icon the previous pass produced.
    let mut update = tx.prepare(
        "UPDATE library_items SET
             source = ?2, kind = ?3, display_name = ?4, launch_target = ?5, launch_kind = ?6,
             launch_args = ?7, working_dir = ?8, icon_path = COALESCE(?9, icon_path),
             metadata = ?10, last_seen_at = ?11
         WHERE stable_id = ?1",
    )?;

    let mut touch =
        tx.prepare("UPDATE library_items SET last_seen_at = ?2 WHERE stable_id = ?1")?;

    for item in items {
        let (target, args, working_dir) = launch_columns(&item.launch);
        let metadata = encode_metadata(&item.metadata);

        let previous = existing
            .query_row(params![item.stable_id], |row| {
                Ok(Fingerprint {
                    display_name: row.get(0)?,
                    launch_target: row.get(1)?,
                    launch_kind: row.get(2)?,
                    launch_args: row.get(3)?,
                    working_dir: row.get(4)?,
                    metadata: row.get(5)?,
                })
            })
            .ok();

        let current = Fingerprint {
            display_name: item.display_name.clone(),
            launch_target: target.clone(),
            launch_kind: item.launch.kind().to_owned(),
            launch_args: args.clone(),
            working_dir: working_dir.clone(),
            metadata: metadata.clone(),
        };

        match previous {
            Some(previous) if previous == current => {
                touch.execute(params![item.stable_id, now_ms])?;
                diff.unchanged += 1;
            }
            Some(_) => {
                update.execute(params![
                    item.stable_id,
                    source,
                    item.kind.as_str(),
                    item.display_name,
                    target,
                    item.launch.kind(),
                    args,
                    working_dir,
                    item.icon_path,
                    metadata,
                    now_ms,
                ])?;
                diff.updated += 1;
            }
            None => {
                insert.execute(params![
                    item.stable_id,
                    source,
                    item.kind.as_str(),
                    item.display_name,
                    target,
                    item.launch.kind(),
                    args,
                    working_dir,
                    item.icon_path,
                    metadata,
                    now_ms,
                ])?;
                diff.added += 1;
            }
        }
    }

    // `json_each` over the seen ids rather than a generated `IN (?, ?, …)`: exact, one
    // statement, and unbothered by a library of several thousand items.
    let seen = serde_json::Value::Array(
        items
            .iter()
            .map(|item| serde_json::Value::String(item.stable_id.clone()))
            .collect(),
    )
    .to_string();

    diff.removed = tx.execute(
        "DELETE FROM library_items
         WHERE source = ?1 AND stable_id NOT IN (SELECT value FROM json_each(?2))",
        params![source, seen],
    )?;

    Ok(diff)
}

/// The fields a rescan can change. Comparing these decides "updated" against "unchanged", which
/// is what keeps an idle machine from rewriting the whole library every few minutes.
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    display_name: String,
    launch_target: String,
    launch_kind: String,
    launch_args: Option<String>,
    working_dir: Option<String>,
    metadata: Option<String>,
}

fn launch_columns(launch: &LaunchTarget) -> (String, Option<String>, Option<String>) {
    match launch {
        LaunchTarget::Executable {
            path,
            args,
            working_dir,
        } => (path.clone(), args.clone(), working_dir.clone()),
        other => (other.target().to_owned(), None, None),
    }
}

fn encode_metadata(metadata: &BTreeMap<String, String>) -> Option<String> {
    if metadata.is_empty() {
        return None;
    }

    serde_json::to_string(metadata).ok()
}

/// Reads every discovered item back, ignoring user overrides.
///
/// This is what the in-memory index is built from at startup. Overrides are applied a layer up,
/// because the index needs to know both what was discovered and what the user changed about it.
pub fn load_all(conn: &Connection) -> Result<Vec<LibraryItem>, DbError> {
    load_where(conn, "1 = 1", params![])
}

/// Reads back only what one provider found.
///
/// A scan is authoritative for its own source, so this is the whole input an incremental
/// reindex of that source needs.
pub fn load_source(conn: &Connection, source: &str) -> Result<Vec<LibraryItem>, DbError> {
    load_where(conn, "source = ?1", params![source])
}

/// Reads one item back, or nothing if it is gone. Returned as a list so callers can treat it
/// the same as any other read.
pub fn load_item(conn: &Connection, stable_id: &str) -> Result<Vec<LibraryItem>, DbError> {
    load_where(conn, "stable_id = ?1", params![stable_id])
}

fn load_where(
    conn: &Connection,
    predicate: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<LibraryItem>, DbError> {
    let mut statement = conn.prepare(&format!(
        "SELECT stable_id, source, kind, display_name, launch_target, launch_kind,
                launch_args, working_dir, icon_path, metadata
         FROM library_items WHERE {predicate} ORDER BY stable_id"
    ))?;

    let rows = statement.query_map(parameters, |row| {
        Ok(StoredRow {
            stable_id: row.get(0)?,
            source: row.get(1)?,
            kind: row.get(2)?,
            display_name: row.get(3)?,
            launch_target: row.get(4)?,
            launch_kind: row.get(5)?,
            launch_args: row.get(6)?,
            working_dir: row.get(7)?,
            icon_path: row.get(8)?,
            metadata: row.get(9)?,
        })
    })?;

    let mut items = Vec::new();
    for row in rows {
        match row?.into_item() {
            Some(item) => items.push(item),
            None => {
                // A row written by a newer build, or hand-edited. Skipping it is better than
                // failing the whole load and leaving search empty.
                warn!("skipped a library row this build cannot interpret");
            }
        }
    }

    Ok(items)
}

struct StoredRow {
    stable_id: String,
    source: String,
    kind: String,
    display_name: String,
    launch_target: String,
    launch_kind: String,
    launch_args: Option<String>,
    working_dir: Option<String>,
    icon_path: Option<String>,
    metadata: Option<String>,
}

impl StoredRow {
    fn into_item(self) -> Option<LibraryItem> {
        let launch = match self.launch_kind.as_str() {
            "executable" => LaunchTarget::Executable {
                path: self.launch_target,
                args: self.launch_args,
                working_dir: self.working_dir,
            },
            "url" => LaunchTarget::Url {
                url: self.launch_target,
            },
            "app_identity" => LaunchTarget::AppIdentity {
                app_user_model_id: self.launch_target,
            },
            "shortcut" => LaunchTarget::Shortcut {
                path: self.launch_target,
            },
            _ => return None,
        };

        Some(LibraryItem {
            stable_id: self.stable_id,
            source: self.source,
            kind: ItemKind::from_stored(&self.kind)?,
            display_name: self.display_name,
            launch,
            icon_path: self.icon_path,
            metadata: self
                .metadata
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
        })
    }
}

/// Records the artwork extracted for an item.
///
/// Separate from [`apply_scan`] because icons arrive long after the text results do, and the
/// two must never be forced to wait for each other.
pub fn set_icon_path(db: &mut Database, stable_id: &str, icon_path: &str) -> Result<bool, DbError> {
    let updated = db.with_transaction(|tx| {
        tx.execute(
            "UPDATE library_items SET icon_path = ?2 WHERE stable_id = ?1",
            params![stable_id, icon_path],
        )
    })?;

    Ok(updated > 0)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    fn game(stable_id: &str, name: &str) -> LibraryItem {
        LibraryItem::new(
            stable_id,
            "steam",
            ItemKind::Game,
            name,
            LaunchTarget::Url {
                url: format!(
                    "steam://rungameid/{}",
                    stable_id.trim_start_matches("steam:")
                ),
            },
        )
    }

    fn database() -> Database {
        Database::open_in_memory().expect("database should open")
    }

    #[test]
    fn a_first_scan_inserts_everything() {
        let mut db = database();
        let items = [
            game("steam:730", "Counter-Strike 2"),
            game("steam:570", "Dota 2"),
        ];

        let diff = apply_scan(&mut db, "steam", &items, 1_000).expect("scan should apply");

        assert_eq!(diff.added, 2);
        assert_eq!(diff.removed, 0);
        assert_eq!(load_all(db.connection()).expect("should load").len(), 2);
    }

    #[test]
    fn rescanning_unchanged_state_reports_no_movement() {
        let mut db = database();
        let items = [game("steam:730", "Counter-Strike 2")];

        apply_scan(&mut db, "steam", &items, 1_000).expect("first scan");
        let diff = apply_scan(&mut db, "steam", &items, 2_000).expect("second scan");

        assert_eq!(
            diff,
            ScanDiff {
                unchanged: 1,
                ..ScanDiff::default()
            }
        );
        assert!(
            diff.is_empty(),
            "an unchanged scan should not wake anything"
        );
    }

    #[test]
    fn a_renamed_item_is_updated_rather_than_duplicated() {
        let mut db = database();

        apply_scan(&mut db, "steam", &[game("steam:730", "CS:GO")], 1_000).expect("first scan");
        let diff = apply_scan(
            &mut db,
            "steam",
            &[game("steam:730", "Counter-Strike 2")],
            2_000,
        )
        .expect("second scan");

        assert_eq!(diff.updated, 1);
        assert_eq!(diff.added, 0);

        let items = load_all(db.connection()).expect("should load");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].display_name, "Counter-Strike 2");
    }

    #[test]
    fn an_uninstalled_item_is_removed() {
        let mut db = database();
        apply_scan(
            &mut db,
            "steam",
            &[game("steam:730", "CS2"), game("steam:570", "Dota 2")],
            1_000,
        )
        .expect("first scan");

        let diff =
            apply_scan(&mut db, "steam", &[game("steam:730", "CS2")], 2_000).expect("second scan");

        assert_eq!(diff.removed, 1);
        let items = load_all(db.connection()).expect("should load");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].stable_id, "steam:730");
    }

    /// One provider's scan must never touch another's rows.
    #[test]
    fn a_scan_only_owns_its_own_source() {
        let mut db = database();
        apply_scan(&mut db, "steam", &[game("steam:730", "CS2")], 1_000).expect("steam scan");

        let epic = LibraryItem::new(
            "epic:abc",
            "epic",
            ItemKind::Game,
            "Fortnite",
            LaunchTarget::Url {
                url: "com.epicgames.launcher://apps/abc?action=launch".to_owned(),
            },
        );
        apply_scan(&mut db, "epic", &[epic], 1_000).expect("epic scan");

        // Steam now reports nothing at all; Epic's item must survive.
        let diff = apply_scan(&mut db, "steam", &[], 2_000).expect("empty steam scan");

        assert_eq!(diff.removed, 1);
        let items = load_all(db.connection()).expect("should load");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].source, "epic");
    }

    /// Rediscovery reruns constantly and must not be able to undo what the user chose.
    #[test]
    fn user_overrides_and_aliases_survive_a_rescan() {
        let mut db = database();
        apply_scan(&mut db, "steam", &[game("steam:730", "CS2")], 1_000).expect("first scan");

        let id: i64 = db
            .connection()
            .query_row(
                "SELECT id FROM library_items WHERE stable_id = 'steam:730'",
                [],
                |row| row.get(0),
            )
            .expect("row should exist");

        db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO library_item_overrides (library_item_id, display_name, favorite, updated_at)
                 VALUES (?1, 'Counter-Strike', 1, 0)",
                params![id],
            )?;
            tx.execute(
                "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'cs', 0)",
                params![id],
            )
        })
        .expect("user edits should apply");

        apply_scan(
            &mut db,
            "steam",
            &[game("steam:730", "Counter-Strike 2")],
            2_000,
        )
        .expect("rescan");

        let (name, favorite): (String, i64) = db
            .connection()
            .query_row(
                "SELECT display_name, favorite FROM library_item_overrides WHERE library_item_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("override should survive");

        assert_eq!(name, "Counter-Strike");
        assert_eq!(favorite, 1);

        let aliases: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM aliases", [], |row| row.get(0))
            .expect("count should read");
        assert_eq!(aliases, 1);
    }

    #[test]
    fn artwork_survives_a_rescan_that_does_not_carry_it() {
        let mut db = database();
        apply_scan(&mut db, "steam", &[game("steam:730", "CS2")], 1_000).expect("first scan");

        set_icon_path(&mut db, "steam:730", r"C:\cache\730.png").expect("icon should record");

        // The provider does not extract artwork, so its next scan carries no icon at all.
        apply_scan(
            &mut db,
            "steam",
            &[game("steam:730", "Counter-Strike 2")],
            2_000,
        )
        .expect("rescan");

        let items = load_all(db.connection()).expect("should load");
        assert_eq!(items[0].icon_path.as_deref(), Some(r"C:\cache\730.png"));
    }

    #[test]
    fn every_launch_target_survives_a_round_trip() {
        let mut db = database();
        let items = [
            LibraryItem::new(
                "a:1",
                "a",
                ItemKind::Application,
                "Exe",
                LaunchTarget::Executable {
                    path: r"C:\a\a.exe".to_owned(),
                    args: Some("--fast".to_owned()),
                    working_dir: Some(r"C:\a".to_owned()),
                },
            ),
            LibraryItem::new(
                "a:2",
                "a",
                ItemKind::Game,
                "Url",
                LaunchTarget::Url {
                    url: "steam://rungameid/1".to_owned(),
                },
            ),
            LibraryItem::new(
                "a:3",
                "a",
                ItemKind::Application,
                "Packaged",
                LaunchTarget::AppIdentity {
                    app_user_model_id: "Some.Package_8wek!App".to_owned(),
                },
            ),
            LibraryItem::new(
                "a:4",
                "a",
                ItemKind::Application,
                "Link",
                LaunchTarget::Shortcut {
                    path: r"C:\a\a.lnk".to_owned(),
                },
            )
            .with_metadata("publisher", "Someone"),
        ];

        apply_scan(&mut db, "a", &items, 1_000).expect("scan should apply");
        let loaded = load_all(db.connection()).expect("should load");

        assert_eq!(loaded, items);
    }
}
