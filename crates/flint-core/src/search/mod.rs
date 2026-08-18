//! The in-memory search index.
//!
//! Everything the palette can find lives here, in one flat list held for the life of the
//! process. The palette opening is not an event this module hears about: the index is already
//! built and already current, so a query is a pass over memory. There is no rebuild-on-open
//! path because there is nothing to rebuild.
//!
//! What the user changed and what discovery found are stored separately and merged here, so an
//! entry is the effective view: an override's name wins over the discovered one, aliases are
//! attached, and nothing downstream has to remember to apply either.

pub mod aliases;
pub mod matching;
pub mod rank;
pub mod update;
pub mod usage;

use std::collections::HashMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use flint_proto::library::{ItemKind, LaunchTarget, LibraryItem};
use matching::Haystack;
use rank::UsageStats;
use rusqlite::Connection;

use crate::db::DbError;
use crate::discovery::store;

/// The index, shared by every subsystem that reads or updates it.
///
/// An `RwLock` because queries vastly outnumber updates and must not queue behind each other.
/// **Never hold a guard across an `.await`** — the same rule the database lock has, for the
/// same reason.
pub type SharedIndex = Arc<RwLock<SearchIndex>>;

#[must_use]
pub fn shared(index: SearchIndex) -> SharedIndex {
    Arc::new(RwLock::new(index))
}

/// Takes the read lock, recovering from poisoning.
///
/// A panic while holding the lock leaves the index readable but possibly stale for one entry.
/// Refusing to search after that would turn a bug in one update into a dead palette.
pub fn read(index: &SharedIndex) -> RwLockReadGuard<'_, SearchIndex> {
    index
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Takes the write lock, recovering from poisoning.
pub fn write(index: &SharedIndex) -> RwLockWriteGuard<'_, SearchIndex> {
    index
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One searchable thing.
///
/// Holds effective values, not discovered ones: `display_name` is what the user sees and
/// searches against, whether that came from a launcher or from a rename.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    /// Stable identity, the same one the database and the wire use.
    pub id: String,
    pub kind: ItemKind,
    /// Provider id, e.g. `steam`.
    pub source: String,
    /// Provider name for display, e.g. `Steam`. Falls back to the id for a source this build
    /// no longer ships a provider for, because a stale row should still be findable.
    pub source_display_name: String,
    pub display_name: String,
    /// `display_name`, folded for matching. Derived, and kept beside it so a query never folds
    /// a name it is about to compare against.
    pub name: Haystack,
    pub launch: LaunchTarget,
    pub icon_path: Option<String>,
    /// User-defined search terms, folded the same way.
    pub aliases: Vec<Haystack>,
    pub favorite: bool,
    /// Hidden items stay indexed and are filtered at query time, so unhiding one is a flag
    /// change rather than a reload.
    pub hidden: bool,
    /// Manual ranking nudge. Positive lifts, negative buries.
    pub priority: i64,
    /// How often and how recently this has been launched. Kept on the entry so ranking a
    /// keystroke never touches the database.
    pub usage: UsageStats,
}

/// Every searchable entity, with a lookup from stable id to its position.
#[derive(Debug, Default)]
pub struct SearchIndex {
    entries: Vec<IndexEntry>,
    positions: HashMap<String, usize>,
}

