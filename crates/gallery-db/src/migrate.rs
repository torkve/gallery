//! Namespaced migrations (DESIGN.md §3.1).
//!
//! Each feature crate owns a namespace and ships its files as
//! `crates/<crate>/migrations/<namespace>/NNNN_<name>.sql`, exposed as a
//! [`MigrationSet`] constant. The server applies the sets in a fixed order
//! (`core`, `auth`, `library`, `faces`); a namespace may reference tables of the
//! namespaces before it. Applied migrations are recorded in
//! `schema_migrations(namespace, version, name, checksum, applied_at)`; the checksum
//! (SHA-256 of the SQL) detects a migration file edited after it was applied.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use gallery_types::Timestamp;

use crate::{Error, Result};

/// One migration step.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// Version, starting at 1 and contiguous within a namespace.
    pub version: u32,
    /// Short name (the `NNNN_<name>.sql` part).
    pub name: &'static str,
    /// SQL batch, executed in one transaction.
    pub sql: &'static str,
}

/// The migrations of one namespace.
#[derive(Debug, Clone, Copy)]
pub struct MigrationSet {
    /// Namespace (`core`, `auth`, `library`, `faces`, …).
    pub namespace: &'static str,
    /// Steps in version order.
    pub migrations: &'static [Migration],
}

/// A migration applied by [`migrate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Namespace.
    pub namespace: &'static str,
    /// Version.
    pub version: u32,
    /// Name.
    pub name: &'static str,
}

const BOOTSTRAP: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    namespace  TEXT    NOT NULL,
    version    INTEGER NOT NULL CHECK (version >= 1),
    name       TEXT    NOT NULL,
    checksum   BLOB    NOT NULL CHECK (length(checksum) = 32),
    applied_at INTEGER NOT NULL,
    PRIMARY KEY (namespace, version)
) STRICT;
";

fn checksum(sql: &str) -> [u8; 32] {
    Sha256::digest(sql.as_bytes()).into()
}

fn migration_error(namespace: &str, version: u32, message: impl Into<String>) -> Error {
    Error::Migration {
        namespace: namespace.to_owned(),
        version,
        message: message.into(),
    }
}

fn validate_sets(sets: &[MigrationSet]) -> Result<()> {
    for (i, set) in sets.iter().enumerate() {
        if set.namespace.is_empty() {
            return Err(migration_error("", 0, "empty namespace"));
        }
        if sets[..i].iter().any(|s| s.namespace == set.namespace) {
            return Err(migration_error(
                set.namespace,
                0,
                "namespace registered twice",
            ));
        }
        for (j, m) in set.migrations.iter().enumerate() {
            if m.version as usize != j + 1 {
                return Err(migration_error(
                    set.namespace,
                    m.version,
                    format!("versions must be contiguous from 1; expected {}", j + 1),
                ));
            }
        }
    }
    Ok(())
}

