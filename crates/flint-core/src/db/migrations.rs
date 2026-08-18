//! Schema migrations.
//!
//! Migrations are append-only: once a version ships it is never edited, because a user's
//! database may already have applied it. Correcting a mistake means adding a new migration.
//!
//! `PRAGMA user_version` tracks progress. It lives in the database header and participates in
//! transactions, so a migration and its version bump commit together or not at all (spec §14.2).

use rusqlite::Connection;
use tracing::info;

use super::DbError;

/// One forward schema change.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// Strictly increasing, starting at 1.
    pub version: i64,
    /// Short description, used in logs and error messages.
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, in order. Append only.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        sql: include_str!("migrations/0001_initial_schema.sql"),
    },
    Migration {
        version: 2,
        name: "library_launch_shape",
        sql: include_str!("migrations/0002_library_launch_shape.sql"),
    },
];

/// Reads the schema version recorded in the database.
pub fn schema_version(conn: &Connection) -> Result<i64, DbError> {
    let version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(version)
}

/// Applies every migration newer than the database's current version.
///
/// Returns how many ran. Safe to call on every startup.
pub fn apply(conn: &mut Connection, migrations: &[Migration]) -> Result<usize, DbError> {
    check_ordering(migrations)?;

    let current = schema_version(conn)?;
    let latest = migrations.last().map_or(0, |migration| migration.version);

    if current > latest {
        // A downgrade installed over a newer build. Refusing is safer than running against a
        // schema this binary does not understand.
        return Err(DbError::SchemaTooNew {
            found: current,
            supported: latest,
        });
    }

    let pending = migrations
        .iter()
        .filter(|migration| migration.version > current);

    let mut applied = 0;
    for migration in pending {
        let tx = conn.transaction()?;

        tx.execute_batch(migration.sql)
            .map_err(|source| DbError::Migration {
                version: migration.version,
                name: migration.name,
                source,
            })?;

        tx.pragma_update(None, "user_version", migration.version)
            .map_err(|source| DbError::Migration {
                version: migration.version,
                name: migration.name,
                source,
            })?;

        tx.commit()?;

        info!(
            version = migration.version,
            name = migration.name,
            "applied migration"
        );
        applied += 1;
    }

    Ok(applied)
}

/// Guards against a merge landing two migrations with the same version, or an out-of-order one.
fn check_ordering(migrations: &[Migration]) -> Result<(), DbError> {
    let mut previous = 0;

    for migration in migrations {
        if migration.version <= previous {
            return Err(DbError::MigrationOrder {
                previous,
                version: migration.version,
            });
        }
        previous = migration.version;
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a panic is the failure signal in tests")]
mod tests {
    use super::*;

    const FIRST: Migration = Migration {
        version: 1,
        name: "create_example",
        sql: "CREATE TABLE example (id INTEGER PRIMARY KEY)",
    };

    const SECOND: Migration = Migration {
        version: 2,
        name: "add_example_label",
        sql: "ALTER TABLE example ADD COLUMN label TEXT",
    };

    fn connection() -> Connection {
        Connection::open_in_memory().expect("in-memory connection should open")
    }

    #[test]
    fn applies_pending_migrations_in_order() {
        let mut conn = connection();

        assert_eq!(apply(&mut conn, &[FIRST, SECOND]).expect("should apply"), 2);
        assert_eq!(schema_version(&conn).expect("version should read"), 2);

        let columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('example')",
                [],
                |row| row.get(0),
            )
            .expect("table should exist");
        assert_eq!(columns, 2);
    }

    #[test]
    fn rerunning_applies_nothing() {
        let mut conn = connection();
        apply(&mut conn, &[FIRST]).expect("first run should apply");

        assert_eq!(apply(&mut conn, &[FIRST]).expect("second run"), 0);
    }

    #[test]
    fn resumes_after_a_partial_upgrade() {
        let mut conn = connection();
        apply(&mut conn, &[FIRST]).expect("first migration should apply");

        // Simulates a build that shipped only migration 1 being upgraded to one shipping both.
        assert_eq!(
            apply(&mut conn, &[FIRST, SECOND]).expect("should resume"),
            1
        );
        assert_eq!(schema_version(&conn).expect("version should read"), 2);
    }

    #[test]
    fn a_failing_migration_does_not_bump_the_version() {
        let mut conn = connection();
        let broken = Migration {
            version: 1,
            name: "broken",
            sql: "CREATE TABLE (",
        };

        assert!(apply(&mut conn, &[broken]).is_err());
        assert_eq!(
            schema_version(&conn).expect("version should read"),
            0,
            "a failed migration must leave the database at its previous version"
        );
    }

    #[test]
    fn rejects_duplicate_versions() {
        let mut conn = connection();
        let duplicate = Migration {
            version: 1,
            name: "duplicate",
            sql: "CREATE TABLE other (id INTEGER PRIMARY KEY)",
        };

        assert!(matches!(
            apply(&mut conn, &[FIRST, duplicate]),
            Err(DbError::MigrationOrder { .. })
        ));
    }

    #[test]
    fn refuses_a_database_from_a_newer_build() {
        let mut conn = connection();
        apply(&mut conn, &[FIRST, SECOND]).expect("should apply both");

        assert!(matches!(
            apply(&mut conn, &[FIRST]),
            Err(DbError::SchemaTooNew {
                found: 2,
                supported: 1
            })
        ));
    }
}
