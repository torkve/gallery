//! Online backups (DESIGN.md §4.1 "backups are first-class").
//!
//! * [`Db::backup`] copies the live database with the SQLite backup API on a dedicated
//!   thread and its own connection, which holds one read transaction for the whole
//!   copy: the snapshot is consistent and is never restarted by concurrent writes
//!   (WAL readers do not block the writer). The copy is converted to a self-contained
//!   rollback-journal file, checked with `PRAGMA integrity_check`, synced, and only
//!   then given its final name `gallery-YYYYMMDDTHHMMSSmmmZ.db` (mode 0600, never
//!   overwriting). A copy that fails the check is kept as `….db.corrupt` for
//!   inspection and is never counted as a backup.
//! * [`prune_backups`] applies retention by the timestamp in the file names.
//! * [`BackupJob`] + [`schedule_backup_job`] (or [`schedule_backups`]) are the
//!   scheduler hook: a job that takes a snapshot, prunes, and re-enqueues itself for
//!   the next local [`DailyAt`] time or the next interval.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use gallery_types::Timestamp;

use crate::connection::{Access, open_connection};
use crate::jobs::{self, JobContext, JobError, JobHandler, NewJob};
use crate::{Db, Error, Result};

/// Pages copied per backup step (between cancellation checks).
const PAGES_PER_STEP: i32 = 1024;
/// Pause after a step that found the source busy or locked.
const BUSY_PAUSE: Duration = Duration::from_millis(10);
/// `settings` key of the last successful backup ([`BackupInfo`]).
const LAST_BACKUP_KEY: &str = "backup.last";
const PREFIX: &str = "gallery-";
const SUFFIX: &str = ".db";
const CORRUPT_SUFFIX: &str = ".db.corrupt";
const PARTIAL_SUFFIX: &str = ".db.partial";
/// Temporary files younger than this are never pruned.
pub const PARTIAL_MIN_AGE: Duration = Duration::from_secs(24 * 3600);

/// Outcome of one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    /// The snapshot file (`gallery-<UTC timestamp>.db` in the backup directory), or
    /// the `….db.corrupt` file when the integrity check failed.
    pub path: PathBuf,
    /// Size in bytes.
    pub bytes: u64,
    /// `PRAGMA integrity_check` on the copy returned `ok`.
    pub integrity_ok: bool,
}

/// The last successful backup, as stored in `settings` and shown by `/admin/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupInfo {
    /// When it was taken.
    pub at: Timestamp,
    /// Snapshot file.
    pub path: PathBuf,
    /// Size in bytes.
    pub bytes: u64,
}

/// Sets the flag when the caller's future is dropped, so the copy stops.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Db {
    /// Writes an online snapshot of the database into `dir` using the SQLite backup
    /// API (in steps, so writers are not starved), then runs `PRAGMA integrity_check`
    /// on the copy. The file is written under a temporary name and renamed when
    /// complete.
    ///
    /// Concurrent calls on one [`Db`] run one after the other; the temporary file is
    /// created exclusively, so a concurrent backup from another handle or process
    /// with the same timestamp fails instead of sharing it. Dropping the future
    /// cancels the backup up to the moment the copy is published (the partial file is
    /// removed); a backup published regardless is still recorded. A successful backup
    /// is recorded in `settings` ([`last_backup`]) by the backup thread itself; a
    /// failed integrity check returns `Ok` with `integrity_ok: false`.
    pub async fn backup(&self, dir: &Path, now: Timestamp) -> Result<BackupReport> {
        // Held by the backup thread, so a cancelled backup still blocks the next one
        // until its thread has cleaned up.
        let serial = self.inner.backup_lock.clone().lock_owned().await;
        let db = self.clone();
        let source = self.path().to_owned();
        let dir = dir.to_owned();
        let busy_timeout = self.busy_timeout();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let (otx, orx) = oneshot::channel();
        std::thread::Builder::new()
            .name("gallery-db-backup".into())
            .spawn(move || {
                let result =
                    snapshot(&source, &dir, now, busy_timeout, &cancelled).and_then(|report| {
                        if report.integrity_ok {
                            let info = BackupInfo {
                                at: now,
                                path: report.path.clone(),
                                bytes: report.bytes,
                            };
                            db.write_blocking(move |tx| record_backup(tx, &info, now))?;
                        }
                        Ok(report)
                    });
                drop(serial);
                let _ = otx.send(result);
            })?;
        orx.await.map_err(|_| Error::Panicked)?
    }
}

