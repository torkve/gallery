//! Snapshotting the live `photo.db` into a private temporary copy.
//!
//! The given database is only ever opened with `mode=ro` (never read-write, so SQLite can
//! never roll back a hot journal in it) and only for the duration of the copy. The copy is
//! then opened with `mode=ro&immutable=1`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::backup::StepResult;
use rusqlite::{Connection, OpenFlags};

use crate::error::Error;

/// How the snapshot copy is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotMethod {
    /// SQLite's online backup API from a read-only connection: consistent even while
    /// Shotwell runs. Each step copies 256 pages under a shared lock and releases it, so
    /// Shotwell (which sets no busy timeout) is never blocked for long — but a Shotwell
    /// commit that coincides with a step still gets `SQLITE_BUSY`, which Shotwell 0.30
    /// treats as fatal, so prefer running the import while Shotwell is closed. If Shotwell
    /// writes meanwhile, SQLite restarts the copy; after five minutes without completing
    /// the read fails with [`crate::Error::Busy`].
    #[default]
    Backup,
    /// A plain file copy. Only valid for a quiescent database (Shotwell not running); the
    /// copy is refused if a `-journal`/`-wal` file exists or the file changes while copied.
    CopyQuiescentFile,
}

/// A temporary copy of the database, deleted on drop.
#[derive(Debug)]
pub(crate) struct Snapshot {
    path: PathBuf,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        // Best effort: nothing useful can be done if the temp file cannot be removed.
        let _ = fs::remove_file(&self.path);
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut side = self.path.clone().into_os_string();
            side.push(suffix);
            let _ = fs::remove_file(PathBuf::from(side));
        }
    }
}

impl Snapshot {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pages copied per backup step (1 MiB with Shotwell's default 4 KiB pages).
const BACKUP_PAGES: i32 = 256;
/// Overall limit for a backup that keeps being restarted or blocked.
const BACKUP_DEADLINE: Duration = Duration::from_secs(300);

fn create_temp_file(dir: &Path) -> Result<Snapshot, Error> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut last_err = None;
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "shotwell-import-{}-{nanos}-{n}.db",
            std::process::id()
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(_) => return Ok(Snapshot { path }),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(err),
            Err(err) => return Err(Error::io(path)(err)),
        }
    }
    Err(Error::io(dir)(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no unique temp file name",
        )
    })))
}

/// `file://` URI for `path` with the given query, percent-encoding everything except
/// unreserved characters and `/`.
fn sqlite_uri(path: &Path, query: &str) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = windows_uri_path(&path.to_string_lossy()).into_bytes();
    encode_uri(&bytes, query)
}

/// The URI path of an absolute Windows path: `\` becomes `/`, and a drive path gets a
/// leading `/` (`C:\a\b.db` → `/C:/a/b.db`), so that `file://` is followed by an empty
/// authority, which SQLite requires; SQLite drops the `/` before `X:` itself.
#[cfg_attr(unix, allow(dead_code))]
fn windows_uri_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    }
}

