//! Opening `gallery.db` from a CLI command next to a running server.
//!
//! CLI commands open the database directly (there is no admin socket; see DESIGN.md
//! §4.1). That is safe for their writes because the server keeps no library, user or
//! session state in memory and SQLite serialises writers. A schema migration is the
//! exception: a newer `gallery` binary would migrate the database under an older
//! running server, which then runs queries against a schema it does not know. So
//! `gallery serve` holds `<data_dir>/server.lock` from before it opens the database,
//! and a CLI command that would migrate takes the same lock through its open — and
//! also refuses while any gallery process holds an ingest instance lock (a `gallery
//! import`, or a server that predates the server lock) — telling the operator what
//! to do.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use gallery_db::rusqlite::{Connection, OpenFlags, OptionalExtension};
use gallery_db::{Db, DbOptions};
use gallery_types::Timestamp;

use crate::config::Config;
use crate::migrations;

/// The staging directory whose instance lock a live gallery process holds, if any:
/// the configured one and the default `<root>/.gallery-staging` of each library root.
pub fn running_instance(config: &Config) -> Option<PathBuf> {
    let mut dirs = vec![crate::ingest_setup::staging_dir(config)];
    dirs.extend(
        config
            .library
            .roots
            .iter()
            .map(|r| r.join(".gallery-staging")),
    );
    for staging in dirs {
        let Ok(entries) = std::fs::read_dir(gallery_library::ingest::space::locks_dir(&staging))
        else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".lock"))
                && gallery_library::ingest::space::instance_alive(&staging, id)
            {
                return Some(staging);
            }
        }
    }
    None
}

/// Migrations of this binary that `db` has not applied yet (`namespace/version`).
/// For a missing database that is all of them: creating it is migration work too (a
/// starting server may be about to create it).
pub fn pending_migrations(db: &Path) -> anyhow::Result<Vec<String>> {
    if !db.exists() {
        return Ok(migrations()
            .iter()
            .flat_map(|set| {
                set.migrations
                    .iter()
                    .map(move |m| format!("{}/{:04}_{}", set.namespace, m.version, m.name))
            })
            .collect());
    }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {} read-only", db.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let applied = if has_table {
        gallery_db::migrate::applied_versions(&conn)?
    } else {
        Vec::new()
    };
    let mut pending = Vec::new();
    for set in migrations() {
        let done = applied
            .iter()
            .find(|(ns, _)| ns == set.namespace)
            .map_or(0, |(_, v)| *v);
        for m in set.migrations.iter().filter(|m| m.version > done) {
            pending.push(format!("{}/{:04}_{}", set.namespace, m.version, m.name));
        }
    }
    Ok(pending)
}

/// File `gallery serve` holds an exclusive lock on for its whole life, taken before
/// it opens (and migrates) the database. A CLI command that has to migrate takes the
/// same lock, so neither can migrate beneath the other.
pub fn server_lock_path(config: &Config) -> PathBuf {
    config.paths.data_dir.join("server.lock")
}

/// The server's lock (see [`server_lock_path`]); released when dropped.
#[derive(Debug)]
pub struct ServerLock {
    _file: std::fs::File,
}