/// File name of a snapshot taken at `at`: `gallery-YYYYMMDDTHHMMSSmmmZ.db`.
pub fn backup_file_name(at: Timestamp) -> Result<String> {
    let t = at
        .to_offset_date_time()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    if !(0..=9999).contains(&t.year()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "backup time out of range").into());
    }
    Ok(format!(
        "{PREFIX}{:04}{:02}{:02}T{:02}{:02}{:02}{:03}Z{SUFFIX}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    ))
}

/// Parses the timestamp of `gallery-YYYYMMDDTHHMMSSmmmZ<suffix>`.
fn parse_stamp(stamp: &str) -> Option<Timestamp> {
    let b = stamp.as_bytes();
    if b.len() != 19 || b[8] != b'T' || b[18] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let s = stamp.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let year = i32::try_from(num(0..4)?).ok()?;
    let month = time::Month::try_from(u8::try_from(num(4..6)?).ok()?).ok()?;
    let date = time::Date::from_calendar_date(year, month, u8::try_from(num(6..8)?).ok()?).ok()?;
    let clock = time::Time::from_hms_milli(
        u8::try_from(num(9..11)?).ok()?,
        u8::try_from(num(11..13)?).ok()?,
        u8::try_from(num(13..15)?).ok()?,
        u16::try_from(num(15..18)?).ok()?,
    )
    .ok()?;
    Some(Timestamp::from_offset_date_time(
        time::PrimitiveDateTime::new(date, clock).assume_utc(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Backup,
    Corrupt,
    Partial,
}

/// Classifies a file of the backup directory.
fn classify(name: &OsStr) -> Option<(FileKind, Timestamp)> {
    let name = name.to_str()?;
    let (kind, rest) = if let Some(r) = name.strip_prefix('.') {
        // SQLite side files of a temporary copy count as part of it.
        let r = ["-journal", "-wal", "-shm"]
            .iter()
            .find_map(|side| r.strip_suffix(side))
            .unwrap_or(r);
        (FileKind::Partial, r.strip_suffix(PARTIAL_SUFFIX)?)
    } else if let Some(r) = name.strip_suffix(CORRUPT_SUFFIX) {
        (FileKind::Corrupt, r)
    } else {
        (FileKind::Backup, name.strip_suffix(SUFFIX)?)
    };
    let stamp = rest.strip_prefix(PREFIX)?;
    Some((kind, parse_stamp(stamp)?))
}

/// Creates `path` exclusively (fails if it exists) with mode 0600.
fn create_private_file(path: &Path) -> io::Result<()> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // Independent of the umask.
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_DIR_SYNC.with(std::cell::Cell::get) {
        return Err(io::Error::other("injected directory sync failure"));
    }
    fs::File::open(dir)?.sync_all()
}

/// After the backup got its final name: a failure to make that durable is logged, not
/// returned. The copy is published either way, and an error would leave it unrecorded
/// (no `backup.last`, no pruning) while every retry published one more full copy.
fn sync_published_dir(dir: &Path) {
    if let Err(e) = sync_dir(dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "cannot sync the backup directory after publishing");
    }
}

/// Removes `path` and its SQLite side files, ignoring missing ones.
fn remove_db_files(path: &Path) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %Path::new(&p).display(), error = %e, "cannot remove backup file");
        }
    }
}

/// The blocking part of [`Db::backup`].
fn snapshot(
    source: &Path,
    dir: &Path,
    now: Timestamp,
    busy_timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<BackupReport> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let name = backup_file_name(now)?;
    let final_path = dir.join(&name);
    if final_path.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", final_path.display()),
        )
        .into());
    }
    let partial = dir.join(format!(
        ".{}{PARTIAL_SUFFIX}",
        name.strip_suffix(SUFFIX).unwrap_or(&name)
    ));
    // Ours from here on: cleanup below only ever removes a file this call created.
    create_private_file(&partial)?;
    let result = copy_and_check(source, &partial, busy_timeout, cancelled).and_then(|r| {
        // Last point of cancellation: the copy is not published.
        if cancelled.load(Ordering::Relaxed) {
            Err(Error::Interrupted)
        } else {
            Ok(r)
        }
    });
    let integrity = match result {
        Ok(integrity) => integrity,
        Err(e) => {
            remove_db_files(&partial);
            return Err(e);
        }
    };
    let target = if integrity.is_ok() {
        final_path
    } else {
        dir.join(format!(
            "{}{CORRUPT_SUFFIX}",
            name.strip_suffix(SUFFIX).unwrap_or(&name)
        ))
    };
    // Measured before publishing: nothing after `publish` may fail the call.
    let bytes = match fs::metadata(&partial) {
        Ok(m) => m.len(),
        Err(e) => {
            remove_db_files(&partial);
            return Err(e.into());
        }
    };
    if let Err(e) = publish(&partial, &target) {
        remove_db_files(&partial);
        return Err(e.into());
    }
    if integrity.is_err() {
        remove_older_corrupt_copies(dir);
    }
    sync_published_dir(dir);
    if let Err(messages) = &integrity {
        tracing::error!(path = %target.display(), ?messages, "integrity check of the backup copy failed");
    }
    Ok(BackupReport {
        bytes,
        path: target,
        integrity_ok: integrity.is_ok(),
    })
}

