//! Durable local state.
//!
//! SQLite holds everything structured that must survive a restart (spec §14). Two properties
//! from §14.2 drive the design here: migrations must be safe to re-run and to interrupt, and
//! writes must be transactional so a crash mid-update cannot leave a half-applied change.
//!
//! Secrets never live here — they belong in Windows credential storage (spec §14, §11.6).

mod migrations;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, Transaction};
use tracing::{debug, info};

pub use migrations::{MIGRATIONS, Migration};

/// The one database, shared by every subsystem that needs it.
///
/// A plain mutex rather than a connection pool or a writer actor: SQLite serializes writes
/// anyway, the work behind the lock is short, and one shared connection is the simplest thing
/// that is actually correct.
///
/// **Never hold the guard across an `.await`.** Every caller does its database work inside a
/// `spawn_blocking` closure, which keeps that rule easy to follow and keeps blocking I/O off
/// the runtime's worker threads.
pub type SharedDatabase = Arc<Mutex<Database>>;

#[must_use]
pub fn shared(database: Database) -> SharedDatabase {
    Arc::new(Mutex::new(database))
}

/// Takes the database lock, recovering from poisoning.
///
/// A poisoned lock means a thread panicked while holding it. Every write goes through
/// [`Database::with_transaction`], so a panic mid-write rolled back rather than leaving a
/// half-applied change — the connection is still sound, and refusing to use it afterwards would
/// turn one subsystem's bug into a dead product (spec §35.11).
pub fn lock(database: &SharedDatabase) -> MutexGuard<'_, Database> {
    database
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("failed to open the database at {path}")]
    Open {
        path: String,
        #[source]
        source: rusqlite::Error,
    },

    #[error("failed to configure the database connection")]
    Configure(#[source] rusqlite::Error),

    #[error("migration {version} ({name}) failed")]
    Migration {
        version: i64,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error("migrations are not strictly increasing: version {version} appears after {previous}")]
    MigrationOrder { previous: i64, version: i64 },

    #[error(
        "the database is at schema version {found}, which is newer than this build supports ({supported})"
    )]
    SchemaTooNew { found: i64, supported: i64 },

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// An open connection to the Flint database, already migrated to the current schema.
#[derive(Debug)]
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens the database file, creating it if needed, and applies pending migrations.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let conn = Connection::open(path).map_err(|source| DbError::Open {
            path: path.display().to_string(),
            source,
        })?;

        Self::from_connection(conn)
    }

    /// An ephemeral database. Used by tests so they never touch a real profile.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory().map_err(|source| DbError::Open {
            path: ":memory:".to_owned(),
            source,
        })?;

        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> Result<Self, DbError> {
        configure(&conn)?;

        let applied = migrations::apply(&mut conn, MIGRATIONS)?;
        if applied > 0 {
            info!(
                applied,
                version = migrations::schema_version(&conn)?,
                "database migrated"
            );
        }

        Ok(Self { conn })
    }

    /// The schema version currently stored in the database file.
    pub fn schema_version(&self) -> Result<i64, DbError> {
        migrations::schema_version(&self.conn)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Runs `body` inside a transaction, committing on success.
    ///
    /// Returning an error rolls the whole thing back, which is the point: callers get
    /// all-or-nothing writes without hand-rolling the commit path each time.
    pub fn with_transaction<T>(
        &mut self,
        body: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, DbError> {
        let tx = self.conn.transaction()?;
        let value = body(&tx)?;
        tx.commit()?;
        Ok(value)
    }
}

/// Connection settings that have to be applied before anything else touches the database.
fn configure(conn: &Connection) -> Result<(), DbError> {
    // WAL lets the UI read while a background scan writes, which matters because discovery
    // runs continuously behind the palette (spec §5.3).
    let journal_mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(DbError::Configure)?;
    debug!(%journal_mode, "database journal mode set");

    // NORMAL is durable enough under WAL and avoids an fsync per commit.
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(DbError::Configure)?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(DbError::Configure)?;
    // Background writers should wait briefly rather than fail instantly on a busy database.
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(DbError::Configure)?;

    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    #[test]
    fn opening_applies_every_migration() {
        let db = Database::open_in_memory().expect("in-memory database should open");
        let expected = MIGRATIONS.last().map_or(0, |migration| migration.version);

        assert_eq!(db.schema_version().expect("version should read"), expected);
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let db = Database::open_in_memory().expect("database should open");
        let enabled: i64 = db
            .connection()
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .expect("pragma should read");

        assert_eq!(enabled, 1);
    }

    #[test]
    fn a_failed_transaction_leaves_no_trace() {
        let mut db = Database::open_in_memory().expect("database should open");
        db.connection()
            .execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, value TEXT NOT NULL)")
            .expect("setup should succeed");

        let result = db.with_transaction(|tx| {
            tx.execute("INSERT INTO t (value) VALUES ('first')", [])?;
            // Violates NOT NULL, so the whole transaction must roll back.
            tx.execute("INSERT INTO t (value) VALUES (NULL)", [])?;
            Ok(())
        });

        assert!(result.is_err(), "expected the second insert to fail");

        let rows: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
            .expect("count should read");
        assert_eq!(rows, 0, "the successful insert should have rolled back too");
    }

    #[test]
    fn reopening_an_up_to_date_database_applies_nothing() {
        let dir = std::env::temp_dir().join(format!("flint-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir should be creatable");
        let path = dir.join("reopen.db");

        let first = Database::open(&path).expect("first open should succeed");
        let version = first.schema_version().expect("version should read");
        drop(first);

        let second = Database::open(&path).expect("reopen should succeed");
        assert_eq!(
            second.schema_version().expect("version should read"),
            version
        );
        drop(second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn insert_item(conn: &Connection, stable_id: &str) -> i64 {
        conn.execute(
            "INSERT INTO library_items
                 (stable_id, source, kind, display_name, launch_target, discovered_at, last_seen_at)
             VALUES (?1, 'manual', 'game', 'Example', 'C:\\example.exe', 0, 0)",
            [stable_id],
        )
        .expect("insert should succeed");

        conn.last_insert_rowid()
    }

    #[test]
    fn the_initial_schema_creates_every_table() {
        let db = Database::open_in_memory().expect("database should open");
        let conn = db.connection();

        let mut statement = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .expect("query should prepare");

        let tables: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .expect("query should run")
            .collect::<rusqlite::Result<_>>()
            .expect("rows should read");

        assert_eq!(
            tables,
            [
                "aliases",
                "library_item_overrides",
                "library_items",
                "settings",
                "usage_events",
            ]
        );
    }

    #[test]
    fn deleting_a_library_item_removes_its_dependent_rows() {
        let db = Database::open_in_memory().expect("database should open");
        let conn = db.connection();
        let id = insert_item(conn, "manual:example");

        conn.execute(
            "INSERT INTO library_item_overrides (library_item_id, favorite, updated_at)
             VALUES (?1, 1, 0)",
            [id],
        )
        .expect("override should insert");
        conn.execute(
            "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'ex', 0)",
            [id],
        )
        .expect("alias should insert");
        conn.execute(
            "INSERT INTO usage_events (library_item_id, launched_at) VALUES (?1, 0)",
            [id],
        )
        .expect("usage event should insert");

        conn.execute("DELETE FROM library_items WHERE id = ?1", [id])
            .expect("delete should succeed");

        for table in ["library_item_overrides", "aliases", "usage_events"] {
            let remaining: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count should read");
            assert_eq!(
                remaining, 0,
                "{table} kept a row after its item was deleted"
            );
        }
    }

    #[test]
    fn aliases_are_unique_regardless_of_case() {
        let db = Database::open_in_memory().expect("database should open");
        let conn = db.connection();
        let id = insert_item(conn, "manual:valorant");

        conn.execute(
            "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'valo', 0)",
            [id],
        )
        .expect("first alias should insert");

        let duplicate = conn.execute(
            "INSERT INTO aliases (library_item_id, alias, created_at) VALUES (?1, 'VALO', 0)",
            [id],
        );

        assert!(
            duplicate.is_err(),
            "'VALO' should collide with the existing 'valo'"
        );
    }

    #[test]
    fn an_unknown_item_kind_is_rejected() {
        let db = Database::open_in_memory().expect("database should open");

        let result = db.connection().execute(
            "INSERT INTO library_items
                 (stable_id, source, kind, display_name, launch_target, discovered_at, last_seen_at)
             VALUES ('manual:odd', 'manual', 'spaceship', 'Odd', 'C:\\odd.exe', 0, 0)",
            [],
        );

        assert!(
            result.is_err(),
            "the kind CHECK constraint should reject it"
        );
    }
}