impl SearchIndex {
    /// Reads the whole library out of the database and indexes it.
    ///
    /// Called once at startup. Everything after that is incremental.
    pub fn build(conn: &Connection) -> Result<Self, DbError> {
        let mut index = Self::default();

        for entry in load_entries(conn, Scope::All)? {
            index.insert(entry);
        }

        Ok(index)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn entries(&self) -> &[IndexEntry] {
        &self.entries
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&IndexEntry> {
        self.positions.get(id).and_then(|at| self.entries.get(*at))
    }

    /// Adds an entry, or replaces the one with the same id.
    pub fn insert(&mut self, entry: IndexEntry) {
        match self.positions.get(&entry.id) {
            Some(&at) => self.entries[at] = entry,
            None => {
                self.positions.insert(entry.id.clone(), self.entries.len());
                self.entries.push(entry);
            }
        }
    }

    /// Removes an entry by id. Reports whether there was one.
    pub fn remove(&mut self, id: &str) -> bool {
        let Some(at) = self.positions.remove(id) else {
            return false;
        };

        self.entries.swap_remove(at);

        // `swap_remove` moved the last entry into the hole, so its recorded position is now
        // wrong. Nothing else moved.
        if let Some(moved) = self.entries.get(at) {
            self.positions.insert(moved.id.clone(), at);
        }

        true
    }
}

/// How much of the library to read.
///
/// Narrowing exists for incremental updates: a scan is authoritative for its own source, so
/// rereading that source is the whole update.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope<'a> {
    All,
    Source(&'a str),
    Item(&'a str),
}

/// Reads entries from the database, with user edits already applied.
pub(crate) fn load_entries(
    conn: &Connection,
    scope: Scope<'_>,
) -> Result<Vec<IndexEntry>, DbError> {
    let items = match scope {
        Scope::All => store::load_all(conn)?,
        Scope::Source(source) => store::load_source(conn, source)?,
        Scope::Item(stable_id) => store::load_item(conn, stable_id)?,
    };

    let mut overrides = load_overrides(conn)?;
    let mut aliases = load_aliases(conn)?;
    let mut usage = usage::load(conn)?;

    Ok(items
        .into_iter()
        .map(|item| {
            let overrides = overrides.remove(&item.stable_id).unwrap_or_default();
            let aliases = aliases.remove(&item.stable_id).unwrap_or_default();
            let usage = usage.remove(&item.stable_id).unwrap_or_default();
            entry_from(item, overrides, aliases, usage)
        })
        .collect())
}

fn entry_from(
    item: LibraryItem,
    overrides: Overrides,
    aliases: Vec<String>,
    usage: UsageStats,
) -> IndexEntry {
    let source_display_name = crate::discovery::source_display_name(&item.source)
        .unwrap_or(&item.source)
        .to_owned();

    let display_name = overrides.display_name.unwrap_or(item.display_name);
    let name = Haystack::new(&display_name);
    let aliases = aliases.iter().map(|alias| Haystack::new(alias)).collect();

    IndexEntry {
        id: item.stable_id,
        kind: item.kind,
        source: item.source,
        source_display_name,
        display_name,
        name,
        launch: item.launch,
        icon_path: overrides.icon_path.or(item.icon_path),
        aliases,
        favorite: overrides.favorite,
        hidden: overrides.hidden,
        priority: overrides.priority,
        usage,
    }
}

/// The user's edits to one item. Absent means "no overrides", which is the common case.
#[derive(Debug, Default)]
struct Overrides {
    display_name: Option<String>,
    icon_path: Option<String>,
    favorite: bool,
    hidden: bool,
    priority: i64,
}

fn load_overrides(conn: &Connection) -> Result<HashMap<String, Overrides>, DbError> {
    let mut statement = conn.prepare(
        "SELECT i.stable_id, o.display_name, o.icon_path, o.favorite, o.hidden, o.priority
         FROM library_item_overrides o
         JOIN library_items i ON i.id = o.library_item_id",
    )?;

    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            Overrides {
                display_name: row.get(1)?,
                icon_path: row.get(2)?,
                favorite: row.get::<_, i64>(3)? != 0,
                hidden: row.get::<_, i64>(4)? != 0,
                priority: row.get(5)?,
            },
        ))
    })?;

    let mut by_item = HashMap::new();
    for row in rows {
        let (stable_id, overrides) = row?;
        by_item.insert(stable_id, overrides);
    }

    Ok(by_item)
}

fn load_aliases(conn: &Connection) -> Result<HashMap<String, Vec<String>>, DbError> {
    let mut statement = conn.prepare(
        "SELECT i.stable_id, a.alias
         FROM aliases a
         JOIN library_items i ON i.id = a.library_item_id
         ORDER BY a.alias",
    )?;

    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    let mut by_item: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (stable_id, alias) = row?;
        // Stored as the user typed it. Folding belongs to [`Haystack`], which needs the
        // original case to find word boundaries.
        by_item.entry(stable_id).or_default().push(alias);
    }

    Ok(by_item)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
pub(crate) mod tests {
    use super::*;
    use crate::db::Database;
    use rusqlite::params;