/// Deletes every `….db.corrupt` file in `dir` but the newest: one corrupt copy is
/// enough for inspection, and repeated failing attempts must not fill the disk. The
/// newest is kept rather than the copy just written, so two cleanups racing (another handle or
/// process) both keep the same copy instead of deleting each other's.
fn remove_older_corrupt_copies(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let corrupt: Vec<(Timestamp, PathBuf)> = entries
        .flatten()
        .filter_map(|e| match classify(&e.file_name()) {
            Some((FileKind::Corrupt, at)) => Some((at, e.path())),
            _ => None,
        })
        .collect();
    let Some(newest) = corrupt.iter().map(|(at, _)| *at).max() else {
        return;
    };
    for (at, path) in corrupt {
        if at < newest
            && let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), error = %e, "cannot remove corrupt backup copy");
        }
    }
}

/// Gives the finished copy its name without overwriting anything, on any file system:
///
/// 1. `renameat2(RENAME_NOREPLACE)` — atomic, fails if the target exists;
/// 2. where that is unsupported, a hard link plus unlink of the temporary name;
/// 3. where neither works (no hard links, e.g. vfat/exFAT or some network file
///    systems), a plain rename after checking that the name is free
///    ([`publish_by_claim`]); the final name never refers to an incomplete copy.
fn publish(partial: &Path, target: &Path) -> io::Result<()> {
    match rustix::fs::renameat_with(
        rustix::fs::CWD,
        partial,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => return Ok(()),
        Err(rustix::io::Errno::EXIST) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", target.display()),
            ));
        }
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
        }
        Err(e) => return Err(e.into()),
    }
    match fs::hard_link(partial, target) {
        Ok(()) => {
            // Published. A partial name left behind is a second link to the same copy,
            // pruned like any stale partial file.
            if let Err(e) = fs::remove_file(partial) {
                tracing::warn!(path = %partial.display(), error = %e, "cannot remove the temporary name of a published backup");
            }
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(e) => {
            tracing::debug!(error = %e, "no hard links in the backup directory; publishing by rename over a claimed name");
        }
    }
    publish_by_claim(partial, target)
}

/// Step 3 of [`publish`]: the finished copy (complete and synced under its partial
/// name by [`copy_and_check`]) is renamed to `target` when that name is still free.
/// A rename is atomic, so the final name only ever refers to a complete backup: a
/// crash leaves either the partial file (ignored as "newest" and pruned once stale) or
/// the finished one, never a truncated file under a backup name. Without
/// `RENAME_NOREPLACE` the existence check and the rename are two steps; gallery
/// processes serialise them on a lock file ([`PublishLock`]), and anything else that
/// could create a file in the private (0700) directory could delete backups outright
/// anyway.
fn publish_by_claim(partial: &Path, target: &Path) -> io::Result<()> {
    fs::File::open(partial)?.sync_all()?;
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "backup path has no parent"))?;
    // Gallery processes publishing into this directory (the server's job, `gallery
    // backup`) serialise the check and the rename on this lock, so none of them can
    // create the name in between.
    let _lock = PublishLock::acquire(dir)?;
    match fs::symlink_metadata(target) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", target.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::rename(partial, target)?;
    sync_published_dir(dir);
    Ok(())
}

/// Name of the lock file [`publish_by_claim`] serialises on (never a backup name).
const PUBLISH_LOCK: &str = ".publish.lock";

/// An exclusive `flock` on the backup directory's publish lock file, released on drop.
/// Where the file system has no `flock` publishing fails instead of racing.
struct PublishLock(Option<fs::File>);

impl PublishLock {
    fn acquire(dir: &Path) -> io::Result<PublishLock> {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(PUBLISH_LOCK))?;
        match rustix::fs::flock(&f, rustix::fs::FlockOperation::LockExclusive) {
            Ok(()) => Ok(PublishLock(Some(f))),
            // Without the lock the check-then-rename could replace another backup:
            // refuse (a file system with neither `RENAME_NOREPLACE`, hard links nor
            // `flock` cannot hold backups safely).
            Err(e) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the backup directory supports neither no-replace renames, hard links nor locks: {e}"
                ),
            )),
        }
    }
}

