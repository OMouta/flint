//! User-defined search terms.
//!
//! An alias is the strongest signal in search: the user has stated, in advance, what they will
//! type for a thing. Storage is deliberately strict about it — one alias points at one item, so
//! typing it can never be ambiguous.

use rusqlite::{Connection, params};

use super::SharedIndex;
use super::update::reindex_item;
use crate::db::{Database, DbError};

/// What happened when an alias was added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasOutcome {
    Added,
    /// The item already had it. Nothing changed, and that is not a failure.
    AlreadyPresent,
    /// Another item owns it. Refused rather than moved: silently retargeting a term the user
    /// set earlier is the kind of surprise that makes search feel unreliable.
    Taken {
        by: String,
    },
    /// The alias was empty once trimmed, or the item does not exist.
    Rejected,
}

/// Points `alias` at an item, and updates the index.
pub fn add(
    db: &mut Database,
    index: &SharedIndex,
    stable_id: &str,
    alias: &str,
    now_ms: i64,
) -> Result<AliasOutcome, DbError> {
    let alias = alias.trim();
    if alias.is_empty() {
        return Ok(AliasOutcome::Rejected);
    }

    if let Some(owner) = owner_of(db.connection(), alias)? {
        return Ok(if owner == stable_id {
            AliasOutcome::AlreadyPresent
        } else {
            AliasOutcome::Taken { by: owner }
        });
    }

    let inserted = db.with_transaction(|tx| {
        tx.execute(
            "INSERT INTO aliases (library_item_id, alias, created_at)
             SELECT id, ?2, ?3 FROM library_items WHERE stable_id = ?1",
            params![stable_id, alias, now_ms],
        )
    })?;

    if inserted == 0 {
        return Ok(AliasOutcome::Rejected);
    }

    reindex_item(index, db.connection(), stable_id)?;

    Ok(AliasOutcome::Added)
}

/// Drops an alias wherever it points, and updates the index. Reports whether there was one.
pub fn remove(db: &mut Database, index: &SharedIndex, alias: &str) -> Result<bool, DbError> {
    let Some(owner) = owner_of(db.connection(), alias.trim())? else {
        return Ok(false);
    };

    db.with_transaction(|tx| {
        tx.execute(
            "DELETE FROM aliases WHERE alias = ?1",
            params![alias.trim()],
        )
    })?;

    reindex_item(index, db.connection(), &owner)?;

    Ok(true)
}

/// Every alias for one item, as the user typed them.
pub fn list(conn: &Connection, stable_id: &str) -> Result<Vec<String>, DbError> {
    let mut statement = conn.prepare(
        "SELECT a.alias
         FROM aliases a
         JOIN library_items i ON i.id = a.library_item_id
         WHERE i.stable_id = ?1
         ORDER BY a.alias",
    )?;

    let rows = statement.query_map(params![stable_id], |row| row.get::<_, String>(0))?;

    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(DbError::from)
}

/// Which item an alias points at, if any. Case-insensitive, because the stored column is.
fn owner_of(conn: &Connection, alias: &str) -> Result<Option<String>, DbError> {
    let mut statement = conn.prepare(
        "SELECT i.stable_id
         FROM aliases a
         JOIN library_items i ON i.id = a.library_item_id
         WHERE a.alias = ?1",
    )?;

    let mut rows = statement.query(params![alias])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::search::matching::Query;
    use crate::search::tests::{database_with, game};
    use crate::search::{SearchIndex, rank, read, shared};

    const NOW: i64 = 1_704_067_200_000;

    fn indexed(db: &Database) -> SharedIndex {
        shared(SearchIndex::build(db.connection()).expect("index should build"))
    }

    #[test]
    fn an_alias_is_stored_and_read_back_as_typed() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        assert_eq!(
            add(&mut db, &index, "steam:730", " CS ", NOW).expect("should add"),
            AliasOutcome::Added
        );

        assert_eq!(
            list(db.connection(), "steam:730").expect("should list"),
            ["CS"]
        );
    }

    #[test]
    fn adding_the_same_alias_twice_changes_nothing() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        add(&mut db, &index, "steam:730", "cs", NOW).expect("should add");

        assert_eq!(
            add(&mut db, &index, "steam:730", "CS", NOW).expect("should not fail"),
            AliasOutcome::AlreadyPresent,
            "aliases are matched case-insensitively, so this is the same alias"
        );
        assert_eq!(
            list(db.connection(), "steam:730")
                .expect("should list")
                .len(),
            1
        );
    }

    #[test]
    fn an_alias_another_item_owns_is_refused() {
        let mut db = database_with(&[
            game("steam:730", "Counter-Strike 2"),
            game("steam:570", "Dota 2"),
        ]);
        let index = indexed(&db);

        add(&mut db, &index, "steam:730", "cs", NOW).expect("should add");

        assert_eq!(
            add(&mut db, &index, "steam:570", "cs", NOW).expect("should not fail"),
            AliasOutcome::Taken {
                by: "steam:730".to_owned()
            }
        );
    }

    #[test]
    fn an_empty_alias_and_an_unknown_item_are_both_refused() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        assert_eq!(
            add(&mut db, &index, "steam:730", "   ", NOW).expect("should not fail"),
            AliasOutcome::Rejected
        );
        assert_eq!(
            add(&mut db, &index, "steam:999", "cs", NOW).expect("should not fail"),
            AliasOutcome::Rejected
        );
    }

    #[test]
    fn removing_an_alias_takes_it_out_of_the_index_too() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        add(&mut db, &index, "steam:730", "cs", NOW).expect("should add");
        assert!(remove(&mut db, &index, "CS").expect("should remove"));

        assert!(
            read(&index)
                .get("steam:730")
                .expect("entry")
                .aliases
                .is_empty()
        );
        assert!(!remove(&mut db, &index, "cs").expect("should not fail"));
    }

    #[test]
    fn an_alias_beats_a_better_name_match_elsewhere() {
        let mut db = database_with(&[
            game("steam:730", "Counter-Strike 2"),
            game("steam:1", "CS Source Dedicated Server"),
        ]);
        let index = indexed(&db);

        let query = Query::new("cs").expect("query should parse");

        // Without an alias, the item whose name starts with "cs" wins, and should.
        assert_eq!(
            rank::search(&read(&index), &query, NOW, 5)[0].entry.id,
            "steam:1"
        );

        add(&mut db, &index, "steam:730", "cs", NOW).expect("should add");

        assert_eq!(
            rank::search(&read(&index), &query, NOW, 5)[0].entry.id,
            "steam:730",
            "an alias is the user saying what they will type"
        );
    }
}