/// Applies every pending migration of `sets`, in order, each in its own
/// `BEGIN IMMEDIATE` transaction, then verifies `PRAGMA foreign_key_check`.
///
/// Fails without applying anything when an applied migration's checksum differs from
/// the build's, or when the database has a namespace or version this build does not
/// know (a newer build wrote it).
pub fn migrate(
    conn: &mut Connection,
    sets: &[MigrationSet],
    now: Timestamp,
) -> Result<Vec<Applied>> {
    validate_sets(sets)?;
    conn.execute_batch(BOOTSTRAP)?;

    // Verify the recorded history of every namespace before changing anything.
    let recorded: Vec<String> = conn
        .prepare("SELECT DISTINCT namespace FROM schema_migrations ORDER BY namespace")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(unknown) = recorded
        .iter()
        .find(|ns| !sets.iter().any(|s| s.namespace == ns.as_str()))
    {
        return Err(migration_error(
            unknown,
            0,
            "namespace applied in the database but unknown to this build (database is newer)",
        ));
    }
    for set in sets {
        let mut stmt = conn.prepare(
            "SELECT version, checksum FROM schema_migrations WHERE namespace = ?1 ORDER BY version",
        )?;
        let rows = stmt
            .query_map([set.namespace], |r| {
                Ok((r.get::<_, u32>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (version, sum) in rows {
            let Some(m) = set.migrations.iter().find(|m| m.version == version) else {
                return Err(migration_error(
                    set.namespace,
                    version,
                    "applied in the database but unknown to this build (database is newer)",
                ));
            };
            if sum != checksum(m.sql) {
                return Err(migration_error(
                    set.namespace,
                    version,
                    "checksum mismatch: the migration file changed after it was applied",
                ));
            }
        }
    }

    let mut applied = Vec::new();
    for set in sets {
        for m in set.migrations {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let done: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM schema_migrations WHERE namespace = ?1 AND version = ?2",
                    params![set.namespace, m.version],
                    |r| r.get(0),
                )
                .optional()?;
            if done.is_some() {
                continue;
            }
            tx.execute_batch(m.sql)
                .map_err(|e| migration_error(set.namespace, m.version, e.to_string()))?;
            tx.execute(
                "INSERT INTO schema_migrations (namespace, version, name, checksum, applied_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![set.namespace, m.version, m.name, &checksum(m.sql)[..], now],
            )?;
            tx.commit()?;
            tracing::info!(
                namespace = set.namespace,
                version = m.version,
                name = m.name,
                "applied migration"
            );
            applied.push(Applied {
                namespace: set.namespace,
                version: m.version,
                name: m.name,
            });
        }
    }

    let violations: i64 =
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    if violations > 0 {
        return Err(migration_error(
            "*",
            0,
            format!("{violations} foreign key violations after migrating"),
        ));
    }
    Ok(applied)
}

/// Highest applied version per namespace, in namespace order.
pub fn applied_versions(conn: &Connection) -> Result<Vec<(String, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT namespace, max(version) FROM schema_migrations GROUP BY namespace ORDER BY namespace",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A1: Migration = Migration {
        version: 1,
        name: "init",
        sql: "CREATE TABLE a (id INTEGER PRIMARY KEY AUTOINCREMENT, x TEXT NOT NULL) STRICT;",
    };
    const A2: Migration = Migration {
        version: 2,
        name: "more",
        sql: "CREATE TABLE a2 (id INTEGER PRIMARY KEY REFERENCES a (id)) STRICT;",
    };
    const BROKEN: Migration = Migration {
        version: 1,
        name: "broken",
        sql: "CREATE TABLE b (x INTEGER) STRICT; THIS IS NOT SQL;",
    };

    fn now() -> Timestamp {
        Timestamp::from_unix_secs(1_700_000_000)
    }

    #[test]
    fn applies_in_order_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        let sets = [MigrationSet {
            namespace: "a",
            migrations: &[A1, A2],
        }];
        let applied = migrate(&mut conn, &sets, now()).unwrap();
        assert_eq!(applied.len(), 2);
        assert!(migrate(&mut conn, &sets, now()).unwrap().is_empty());
        assert_eq!(applied_versions(&conn).unwrap(), vec![("a".to_owned(), 2)]);
    }

    #[test]
    fn upgrades_incrementally() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1],
            }],
            now(),
        )
        .unwrap();
        let applied = migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1, A2],
            }],
            now(),
        )
        .unwrap();
        assert_eq!(
            applied,
            vec![Applied {
                namespace: "a",
                version: 2,
                name: "more"
            }]
        );
    }

    #[test]
    fn detects_edited_migration() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1],
            }],
            now(),
        )
        .unwrap();
        const EDITED: Migration = Migration {
            sql: "CREATE TABLE a (id INTEGER PRIMARY KEY) STRICT;",
            ..A1
        };
        let err = migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[EDITED],
            }],
            now(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[test]
    fn detects_newer_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1, A2],
            }],
            now(),
        )
        .unwrap();
        let err = migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1],
            }],
            now(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn detects_unknown_namespace() {
        let mut conn = Connection::open_in_memory().unwrap();
        let both = [
            MigrationSet {
                namespace: "a",
                migrations: &[A1],
            },
            MigrationSet {
                namespace: "z",
                migrations: &[],
            },
        ];
        migrate(&mut conn, &both, now()).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations VALUES ('z', 1, 'x', zeroblob(32), 0)",
            [],
        )
        .unwrap();
        let err = migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "a",
                migrations: &[A1],
            }],
            now(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn failed_migration_rolls_back() {
        let mut conn = Connection::open_in_memory().unwrap();
        let err = migrate(
            &mut conn,
            &[MigrationSet {
                namespace: "b",
                migrations: &[BROKEN],
            }],
            now(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Migration { version: 1, .. }), "{err}");
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        assert!(applied_versions(&conn).unwrap().is_empty());
    }

    #[test]
    fn rejects_bad_sets() {
        let mut conn = Connection::open_in_memory().unwrap();
        let gap = [MigrationSet {
            namespace: "a",
            migrations: &[A2],
        }];
        assert!(migrate(&mut conn, &gap, now()).is_err());
        let dup = [
            MigrationSet {
                namespace: "a",
                migrations: &[A1],
            },
            MigrationSet {
                namespace: "a",
                migrations: &[],
            },
        ];
        assert!(migrate(&mut conn, &dup, now()).is_err());
    }
}