impl Drop for PublishLock {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = rustix::fs::flock(&f, rustix::fs::FlockOperation::Unlock);
        }
    }
}

/// Copies `source` into the (existing, empty) file `dest` and checks the copy.
/// `Ok(Err(messages))` means the copy was made but failed `integrity_check`.
fn copy_and_check(
    source: &Path,
    dest: &Path,
    busy_timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<std::result::Result<(), Vec<String>>> {
    let src = open_connection(source, Access::QueryOnly, busy_timeout)?;
    // One read transaction for the whole copy: a consistent snapshot that concurrent
    // writes (on other connections) cannot invalidate, so the backup never restarts.
    src.execute_batch("BEGIN DEFERRED")?;
    let _: i64 = src.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
    let mut dst = Connection::open(dest)?;
    {
        let backup = Backup::new(&src, &mut dst)?;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(Error::Interrupted);
            }
            match backup.step(PAGES_PER_STEP)? {
                StepResult::Done => break,
                StepResult::More => {}
                // Not expected while we hold the read snapshot; retry after a pause.
                _ => std::thread::sleep(BUSY_PAUSE),
            }
        }
    }
    src.execute_batch("COMMIT")?;
    drop(src);

    // The copy carries the source's WAL flag; make it one self-contained file.
    let mode: String = dst.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(io::Error::other(format!("backup copy stayed in journal mode {mode}")).into());
    }
    let messages: Vec<String> = {
        let mut stmt = dst.prepare("PRAGMA integrity_check(20)")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    dst.close().map_err(|(_, e)| e)?;
    fs::File::open(dest)?.sync_all()?;
    if messages.len() == 1 && messages[0] == "ok" {
        Ok(Ok(()))
    } else {
        Ok(Err(messages))
    }
}

/// Deletes snapshots in `dir` older than `retention_days` (always keeping the newest
/// one). Returns the deleted paths.
///
/// Only files named by [`backup_file_name`] are considered; corrupt copies
/// (`….db.corrupt`) and abandoned temporary files older than the retention are
/// deleted too, and never count as "the newest". Temporary files younger than
/// [`PARTIAL_MIN_AGE`] are left alone whatever the retention, since a backup may be
/// writing them.
pub fn prune_backups(dir: &Path, retention_days: u32, now: Timestamp) -> Result<Vec<PathBuf>> {
    let cutoff = now.saturating_sub(Duration::from_secs(u64::from(retention_days) * 86_400));
    let mut files: Vec<(FileKind, Timestamp, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some((kind, at)) = classify(&entry.file_name()) {
            files.push((kind, at, entry.path()));
        }
    }
    let newest = files
        .iter()
        .filter(|(k, _, _)| *k == FileKind::Backup)
        .map(|(_, at, _)| *at)
        .max();
    let partial_cutoff = cutoff.min(now.saturating_sub(PARTIAL_MIN_AGE));
    let mut deleted = Vec::new();
    for (kind, at, path) in files {
        let keep_newest = kind == FileKind::Backup && Some(at) == newest;
        let limit = if kind == FileKind::Partial {
            partial_cutoff
        } else {
            cutoff
        };
        if at < limit && !keep_newest {
            match fs::remove_file(&path) {
                Ok(()) => deleted.push(path),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    deleted.sort();
    Ok(deleted)
}

/// Records `info` as the last backup unless a newer one is already recorded (backups
/// from other handles or processes may finish out of order).
fn record_backup(conn: &Connection, info: &BackupInfo, now: Timestamp) -> Result<()> {
    if last_backup(conn)?.is_some_and(|last| last.at > info.at) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json,
                                         updated_at = excluded.updated_at",
        params![LAST_BACKUP_KEY, serde_json::to_string(info)?, now],
    )?;
    Ok(())
}

/// The last successful backup recorded by [`Db::backup`]. A record that does not
/// parse (e.g. written in another shape) counts as none, with a warning, so it cannot
/// block scheduling, status or the next backup (which replaces it); database errors
/// are returned.
pub fn last_backup(conn: &Connection) -> Result<Option<BackupInfo>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [LAST_BACKUP_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.and_then(|j| match serde_json::from_str(&j) {
        Ok(info) => Some(info),
        Err(e) => {
            tracing::warn!(error = %e, "unreadable last-backup record; ignoring it");
            None
        }
    }))
}

/// Payload of [`BackupJob`] (empty: the handler carries the configuration).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPayload {}

/// Key of the single backup job row.
pub const BACKUP_JOB_KEY: &str = "daily";

/// The zone a [`DailyAt`] time of day is read in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DailyZone {
    /// A fixed offset from UTC.
    Fixed(time::UtcOffset),
    /// An IANA zone: every next run is computed from the wall clock in that zone at
    /// scheduling time, so the run stays at the same local time across
    /// daylight-saving changes.
    Zone(jiff::tz::TimeZone),
}

