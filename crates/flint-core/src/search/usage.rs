//! Launch history: what gets recorded, and how it fades.
//!
//! Every launch is stored as its own event rather than as a running count. The decay curve in
//! [`UsageStats`] is a product decision that will be retuned, and retuning it against a counter
//! would mean having thrown away the data the new curve needs.
//!
//! Ranking never reads this table. Stats are folded into the index once at startup and kept
//! current by [`record_launch`], so a keystroke costs no I/O at all.

use std::collections::HashMap;

use rusqlite::{Connection, params};

use super::rank::UsageStats;
use super::{SharedIndex, write};
use crate::db::{Database, DbError};

/// Records one launch, in the database and in the index.
///
/// Both or neither: the index update happens after the write commits, so a failed write leaves
/// a ranking that matches what is on disk. Reports whether the item existed.
pub fn record_launch(
    db: &mut Database,
    index: &SharedIndex,
    stable_id: &str,
    now_ms: i64,
) -> Result<bool, DbError> {
    let inserted = db.with_transaction(|tx| {
        tx.execute(
            "INSERT INTO usage_events (library_item_id, launched_at)
             SELECT id, ?2 FROM library_items WHERE stable_id = ?1",
            params![stable_id, now_ms],
        )
    })?;

    if inserted == 0 {
        return Ok(false);
    }

    // Incremental by construction: one launch is one addition to the entry's weight, never a
    // reread of its history.
    let mut index = write(index);
    if let Some(entry) = index.get(stable_id) {
        let mut entry = entry.clone();
        entry.usage = entry.usage.with_launch(now_ms);
        index.insert(entry);
    }

    Ok(true)
}

/// Folds every recorded launch into per-item stats, keyed by stable id.
///
/// Read once, when the index is built. An item with no history is absent rather than zero,
/// which is the same thing to every caller and one less row to carry.
pub fn load(conn: &Connection) -> Result<HashMap<String, UsageStats>, DbError> {
    let mut statement = conn.prepare(
        "SELECT i.stable_id, e.launched_at
         FROM usage_events e
         JOIN library_items i ON i.id = e.library_item_id",
    )?;

    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;

    let mut stats: HashMap<String, UsageStats> = HashMap::new();
    for row in rows {
        let (stable_id, launched_at) = row?;
        let entry = stats.entry(stable_id).or_default();
        *entry = entry.with_launch(launched_at);
    }

    Ok(stats)
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;
    use crate::search::matching::Query;
    use crate::search::tests::{database_with, game};
    use crate::search::{SearchIndex, rank, read, shared};

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    const NOW: i64 = 1_704_067_200_000 + 400 * DAY_MS;

    fn indexed(db: &Database) -> SharedIndex {
        shared(SearchIndex::build(db.connection()).expect("index should build"))
    }

    #[test]
    fn a_launch_reaches_the_index_without_reading_it_back() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        assert!(
            record_launch(&mut db, &index, "steam:730", NOW).expect("recording should work"),
            "the item exists, so the launch should be recorded"
        );

        let usage = read(&index).get("steam:730").expect("entry").usage;
        assert!((usage.launches(NOW) - 1.0).abs() < 0.001);
        assert_eq!(usage.last_launched_ms, Some(NOW));
    }

    #[test]
    fn launching_something_the_library_does_not_have_records_nothing() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        assert!(!record_launch(&mut db, &index, "steam:999", NOW).expect("should not fail"));
        assert!(load(db.connection()).expect("should load").is_empty());
    }

    #[test]
    fn history_is_folded_into_the_index_when_it_is_built() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        for day in 0..5 {
            record_launch(&mut db, &index, "steam:730", NOW - day * DAY_MS)
                .expect("recording should work");
        }

        // A fresh index, as though the core had restarted, must agree with the live one.
        let rebuilt = indexed(&db);

        let live = read(&index).get("steam:730").expect("entry").usage;
        let restarted = read(&rebuilt).get("steam:730").expect("entry").usage;

        assert!((live.launches(NOW) - restarted.launches(NOW)).abs() < 0.001);
        assert_eq!(restarted.last_launched_ms, Some(NOW));
    }

    #[test]
    fn every_recorded_launch_is_kept_rather_than_counted() {
        let mut db = database_with(&[game("steam:730", "Counter-Strike 2")]);
        let index = indexed(&db);

        for day in 0..3 {
            record_launch(&mut db, &index, "steam:730", NOW - day * DAY_MS)
                .expect("recording should work");
        }

        let events: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))
            .expect("count should read");

        assert_eq!(events, 3, "the decay curve is retuned against raw events");
    }

    #[test]
    fn launching_something_lifts_it_in_the_results() {
        let mut db = database_with(&[
            game("steam:1", "Space Game A"),
            game("steam:2", "Space Game B"),
        ]);
        let index = indexed(&db);

        let query = Query::new("space game").expect("query should parse");

        // Identical match quality, so the order is the tie-break until history says otherwise.
        assert_eq!(
            rank::search(&read(&index), &query, NOW, 2)[0].entry.id,
            "steam:1"
        );

        for day in 0..4 {
            record_launch(&mut db, &index, "steam:2", NOW - day * DAY_MS)
                .expect("recording should work");
        }

        assert_eq!(
            rank::search(&read(&index), &query, NOW, 2)[0].entry.id,
            "steam:2"
        );
    }

    #[test]
    fn a_stale_favourite_falls_behind_a_current_one() {
        let mut db = database_with(&[
            game("steam:1", "Space Game A"),
            game("steam:2", "Space Game B"),
        ]);
        let index = indexed(&db);

        // Twenty launches, four months ago, against three from this week. Decay is what keeps
        // last season's game from owning the palette forever.
        for day in 0..20 {
            record_launch(&mut db, &index, "steam:2", NOW - (120 + day) * DAY_MS)
                .expect("recording should work");
        }
        for day in 0..3 {
            record_launch(&mut db, &index, "steam:1", NOW - day * DAY_MS)
                .expect("recording should work");
        }

        let query = Query::new("space game").expect("query should parse");
        assert_eq!(
            rank::search(&read(&index), &query, NOW, 2)[0].entry.id,
            "steam:1"
        );
    }
}
