//! Opening connections with the pragmas of DESIGN.md §4.1.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::Result;

/// How a connection will be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The single writer connection (creates the file, switches it to WAL).
    ReadWrite,
    /// A reader: `PRAGMA query_only = ON`.
    QueryOnly,
}

/// Bytes the WAL file is truncated back to after a checkpoint resets it.
pub const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// Opens `path` and applies the per-connection pragmas:
/// `journal_mode = WAL` and `journal_size_limit` (writer), `synchronous = NORMAL`,
/// `foreign_keys = ON`, `busy_timeout`, `temp_store = MEMORY`, and `query_only = ON`
/// for readers.
pub fn open_connection(path: &Path, access: Access, busy_timeout: Duration) -> Result<Connection> {
    let flags = match access {
        Access::ReadWrite => {
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
        }
        Access::QueryOnly => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    };
    let conn = Connection::open_with_flags(path, flags)?;
    apply_pragmas(&conn, access, busy_timeout)?;
    Ok(conn)
}

/// Applies the pragmas of [`open_connection`] to an already open connection (also
/// used for in-memory test databases, where WAL is not available and is skipped).
pub fn apply_pragmas(conn: &Connection, access: Access, busy_timeout: Duration) -> Result<()> {
    conn.busy_timeout(busy_timeout)?;
    if access == Access::ReadWrite {
        // Returns the resulting mode; in-memory databases stay "memory".
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        let _limit: i64 = conn.query_row(
            &format!("PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT}"),
            [],
            |r| r.get(0),
        )?;
    }
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    if access == Access::QueryOnly {
        conn.execute_batch("PRAGMA query_only = ON;")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pragmas_are_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let w = open_connection(&path, Access::ReadWrite, Duration::from_secs(5)).unwrap();
        let mode: String = w
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = w
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        let sync: i64 = w.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 1, "NORMAL");
        w.execute_batch("CREATE TABLE t (x INTEGER) STRICT")
            .unwrap();

        let r = open_connection(&path, Access::QueryOnly, Duration::from_secs(5)).unwrap();
        let q: i64 = r.query_row("PRAGMA query_only", [], |r| r.get(0)).unwrap();
        assert_eq!(q, 1);
        assert!(r.execute("INSERT INTO t VALUES (1)", []).is_err());
        let timeout: i64 = r
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }
}