/// A time of day for the daily backup (`backup.daily_at`) and the zone it is read in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyAt {
    /// Local time of day.
    pub time: time::Time,
    /// Zone of the local time.
    pub zone: DailyZone,
}

impl DailyAt {
    /// Parses `HH:MM` (24-hour clock), the format of `backup.daily_at`, read at a
    /// fixed UTC offset.
    pub fn parse(hh_mm: &str, offset: time::UtcOffset) -> Option<DailyAt> {
        Some(DailyAt {
            time: parse_hh_mm(hh_mm)?,
            zone: DailyZone::Fixed(offset),
        })
    }

    /// Parses `HH:MM` read in the IANA zone `tz` (daylight-saving aware).
    pub fn parse_in(hh_mm: &str, tz: jiff::tz::TimeZone) -> Option<DailyAt> {
        Some(DailyAt {
            time: parse_hh_mm(hh_mm)?,
            zone: DailyZone::Zone(tz),
        })
    }

    /// The first instant strictly after `now` whose local time of day is `self.time`.
    /// In a zone, a time skipped by a forward transition runs at the first instant
    /// after the gap; a time repeated by a backward transition runs at its first
    /// occurrence.
    pub fn next_after(&self, now: Timestamp) -> Result<Timestamp> {
        match &self.zone {
            DailyZone::Fixed(offset) => next_at_offset(self.time, *offset, now),
            DailyZone::Zone(tz) => next_in_zone(self.time, tz, now),
        }
    }

    /// The latest instant at or before `now` whose local time of day is `self.time`
    /// (the slot that should have run last), resolving gaps and folds like
    /// [`DailyAt::next_after`]. Consecutive slots are 23 or 25 hours apart across a
    /// daylight-saving change, never a fixed interval.
    pub fn previous_at_or_before(&self, now: Timestamp) -> Result<Timestamp> {
        match &self.zone {
            DailyZone::Fixed(offset) => {
                let next = next_at_offset(self.time, *offset, now)?;
                Ok(Timestamp::from_unix_ms(
                    next.as_unix_ms().saturating_sub(86_400_000),
                ))
            }
            DailyZone::Zone(tz) => previous_in_zone(self.time, tz, now),
        }
    }
}

/// When the daily backup is due at start-up: now when today's slot (the latest one at
/// or before `now`) has no backup at or after it, else at the next slot.
pub fn daily_due(daily: &DailyAt, last: Option<Timestamp>, now: Timestamp) -> Result<Timestamp> {
    let slot = daily.previous_at_or_before(now)?;
    if last.is_some_and(|at| at >= slot) {
        daily.next_after(now)
    } else {
        Ok(now)
    }
}

fn parse_hh_mm(hh_mm: &str) -> Option<time::Time> {
    let (h, m) = hh_mm.split_once(':')?;
    let two_digits = |s: &str| s.len() == 2 && s.bytes().all(|c| c.is_ascii_digit());
    if !two_digits(h) || !two_digits(m) {
        return None;
    }
    time::Time::from_hms(h.parse().ok()?, m.parse().ok()?, 0).ok()
}

fn out_of_range() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "time out of range")
}

fn next_at_offset(at: time::Time, offset: time::UtcOffset, now: Timestamp) -> Result<Timestamp> {
    let local = now
        .to_offset_date_time()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?
        .checked_to_offset(offset)
        .ok_or_else(out_of_range)?;
    let today = local.replace_time(at);
    let next = if today > local {
        today
    } else {
        today
            .checked_add(time::Duration::DAY)
            .ok_or_else(out_of_range)?
    };
    Ok(Timestamp::from_offset_date_time(next))
}

/// The slot instant of local `day` at `time_of_day` in `tz` (`compatible`: a gap
/// resolves to after the gap, a fold to its first instant).
fn slot_in_zone(
    day: jiff::civil::Date,
    time_of_day: jiff::civil::Time,
    tz: &jiff::tz::TimeZone,
) -> Result<jiff::Timestamp> {
    jiff::civil::DateTime::from_parts(day, time_of_day)
        .to_zoned_datetime(tz.clone())
        .map(|z| z.timestamp())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()).into())
}