    pub(crate) fn game(stable_id: &str, name: &str) -> LibraryItem {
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

    /// A database with the given items already discovered.
    ///
    /// Grouped by source before writing, because a scan is authoritative for its provider:
    /// applying them one at a time would leave only the last item of each source.
    pub(crate) fn database_with(items: &[LibraryItem]) -> Database {
        let mut db = Database::open_in_memory().expect("database should open");

        let mut by_source: HashMap<&str, Vec<LibraryItem>> = HashMap::new();
        for item in items {
            by_source
                .entry(item.source.as_str())
                .or_default()
                .push(item.clone());
        }

        for (source, items) in by_source {
            store::apply_scan(&mut db, source, &items, 1_000).expect("scan should apply");
        }

        db
    }

    pub(crate) fn row_id(db: &Database, stable_id: &str) -> i64 {
        db.connection()
            .query_row(
                "SELECT id FROM library_items WHERE stable_id = ?1",
                params![stable_id],
                |row| row.get(0),
            )
            .expect("item should exist")
    }

    #[test]
    fn the_index_holds_everything_discovered() {
        let db = database_with(&[
            game("steam:730", "Counter-Strike 2"),
            game("steam:570", "Dota 2"),
        ]);

        let index = SearchIndex::build(db.connection()).expect("index should build");

        assert_eq!(index.len(), 2);
        assert_eq!(
            index
                .get("steam:730")
                .map(|entry| entry.display_name.as_str()),
            Some("Counter-Strike 2")
        );
    }

    #[test]
    fn a_provider_id_is_resolved_to_its_display_name() {
        let db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = SearchIndex::build(db.connection()).expect("index should build");

        assert_eq!(
            index
                .get("steam:730")
                .map(|entry| entry.source_display_name.as_str()),
            Some("Steam")
        );
    }

    #[test]
    fn user_edits_win_over_what_discovery_found() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let id = row_id(&db, "steam:730");

        db.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO library_item_overrides
                     (library_item_id, display_name, favorite, hidden, priority, updated_at)
                 VALUES (?1, 'CS', 1, 1, 5, 0)",
                params![id],
            )?;
            tx.execute(
                "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'CS2', 0)",
                params![id],
            )
        })
        .expect("edits should apply");

        let index = SearchIndex::build(db.connection()).expect("index should build");
        let entry = index.get("steam:730").expect("entry should exist");

        assert_eq!(entry.display_name, "CS");
        assert!(entry.favorite);
        assert!(
            entry.hidden,
            "a hidden item stays indexed and is filtered at query time"
        );
        assert_eq!(entry.priority, 5);
        assert_eq!(
            entry
                .aliases
                .iter()
                .map(Haystack::folded)
                .collect::<Vec<_>>(),
            ["cs2"],
            "aliases are folded once, at index time"
        );
    }

    #[test]
    fn inserting_the_same_id_replaces_rather_than_duplicates() {
        let db = database_with(&[game("steam:730", "CS:GO")]);
        let mut index = SearchIndex::build(db.connection()).expect("index should build");

        let mut renamed = index.get("steam:730").expect("entry should exist").clone();
        renamed.display_name = "Counter-Strike 2".to_owned();
        index.insert(renamed);

        assert_eq!(index.len(), 1);
        assert_eq!(
            index
                .get("steam:730")
                .map(|entry| entry.display_name.as_str()),
            Some("Counter-Strike 2")
        );
    }

    #[test]
    fn removing_an_entry_keeps_the_rest_findable() {
        let db = database_with(&[
            game("steam:730", "Counter-Strike 2"),
            game("steam:570", "Dota 2"),
            game("steam:440", "Team Fortress 2"),
        ]);
        let mut index = SearchIndex::build(db.connection()).expect("index should build");

        // Removing anything but the last entry swaps the last one into the hole, so its
        // recorded position has to be corrected.
        assert!(index.remove("steam:440"));

        assert_eq!(index.len(), 2);
        assert!(index.get("steam:440").is_none());
        assert!(index.get("steam:730").is_some());
        assert!(index.get("steam:570").is_some());
        assert!(!index.remove("steam:440"), "removing twice is not an error");
    }
}
