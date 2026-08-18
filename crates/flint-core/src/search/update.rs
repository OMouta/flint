//! Keeping the index current.
//!
//! Every update here is scoped to what actually changed: a provider's scan reindexes that
//! provider, an edit reindexes that item, an artwork pass touches only the entries that gained
//! an icon. Nothing in this file can rebuild the whole index, which is the point — the palette
//! opening is not a reason to reread the library, and §5.3 is a property of the code rather
//! than a rule to remember.

use std::collections::HashSet;

use rusqlite::Connection;
use tracing::debug;

use super::{Scope, SharedIndex, load_entries};
use crate::db::DbError;

/// What one incremental update moved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexDelta {
    pub indexed: usize,
    pub removed: usize,
}

impl IndexDelta {
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.indexed == 0 && self.removed == 0
    }
}

/// Rereads one provider's items into the index.
///
/// A scan is authoritative for its source, so anything the index still holds from that source
/// and the database no longer has is gone. Other sources are untouched.
pub fn reindex_source(
    index: &SharedIndex,
    conn: &Connection,
    source: &str,
) -> Result<IndexDelta, DbError> {
    let entries = load_entries(conn, Scope::Source(source))?;
    let present: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();

    let mut index = super::write(index);

    let stale: Vec<String> = index
        .entries()
        .iter()
        .filter(|entry| entry.source == source && !present.contains(entry.id.as_str()))
        .map(|entry| entry.id.clone())
        .collect();

    let mut delta = IndexDelta::default();

    for id in stale {
        if index.remove(&id) {
            delta.removed += 1;
        }
    }

    for entry in entries {
        index.insert(entry);
        delta.indexed += 1;
    }

    debug!(
        source,
        indexed = delta.indexed,
        removed = delta.removed,
        "reindexed a source"
    );

    Ok(delta)
}

/// Rereads one item, for a change to its name, aliases, artwork, or flags.
///
/// Removes it from the index if it is no longer in the database.
pub fn reindex_item(
    index: &SharedIndex,
    conn: &Connection,
    stable_id: &str,
) -> Result<(), DbError> {
    let entry = load_entries(conn, Scope::Item(stable_id))?.pop();

    let mut index = super::write(index);
    match entry {
        Some(entry) => index.insert(entry),
        None => {
            index.remove(stable_id);
        }
    }

    Ok(())
}

/// Picks up artwork extracted since the entries were indexed.
///
/// Artwork lands long after the items do, and it is the only field that changes without the
/// item itself changing — so it gets its own pass rather than a rescan.
pub fn refresh_icons(index: &SharedIndex, conn: &Connection) -> Result<usize, DbError> {
    let mut statement =
        conn.prepare("SELECT stable_id, icon_path FROM library_items WHERE icon_path IS NOT NULL")?;

    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    let mut index = super::write(index);
    let mut refreshed = 0;

    for row in rows {
        let (stable_id, icon_path) = row?;

        let Some(entry) = index.get(&stable_id) else {
            continue;
        };

        // A user-set icon is an override and already won at load time; only fill what the
        // index still considers missing or stale.
        if entry.icon_path.as_deref() == Some(icon_path.as_str()) {
            continue;
        }

        let mut entry = entry.clone();
        entry.icon_path = Some(icon_path);
        index.insert(entry);
        refreshed += 1;
    }

    Ok(refreshed)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::discovery::store;
    use crate::search::matching::Haystack;
    use crate::search::tests::{database_with, game, row_id};
    use crate::search::{SearchIndex, read};
    use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
    use rusqlite::params;

    fn indexed(db: &Database) -> SharedIndex {
        super::super::shared(SearchIndex::build(db.connection()).expect("index should build"))
    }

    fn app(stable_id: &str, name: &str) -> LibraryItem {
        LibraryItem::new(
            stable_id,
            "start_menu",
            ItemKind::Application,
            name,
            LaunchTarget::Shortcut {
                path: format!(r"C:\shortcuts\{name}.lnk"),
            },
        )
    }

    #[test]
    fn a_scan_adds_and_removes_only_its_own_source() {
        let mut db = database_with(&[
            game("steam:730", "Counter-Strike 2"),
            app("sm:1", "Notepad"),
        ]);
        let index = indexed(&db);

        // Steam now reports a different set; the Start menu item must survive untouched.
        store::apply_scan(&mut db, "steam", &[game("steam:570", "Dota 2")], 2_000)
            .expect("scan should apply");

        let delta = reindex_source(&index, db.connection(), "steam").expect("reindex should work");

        assert_eq!(
            delta,
            IndexDelta {
                indexed: 1,
                removed: 1
            }
        );

        let index = read(&index);
        assert_eq!(index.len(), 2);
        assert!(index.get("steam:730").is_none());
        assert!(index.get("steam:570").is_some());
        assert!(index.get("sm:1").is_some());
    }

    #[test]
    fn a_rename_reaches_the_index_without_a_rebuild() {
        let mut db = database_with(&[game("steam:730", "CS:GO")]);
        let index = indexed(&db);

        store::apply_scan(
            &mut db,
            "steam",
            &[game("steam:730", "Counter-Strike 2")],
            2_000,
        )
        .expect("scan should apply");
        reindex_source(&index, db.connection(), "steam").expect("reindex should work");

        assert_eq!(
            read(&index)
                .get("steam:730")
                .map(|entry| entry.display_name.as_str()),
            Some("Counter-Strike 2")
        );
    }

    #[test]
    fn an_alias_reaches_the_index_as_soon_as_it_is_stored() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);
        let id = row_id(&db, "steam:730");

        db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'CS', 0)",
                params![id],
            )
        })
        .expect("alias should store");

        reindex_item(&index, db.connection(), "steam:730").expect("reindex should work");

        assert_eq!(
            read(&index).get("steam:730").map(|entry| entry
                .aliases
                .iter()
                .map(Haystack::folded)
                .collect()),
            Some(vec!["cs".to_owned()])
        );
    }

    #[test]
    fn reindexing_an_item_the_database_no_longer_has_drops_it() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        store::apply_scan(&mut db, "steam", &[], 2_000).expect("empty scan should apply");
        reindex_item(&index, db.connection(), "steam:730").expect("reindex should work");

        assert!(read(&index).is_empty());
    }

    #[test]
    fn artwork_extracted_later_reaches_the_entries_that_gained_it() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        assert!(
            read(&index)
                .get("steam:730")
                .expect("entry")
                .icon_path
                .is_none()
        );

        store::set_icon_path(&mut db, "steam:730", r"C:\cache\730.png")
            .expect("icon should record");

        assert_eq!(
            refresh_icons(&index, db.connection()).expect("refresh should work"),
            1
        );
        assert_eq!(
            read(&index)
                .get("steam:730")
                .and_then(|entry| entry.icon_path.clone()),
            Some(r"C:\cache\730.png".to_owned())
        );

        assert_eq!(
            refresh_icons(&index, db.connection()).expect("refresh should work"),
            0,
            "a second pass should find nothing to do"
        );
    }
}