fn civil_time(at: time::Time) -> Result<jiff::civil::Time> {
    jiff::civil::Time::new(
        i8::try_from(at.hour()).map_err(|_| out_of_range())?,
        i8::try_from(at.minute()).map_err(|_| out_of_range())?,
        0,
        0,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()).into())
}

fn previous_in_zone(at: time::Time, tz: &jiff::tz::TimeZone, now: Timestamp) -> Result<Timestamp> {
    let jerr = |e: jiff::Error| io::Error::new(io::ErrorKind::InvalidInput, e.to_string());
    let now_j = jiff::Timestamp::from_millisecond(now.as_unix_ms()).map_err(jerr)?;
    let time_of_day = civil_time(at)?;
    // Today's slot, else yesterday's (looking one more day back to be safe).
    let mut day = now_j.to_zoned_datetime(tz.clone()).date();
    for _ in 0..3 {
        let candidate = slot_in_zone(day, time_of_day, tz)?;
        if candidate <= now_j {
            return Ok(Timestamp::from_unix_ms(candidate.as_millisecond()));
        }
        day = day.yesterday().map_err(jerr)?;
    }
    Err(out_of_range().into())
}

fn next_in_zone(at: time::Time, tz: &jiff::tz::TimeZone, now: Timestamp) -> Result<Timestamp> {
    let jerr = |e: jiff::Error| io::Error::new(io::ErrorKind::InvalidInput, e.to_string());
    let now_j = jiff::Timestamp::from_millisecond(now.as_unix_ms()).map_err(jerr)?;
    let today = now_j.to_zoned_datetime(tz.clone()).date();
    let time_of_day = jiff::civil::Time::new(
        i8::try_from(at.hour()).map_err(|_| out_of_range())?,
        i8::try_from(at.minute()).map_err(|_| out_of_range())?,
        0,
        0,
    )
    .map_err(jerr)?;
    // Today's slot, else tomorrow's (a day after a 25-hour day can still be today in
    // UTC terms, so look two days ahead to be safe).
    let mut day = today;
    for _ in 0..3 {
        // `compatible`: a gap resolves to after the gap, a fold to its first instant.
        let candidate = jiff::civil::DateTime::from_parts(day, time_of_day)
            .to_zoned_datetime(tz.clone())
            .map_err(jerr)?
            .timestamp();
        if candidate > now_j {
            return Ok(Timestamp::from_unix_ms(candidate.as_millisecond()));
        }
        day = day.tomorrow().map_err(jerr)?;
    }
    Err(out_of_range().into())
}

/// The scheduled backup: takes a snapshot into `dir`, prunes by `retention_days`, and
/// re-enqueues itself (in the transaction that completes it) for the next local
/// `daily_at`, or `interval` later when `daily_at` is `None`. A failed snapshot is
/// retried with the kind's backoff.
#[derive(Debug, Clone)]
pub struct BackupJob {
    /// Backup directory.
    pub dir: PathBuf,
    /// Time between snapshots when `daily_at` is `None`; unused with `daily_at` (the
    /// catch-up at start-up compares against the zoned slot, see [`daily_due`]).
    pub interval: Duration,
    /// Retention for [`prune_backups`].
    pub retention_days: u32,
    /// Run at this local time of day instead of every `interval`.
    pub daily_at: Option<DailyAt>,
}

impl BackupJob {
    /// When the run after one finishing at `now` is due.
    fn next_run(&self, now: Timestamp) -> Result<Timestamp> {
        match &self.daily_at {
            Some(daily) => daily.next_after(now),
            None => Ok(now.saturating_add(self.interval)),
        }
    }

    fn next(&self, now: Timestamp) -> Result<NewJob> {
        Ok(NewJob::new::<BackupJob>(BACKUP_JOB_KEY, &BackupPayload {})?
            .with_run_after(self.next_run(now)?)
            .with_max_attempts(BACKUP_MAX_ATTEMPTS))
    }
}

/// Effectively unlimited: a failing backup keeps being retried (at the backoff cap)
/// instead of silently ending the schedule.
const BACKUP_MAX_ATTEMPTS: u32 = 100_000;

impl JobHandler for BackupJob {
    const KIND: &'static str = "db_backup";
    type Payload = BackupPayload;