fn try_server_lock(config: &Config) -> anyhow::Result<Option<ServerLock>> {
    let path = server_lock_path(config);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(ServerLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// `gallery serve`: takes the server lock, refusing when another server (or a CLI
/// command migrating the database) holds it.
pub fn lock_server(config: &Config) -> anyhow::Result<ServerLock> {
    match try_server_lock(config)? {
        Some(l) => Ok(l),
        None => bail!(
            "another gallery server (or a CLI command migrating the database) holds {}",
            server_lock_path(config).display()
        ),
    }
}

/// Held by a CLI command from the migration check until its database is open: the
/// server lock when the command migrates, nothing otherwise.
#[must_use = "hold the guard until the database is open"]
#[derive(Debug)]
pub struct MigrationGuard {
    _lock: Option<ServerLock>,
}

/// Refuses when opening the database would migrate it while a gallery process runs.
/// When migrations are pending it takes the server lock (refusing if a server holds
/// it) and checks the instance locks of `gallery import` processes and of servers that
/// predate the server lock; hold the returned guard until the database is open.
pub fn ensure_no_migration_under_server(config: &Config) -> anyhow::Result<MigrationGuard> {
    let pending = pending_migrations(&config.paths.database())?;
    if pending.is_empty() {
        return Ok(MigrationGuard { _lock: None });
    }
    let Some(lock) = try_server_lock(config)? else {
        bail!(
            "{} needs schema migrations this binary brings ({}), but a gallery server is \
             running (it holds {}). Migrating under a running server would change the \
             schema beneath it. Stop the server (e.g. `systemctl stop gallery`) and run \
             this command again, or upgrade the server binary and restart it so that it \
             migrates the database itself.",
            config.paths.database().display(),
            pending.join(", "),
            server_lock_path(config).display()
        );
    };
    if let Some(staging) = running_instance(config) {
        bail!(
            "{} needs schema migrations this binary brings ({}), but a gallery process is \
             running (instance lock in {}). Migrating under a running server would change \
             the schema beneath it. Stop the server (e.g. `systemctl stop gallery`) and run \
             this command again, or upgrade the server binary and restart it so that it \
             migrates the database itself.",
            config.paths.database().display(),
            pending.join(", "),
            staging.display()
        );
    }
    Ok(MigrationGuard { _lock: Some(lock) })
}

/// Opens the database for a CLI command: creates the data directory, refuses to
/// migrate under a running server ([`ensure_no_migration_under_server`]), then opens
/// with `readers` reader connections, applying migrations.
pub fn open_for_cli(config: &Config, now: Timestamp, readers: usize) -> anyhow::Result<Db> {
    std::fs::create_dir_all(&config.paths.data_dir)
        .with_context(|| format!("creating {}", config.paths.data_dir.display()))?;
    let _guard = ensure_no_migration_under_server(config)?;
    let mut options = DbOptions::new(config.paths.database());
    options.readers = readers;
    Db::open(&options, &migrations(), now).context("opening the database")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_migrations_of_a_new_and_a_current_database() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_tests(dir.path());
        assert!(
            pending_migrations(&config.paths.database())
                .unwrap()
                .contains(&"phone_people/0002_credential_lifecycle".to_owned()),
            "a missing database needs every migration"
        );
        let db = open_for_cli(&config, Timestamp::from_unix_secs(1_715_938_200), 1).unwrap();
        drop(db);
        assert!(
            pending_migrations(&config.paths.database())
                .unwrap()
                .is_empty()
        );
        // Forget the last migration of a namespace: it is pending again.
        let conn = Connection::open(config.paths.database()).unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE namespace = 'phone_people' AND version = 2",
            [],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            pending_migrations(&config.paths.database()).unwrap(),
            vec!["phone_people/0002_credential_lifecycle".to_owned()]
        );
        // With no running gallery process the CLI may migrate.
        drop(ensure_no_migration_under_server(&config).unwrap());
    }

    #[test]
    fn migrating_under_a_running_instance_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_tests(dir.path());
        drop(open_for_cli(&config, Timestamp::from_unix_secs(1_715_938_200), 1).unwrap());
        let conn = Connection::open(config.paths.database()).unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE namespace = 'phone_people' AND version = 2",
            [],
        )
        .unwrap();
        drop(conn);
        // A live instance lock, as the server holds one.
        let staging = crate::ingest_setup::staging_dir(&config);
        let locks = gallery_library::ingest::space::locks_dir(&staging);
        std::fs::create_dir_all(&locks).unwrap();
        let lock = std::fs::File::create(locks.join("abcdef.lock")).unwrap();
        lock.lock().unwrap();
        let err = ensure_no_migration_under_server(&config).unwrap_err();
        assert!(err.to_string().contains("Stop the server"), "{err}");
        drop(lock);
        drop(ensure_no_migration_under_server(&config).unwrap());
        // A server of this version holds the server lock from before it migrates.
        let server = lock_server(&config).unwrap();
        let err = ensure_no_migration_under_server(&config).unwrap_err();
        assert!(err.to_string().contains("server.lock"), "{err}");
        assert!(lock_server(&config).is_err(), "one server at a time");
        drop(server);
        let guard = ensure_no_migration_under_server(&config).unwrap();
        assert!(
            lock_server(&config).is_err(),
            "a migrating CLI blocks a server start"
        );
        drop(guard);
    }
}