/// `file://` + percent-encoded `path` (unreserved characters and `/` kept) + `?query`.
/// SQLite decodes the escapes before it looks at the path, so a drive's `%3A` is `:`.
fn encode_uri(path: &[u8], query: &str) -> String {
    let mut uri = String::from("file://");
    for &b in path {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri.push('?');
    uri.push_str(query);
    uri
}

fn absolute(path: &Path) -> Result<PathBuf, Error> {
    std::path::absolute(path).map_err(Error::io(path))
}

/// Copies `source` into a new temporary file in `temp_dir`.
pub(crate) fn make_snapshot(
    source: &Path,
    temp_dir: &Path,
    method: SnapshotMethod,
) -> Result<Snapshot, Error> {
    let source = absolute(source)?;
    let meta = fs::metadata(&source).map_err(Error::io(&source))?;
    if !meta.is_file() {
        return Err(Error::Io {
            path: source,
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
        });
    }
    let snapshot = create_temp_file(&absolute(temp_dir)?)?;
    match method {
        SnapshotMethod::Backup => backup_copy(&source, snapshot.path())?,
        SnapshotMethod::CopyQuiescentFile => plain_copy(&source, &meta, snapshot.path())?,
    }
    Ok(snapshot)
}

fn backup_copy(source: &Path, dest: &Path) -> Result<(), Error> {
    let src = Connection::open_with_flags(
        sqlite_uri(source, "mode=ro"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(Error::sqlite("opening the source database read-only"))?;
    // We wait for Shotwell, never the other way round.
    src.busy_timeout(Duration::from_secs(5))
        .map_err(Error::sqlite("configuring the source connection"))?;
    let mut dst = Connection::open_with_flags(
        dest,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(Error::sqlite("opening the snapshot file"))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)
            .map_err(Error::sqlite("starting the backup"))?;
        // Each step holds the source's shared lock only while it copies BACKUP_PAGES pages.
        // A write by another connection makes SQLite restart the copy; give up after
        // BACKUP_DEADLINE instead of looping forever.
        let started = Instant::now();
        loop {
            match backup
                .step(BACKUP_PAGES)
                .map_err(Error::sqlite("copying the database"))?
            {
                StepResult::Done => break,
                _ if started.elapsed() > BACKUP_DEADLINE => {
                    return Err(Error::Busy {
                        path: source.to_owned(),
                        waited: started.elapsed(),
                    });
                }
                StepResult::More => {}
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }
    drop(src);
    // A copy of a WAL-mode database would still say WAL; immutable readers want a plain file.
    dst.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
        .map_err(Error::sqlite(
            "switching the snapshot to rollback-journal mode",
        ))?;
    dst.close()
        .map_err(|(_, e)| Error::sqlite("closing the snapshot")(e))?;
    Ok(())
}

fn side_file(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn plain_copy(source: &Path, before: &fs::Metadata, dest: &Path) -> Result<(), Error> {
    let check_sides = || -> Result<(), Error> {
        for suffix in ["-journal", "-wal"] {
            let side = side_file(source, suffix);
            if side.exists() {
                return Err(Error::NotQuiescent {
                    path: source.to_owned(),
                    reason: format!("{} exists", side.display()),
                });
            }
        }
        Ok(())
    };
    check_sides()?;
    // Not fs::copy: it would copy the source's permission bits over the 0600 snapshot.
    let mut input = fs::File::open(source).map_err(Error::io(source))?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(dest)
        .map_err(Error::io(dest))?;
    std::io::copy(&mut input, &mut output).map_err(Error::io(dest))?;
    drop(output);
    check_sides()?;
    let after = fs::metadata(source).map_err(Error::io(source))?;
    if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
        return Err(Error::NotQuiescent {
            path: source.to_owned(),
            reason: "the file changed while it was copied".to_owned(),
        });
    }
    Ok(())
}

/// Opens the snapshot immutable and read-only and checks its integrity.
pub(crate) fn open_snapshot(snapshot: &Snapshot) -> Result<Connection, Error> {
    let conn = Connection::open_with_flags(
        sqlite_uri(snapshot.path(), "mode=ro&immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(Error::sqlite("opening the snapshot"))?;
    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(Error::sqlite("checking the snapshot"))?;
    let results: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect())
        .map_err(Error::sqlite("checking the snapshot"))?;
    drop(stmt);
    if results.as_slice() != ["ok"] {
        return Err(Error::Integrity(results.join("; ")));
    }
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn plain_copy_keeps_snapshot_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("shotwell-import-unit-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let src = dir.join("src.db");
        assert!(fs::write(&src, b"data").is_ok());
        assert!(fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).is_ok());
        let meta = fs::metadata(&src);
        let snap = create_temp_file(&dir);
        assert!(meta.is_ok() && snap.is_ok());
        if let (Ok(meta), Ok(snap)) = (meta, snap) {
            assert!(plain_copy(&src, &meta, snap.path()).is_ok());
            let mode = fs::metadata(snap.path()).map(|m| m.permissions().mode() & 0o777);
            assert_eq!(mode.ok(), Some(0o600));
            assert_eq!(fs::read(snap.path()).ok().as_deref(), Some(&b"data"[..]));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uri_encoding() {
        assert_eq!(
            sqlite_uri(Path::new("/a b/ф?#%.db"), "mode=ro"),
            "file:///a%20b/%D1%84%3F%23%25.db?mode=ro"
        );
    }

    #[test]
    fn windows_paths_get_an_empty_authority() {
        let uri = |p: &str| encode_uri(windows_uri_path(p).as_bytes(), "mode=ro");
        assert_eq!(
            uri(r"C:\photos\photo.db"),
            "file:///C%3A/photos/photo.db?mode=ro"
        );
        assert_eq!(
            uri(r"d:\My Pictures\a#b.db"),
            "file:///d%3A/My%20Pictures/a%23b.db?mode=ro"
        );
    }
}