    async fn run(&self, ctx: JobContext, _payload: BackupPayload) -> Result<(), JobError> {
        let now = ctx.now();
        let report = ctx.db().backup(&self.dir, now).await?;
        if !report.integrity_ok {
            return Err(JobError::Retry {
                message: format!(
                    "integrity check failed on the copy {}",
                    report.path.display()
                ),
                after: None,
            });
        }
        let dir = self.dir.clone();
        let retention = self.retention_days;
        // Directory listing and unlinks: off the async runtime.
        match ctx
            .cpu()
            .run(move || prune_backups(&dir, retention, now))
            .await
        {
            Ok(Ok(deleted)) if !deleted.is_empty() => {
                tracing::info!(count = deleted.len(), "pruned old backups");
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) | Err(e) => tracing::warn!(error = %e, "pruning backups failed"),
        }
        let next = self.next(now)?;
        // Re-enqueueing the running (kind, key) sets `rerun`; the completion below in
        // the same transaction then queues it for `next.run_after`.
        ctx.complete_with(move |tx| jobs::enqueue(tx, &next, now).map(drop))
            .await?;
        Ok(())
    }
}

/// Makes sure the backup job is scheduled: due `interval` after the last successful
/// backup (now if there is none or it is overdue). Re-arms a job that ended `failed`;
/// leaves a queued or running one alone except to move it earlier. Call at start-up,
/// then [`Db::notify_jobs`].
pub fn schedule_backups(conn: &Connection, interval: Duration, now: Timestamp) -> Result<()> {
    let due = last_backup(conn)?
        .map_or(now, |b| b.at.saturating_add(interval))
        .min(now.saturating_add(interval));
    enqueue_backup(conn, due, now)
}

/// Like [`schedule_backups`], with the schedule of `job`: with
/// [`BackupJob::daily_at`] the job is due at the next such local time, or now when the
/// latest slot at or before `now` has no backup at or after it ([`daily_due`]: a
/// missed run is caught up at start-up, measured against the zoned slot, not a fixed
/// interval, so daylight-saving days of 23 or 25 hours neither skip nor double a run).
/// Call at start-up, then [`Db::notify_jobs`].
pub fn schedule_backup_job(conn: &Connection, job: &BackupJob, now: Timestamp) -> Result<()> {
    let Some(daily) = &job.daily_at else {
        return schedule_backups(conn, job.interval, now);
    };
    let last = last_backup(conn)?.map(|b| b.at);
    let due = daily_due(daily, last, now)?;
    enqueue_backup(conn, due, now)
}

fn enqueue_backup(conn: &Connection, due: Timestamp, now: Timestamp) -> Result<()> {
    let job = NewJob::new::<BackupJob>(BACKUP_JOB_KEY, &BackupPayload {})?
        .with_run_after(due)
        .with_max_attempts(BACKUP_MAX_ATTEMPTS);
    jobs::enqueue(conn, &job, now)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Makes [`sync_dir`] fail on this thread.
        pub(super) static FAIL_DIR_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn racing_corrupt_cleanups_keep_the_newest_copy() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("gallery-20250101T000000000Z.db.corrupt");
        let newer = dir.path().join("gallery-20250102T000000000Z.db.corrupt");
        fs::write(&older, b"a").unwrap();
        fs::write(&newer, b"b").unwrap();
        // The cleanup of the older copy's backup runs last: it keeps the newer one.
        remove_older_corrupt_copies(dir.path());
        assert!(newer.exists() && !older.exists());
        remove_older_corrupt_copies(dir.path());
        assert!(newer.exists());
    }

    #[test]
    fn a_published_backup_is_reported_even_when_the_directory_sync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.db");
        let conn = rusqlite::Connection::open(&source).unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
        drop(conn);
        let backups = dir.path().join("backups");
        FAIL_DIR_SYNC.with(|f| f.set(true));
        let now = utc("2025-01-01T03:30:00Z");
        let r = snapshot(
            &source,
            &backups,
            now,
            Duration::from_secs(1),
            &AtomicBool::new(false),
        );
        let partial = backups.join(".gallery-x.db.partial");
        fs::write(&partial, b"copy").unwrap();
        let claimed = publish_by_claim(&partial, &backups.join("gallery-x.db"));
        FAIL_DIR_SYNC.with(|f| f.set(false));
        let r = r.unwrap();
        assert!(r.integrity_ok && r.path.exists(), "{r:?}");
        assert_eq!(r.bytes, fs::metadata(&r.path).unwrap().len());
        claimed.unwrap();
        assert!(backups.join("gallery-x.db").exists() && !partial.exists());
    }

    fn utc(s: &str) -> Timestamp {
        Timestamp::from_offset_date_time(
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap(),
        )
    }

    fn berlin_0330() -> DailyAt {
        DailyAt::parse_in("03:30", jiff::tz::TimeZone::get("Europe/Berlin").unwrap()).unwrap()
    }

    /// Spring forward (2025-03-30, 02:00 CET → 03:00 CEST): the slots of 03-29 and
    /// 03-30 are 23 h apart. A restart just after the 03-30 slot must back up now (a
    /// fixed 24 h interval would call yesterday's backup recent and skip the day).
    #[test]
    fn restart_after_the_spring_slot_backs_up_now() {
        let d = berlin_0330();
        let last = utc("2025-03-29T02:30:00Z"); // 03:30 CET
        let slot = utc("2025-03-30T01:30:00Z"); // 03:30 CEST
        assert_eq!(
            d.previous_at_or_before(utc("2025-03-30T01:35:00Z"))
                .unwrap(),
            slot
        );
        let now = utc("2025-03-30T01:35:00Z");
        assert_eq!(daily_due(&d, Some(last), now).unwrap(), now);
        // Before the slot: yesterday's backup is current; run at the slot.
        let early = utc("2025-03-30T01:00:00Z");
        assert_eq!(daily_due(&d, Some(last), early).unwrap(), slot);
        // After today's backup: tomorrow.
        assert_eq!(
            daily_due(&d, Some(utc("2025-03-30T01:31:00Z")), now).unwrap(),
            utc("2025-03-31T01:30:00Z")
        );
        assert_eq!(daily_due(&d, None, now).unwrap(), now);
    }

    /// Fall back (2025-10-26, 03:00 CEST → 02:00 CET): the slots are 25 h apart. A
    /// restart 24.5 h after the last backup but before the new slot must wait for the
    /// slot (no extra backup); a restart just after it backs up now.
    #[test]
    fn restart_around_the_autumn_slot() {
        let d = berlin_0330();
        let last = utc("2025-10-25T01:30:00Z"); // 03:30 CEST
        let slot = utc("2025-10-26T02:30:00Z"); // 03:30 CET
        let before = utc("2025-10-26T02:00:00Z");
        assert_eq!(daily_due(&d, Some(last), before).unwrap(), slot);
        let after = utc("2025-10-26T02:35:00Z");
        assert_eq!(d.previous_at_or_before(after).unwrap(), slot);
        assert_eq!(daily_due(&d, Some(last), after).unwrap(), after);
    }

    #[test]
    fn previous_slot_at_a_fixed_offset() {
        let d = DailyAt::parse("03:30", time::UtcOffset::from_hms(3, 0, 0).unwrap()).unwrap();
        assert_eq!(
            d.previous_at_or_before(utc("2025-01-10T00:00:00Z"))
                .unwrap(),
            utc("2025-01-09T00:30:00Z")
        );
        assert_eq!(
            d.previous_at_or_before(utc("2025-01-10T00:30:00Z"))
                .unwrap(),
            utc("2025-01-10T00:30:00Z")
        );
    }

    /// The fallback publish never shows an incomplete file under the final name: the
    /// partial copy is renamed whole (no create-then-copy), and an existing name is
    /// never replaced.
    #[test]
    fn publish_by_claim_renames_the_complete_copy() {
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join(".gallery-20250101T000000000Z.db.partial");
        let target = dir.path().join("gallery-20250101T000000000Z.db");
        let data = vec![7u8; 3 << 20];
        fs::write(&partial, &data).unwrap();
        let ino = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&partial).unwrap().ino()
        };
        publish_by_claim(&partial, &target).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&target).unwrap().ino(),
            ino,
            "renamed, not copied"
        );
        assert_eq!(fs::read(&target).unwrap(), data);
        assert!(!partial.exists());
        // A crash before the rename leaves only the partial name, which is never the
        // newest backup and is kept while young.
        let stale = dir.path().join(".gallery-20250102T000000000Z.db.partial");
        fs::write(&stale, b"half").unwrap();
        let now = utc("2025-01-02T00:00:30Z");
        assert!(prune_backups(dir.path(), 0, now).unwrap().is_empty());
        assert!(stale.exists() && target.exists());
        // The publish lock file is never taken for a backup.
        assert!(dir.path().join(PUBLISH_LOCK).exists());
        assert!(classify(std::ffi::OsStr::new(PUBLISH_LOCK)).is_none());
    }

    #[test]
    fn publish_by_claim_never_overwrites_a_foreign_file() {
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join(".gallery-x.db.partial");
        let target = dir.path().join("gallery-x.db");
        fs::write(&partial, b"copy").unwrap();
        publish_by_claim(&partial, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"copy");
        assert!(!partial.exists());
        fs::write(&partial, b"second").unwrap();
        let e = publish_by_claim(&partial, &target).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"copy");
        let e = publish(&partial, &target).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"copy");
    }
}
