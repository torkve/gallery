//! State of one [`super::apply`] run: id maps built while writing, the report, and the
//! helpers every entity writer shares.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

use gallery_types::{
    ChangeEntity, ChangeOp, EventId, ImportRollId, MediaId, PersonId, RootId, TagId, Timestamp,
};
use shotwell_import::{MediaRef, ShotwellTime, TagNodeId};

use super::merge::{self, MapRow};
use super::paths::{ResolvedPath, RootChoice};
use super::report::{Finding, ImportReport};
use super::{ImportError, Prepared, Progress};
use crate::roots::{RootKind, ensure_root};

/// How a Shotwell row relates to what an earlier run imported.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Mapped {
    /// Not imported yet. `reused` lists map rows of the same id with another key (the
    /// id now names a different Shotwell row).
    New { reused: Vec<MapRow> },
    /// Imported earlier; the entity still exists.
    Existing(MapRow),
    /// Imported earlier; the entity was deleted on the server since.
    Deleted(MapRow),
}

pub(crate) struct Session<'a> {
    pub p: &'a Prepared,
    pub now: Timestamp,
    pub report: ImportReport,
    pub roots: HashMap<String, RootId>,
    pub rolls: HashMap<i64, ImportRollId>,
    pub events: HashMap<shotwell_import::EventId, Option<EventId>>,
    /// Events counted as unchanged in phase 1 (a cover change in phase 3 makes them
    /// updated).
    pub events_unchanged: HashSet<shotwell_import::EventId>,
    pub tag_nodes: HashMap<TagNodeId, Option<TagId>>,
    pub persons: HashMap<shotwell_import::FaceId, Option<PersonId>>,
    pub media: HashMap<MediaRef, MediaId>,
    /// Insertion order of `media` (rolled back with a failed transaction).
    media_log: Vec<MediaRef>,
    /// Cached rows found deleted on the server during this run (`(table, id)`).
    gone: HashSet<(&'static str, i64)>,
    pub faces_enabled: bool,
    /// Something without a SHA-256 was written (the backfill job is queued at the end).
    pub needs_backfill: bool,
}

impl<'a> Session<'a> {
    pub fn new(p: &'a Prepared, now: Timestamp) -> Self {
        let report = ImportReport {
            schema_version: p.library.version.schema_version,
            app_version: p.library.version.app_version.clone(),
            timezone: p.clock.name().to_owned(),
            ..ImportReport::default()
        };
        Self {
            p,
            now,
            report,
            roots: HashMap::new(),
            rolls: HashMap::new(),
            events: HashMap::new(),
            events_unchanged: HashSet::new(),
            tag_nodes: HashMap::new(),
            persons: HashMap::new(),
            media: HashMap::new(),
            media_log: Vec::new(),
            gone: HashSet::new(),
            faces_enabled: false,
            needs_backfill: false,
        }
    }

    /// Detects optional tables (`persons`/`faces` belong to another namespace).
    pub fn check_schema(&mut self, conn: &Connection) -> Result<(), ImportError> {
        self.faces_enabled = table_exists(conn, "persons")? && table_exists(conn, "faces")?;
        Ok(())
    }

    pub fn finish(mut self) -> ImportReport {
        self.report.reader = self.p.reader_report.clone();
        self.report.extra_roots = self.p.extra_roots.clone();
        self.report
    }

    pub fn note(&mut self, table: &'static str, row: Option<i64>, msg: impl Into<String>) {
        self.report.notes.push(Finding::new(table, row, msg));
    }

    pub fn lossy(&mut self, table: &'static str, row: Option<i64>, msg: impl Into<String>) {
        self.report.lossy.push(Finding::new(table, row, msg));
    }

    pub fn skipped(&mut self, table: &'static str, row: Option<i64>, msg: impl Into<String>) {
        self.report.skipped.push(Finding::new(table, row, msg));
    }

    pub fn unmapped(&mut self, table: &'static str, row: Option<i64>, msg: impl Into<String>) {
        self.report.unmapped.push(Finding::new(table, row, msg));
    }

    pub fn kept(&mut self, table: &'static str, row: Option<i64>, fields: &[String]) {
        if !fields.is_empty() {
            self.report.kept_server_changes.push(Finding::new(
                table,
                row,
                format!(
                    "changed in Shotwell and on the server; server value kept: {}",
                    fields.join(", ")
                ),
            ));
        }
    }

    pub fn reused(&mut self, table: &'static str, row: i64, old: &[MapRow], key: &str) {
        for r in old {
            self.report.id_reuse.push(
                Finding::new(
                    table,
                    Some(row),
                    format!(
                        "Shotwell id now names another row (key {key:?}, was {:?}); the row \
                         imported earlier (gallery id {}) is kept as it is",
                        r.key, r.entity_id
                    ),
                )
                .with_raw(r.key.clone()),
            );
        }
    }

    /// The root id of a resolved path (registered on first use).
    pub fn root_id(&mut self, tx: &Connection, p: &ResolvedPath) -> Result<RootId, ImportError> {
        if let Some(id) = self.roots.get(&p.root) {
            return Ok(*id);
        }
        let kind = match p.root_choice {
            RootChoice::Library => RootKind::Library,
            RootChoice::Extra => RootKind::Companion,
        };
        let id = ensure_root(tx, Path::new(&p.root), kind, self.now)?;
        self.roots.insert(p.root.clone(), id);
        Ok(id)
    }
}

/// `shotwell_key` from a `time_created` column (`""` when unset).
pub(crate) fn time_key(t: Option<ShotwellTime>) -> String {
    t.map_or_else(String::new, |t| t.0.to_string())
}

/// Unix seconds → `Timestamp`, falling back to `fallback` when unset or out of range.
pub(crate) fn instant_or(t: Option<ShotwellTime>, fallback: Timestamp) -> Timestamp {
    t.and_then(super::Clock::instant_ms)
        .map_or(fallback, Timestamp::from_unix_ms)
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `table` has a row with this id. `table` is a literal of this module.
pub(crate) fn row_exists(conn: &Connection, table: &str, id: i64) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached(&format!("SELECT 1 FROM {table} WHERE id = ?1"))?
        .query_row([id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Classifies one Shotwell row against `shotwell_map`; `target` is the gallery table.
pub(crate) fn find(
    conn: &Connection,
    source: &str,
    id: i64,
    key: &str,
    target: &str,
) -> rusqlite::Result<Mapped> {
    let rows = merge::lookup(conn, source, id)?;
    match rows.iter().position(|r| r.key == key) {
        Some(i) => {
            let row = rows.into_iter().nth(i).unwrap_or_else(|| MapRow {
                key: key.to_owned(),
                entity_id: 0,
                fingerprint: Default::default(),
            });
            if row_exists(conn, target, row.entity_id)? {
                Ok(Mapped::Existing(row))
            } else {
                Ok(Mapped::Deleted(row))
            }
        }
        None => Ok(Mapped::New { reused: rows }),
    }
}

/// Records a change; media and faces are restricted to administrators while hidden
/// (call before a deletion), everything else is public.
pub(crate) fn record(
    conn: &Connection,
    entity: ChangeEntity,
    id: i64,
    op: ChangeOp,
    now: Timestamp,
) -> Result<(), ImportError> {
    use gallery_db::changelog::{ChangeScope, face_scope, media_scope};
    let scope = match entity {
        ChangeEntity::Media => media_scope(conn, id)?,
        ChangeEntity::Face => face_scope(conn, id)?,
        _ => ChangeScope::Public,
    };
    gallery_db::changelog::record_change(conn, entity, id, op, scope, now)?;
    Ok(())
}

/// Trims `raw`, removes control characters (keeping `\n`, `\r`, `\t` when
/// `multiline`) and truncates to `max` characters. The flag says whether anything
/// beyond trimming changed.
pub(crate) fn sanitize(raw: Option<&str>, max: usize, multiline: bool) -> (Option<String>, bool) {
    let Some(t) = raw.map(str::trim).filter(|t| !t.is_empty()) else {
        return (None, false);
    };
    let keep = |c: &char| !c.is_control() || (multiline && matches!(c, '\n' | '\r' | '\t'));
    let cleaned: String = t.chars().filter(keep).collect();
    let mut changed = cleaned.len() != t.len();
    let out: String = if cleaned.chars().count() > max {
        changed = true;
        cleaned.chars().take(max).collect()
    } else {
        cleaned
    };
    let out = out.trim().to_owned();
    (if out.is_empty() { None } else { Some(out) }, changed)
}

/// Attempts of one write transaction that fails with `SQLITE_BUSY` / `SQLITE_LOCKED`
/// (each attempt already waits the connection's busy timeout).
pub(crate) const BUSY_ATTEMPTS: u32 = 6;

/// Pause before retry `n` (1-based): 100 ms doubling, at most 2 s.
fn busy_backoff(n: u32) -> std::time::Duration {
    std::time::Duration::from_millis((100u64 << n.saturating_sub(1).min(5)).min(2000))
}

fn sqlite_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Whether the error is a busy/locked database (another writer holds the lock).
pub(crate) fn is_busy(e: &ImportError) -> bool {
    match e {
        ImportError::Sqlite(e) => sqlite_busy(e),
        ImportError::Db(gallery_db::Error::Sqlite(e))
        | ImportError::Library(crate::Error::Db(gallery_db::Error::Sqlite(e))) => sqlite_busy(e),
        _ => false,
    }
}

/// The session state a transaction can change, restored when it rolls back.
struct Snapshot {
    counts: super::ImportCounts,
    lens: [usize; 8],
    jobs_enqueued: usize,
    rejected: (usize, usize),
    roots: HashMap<String, RootId>,
    rolls: HashMap<i64, ImportRollId>,
    events: HashMap<shotwell_import::EventId, Option<EventId>>,
    events_unchanged: HashSet<shotwell_import::EventId>,
    tag_nodes: HashMap<TagNodeId, Option<TagId>>,
    persons: HashMap<shotwell_import::FaceId, Option<PersonId>>,
    media_added: usize,
    gone: HashSet<(&'static str, i64)>,
    needs_backfill: bool,
}

impl Session<'_> {
    fn finding_lists(&mut self) -> [&mut Vec<Finding>; 8] {
        let r = &mut self.report;
        [
            &mut r.unmapped,
            &mut r.skipped,
            &mut r.missing_files,
            &mut r.outside_roots,
            &mut r.lossy,
            &mut r.kept_server_changes,
            &mut r.id_reuse,
            &mut r.notes,
        ]
    }

    fn snapshot(&mut self) -> Snapshot {
        let lists = self.finding_lists();
        let lens = lists.map(|l| l.len());
        Snapshot {
            counts: self.report.counts.clone(),
            lens,
            jobs_enqueued: self.report.jobs_enqueued,
            rejected: (self.report.rejected_hidden, self.report.rejected_unhidden),
            roots: self.roots.clone(),
            rolls: self.rolls.clone(),
            events: self.events.clone(),
            events_unchanged: self.events_unchanged.clone(),
            tag_nodes: self.tag_nodes.clone(),
            persons: self.persons.clone(),
            media_added: self.media_log.len(),
            gone: self.gone.clone(),
            needs_backfill: self.needs_backfill,
        }
    }

    fn restore(&mut self, snap: Snapshot) {
        for (list, len) in self.finding_lists().into_iter().zip(snap.lens) {
            list.truncate(len);
        }
        self.report.counts = snap.counts;
        self.report.jobs_enqueued = snap.jobs_enqueued;
        (self.report.rejected_hidden, self.report.rejected_unhidden) = snap.rejected;
        self.roots = snap.roots;
        self.rolls = snap.rolls;
        self.events = snap.events;
        self.events_unchanged = snap.events_unchanged;
        self.tag_nodes = snap.tag_nodes;
        self.persons = snap.persons;
        for m in self.media_log.drain(snap.media_added..) {
            self.media.remove(&m);
        }
        self.gone = snap.gone;
        self.needs_backfill = snap.needs_backfill;
    }

    /// Whether a cached row still exists; the first miss per row is reported.
    fn alive(
        &mut self,
        tx: &Connection,
        table: &'static str,
        id: i64,
        report: impl FnOnce(&mut Self),
    ) -> Result<bool, ImportError> {
        if self.gone.contains(&(table, id)) {
            return Ok(false);
        }
        if row_exists(tx, table, id)? {
            return Ok(true);
        }
        self.gone.insert((table, id));
        report(self);
        Ok(false)
    }

    /// Records a media item written in the current transaction.
    pub fn add_media(&mut self, m: MediaRef, id: MediaId) {
        self.media.insert(m, id);
        self.media_log.push(m);
    }

    /// The cached gallery event of a Shotwell event, if it still exists (an event can
    /// be deleted on the server while the import runs; reported once).
    pub fn live_event(
        &mut self,
        tx: &Connection,
        e: shotwell_import::EventId,
    ) -> Result<Option<EventId>, ImportError> {
        let Some(id) = self.events.get(&e).copied().flatten() else {
            return Ok(None);
        };
        let alive = self.alive(tx, "events", id.0, |s| {
            s.note(
                "EventTable",
                Some(e.0),
                format!(
                    "event {id} was deleted on the server during the import; its members \
                     stay without event"
                ),
            );
        })?;
        Ok(alive.then_some(id))
    }

    /// The cached tag of a tree node, if it still exists (see [`Session::live_event`]).
    pub fn live_tag(
        &mut self,
        tx: &Connection,
        n: TagNodeId,
    ) -> Result<Option<TagId>, ImportError> {
        let Some(id) = self.tag_nodes.get(&n).copied().flatten() else {
            return Ok(None);
        };
        let alive = self.alive(tx, "tags", id.0, |s| {
            s.note(
                "TagTree",
                None,
                format!("tag {id} was deleted on the server during the import; not attached"),
            );
        })?;
        Ok(alive.then_some(id))
    }

    /// The cached person of a Shotwell face, if it still exists.
    pub fn live_person(
        &mut self,
        tx: &Connection,
        f: shotwell_import::FaceId,
    ) -> Result<Option<PersonId>, ImportError> {
        let Some(id) = self.persons.get(&f).copied().flatten() else {
            return Ok(None);
        };
        let alive = self.alive(tx, "persons", id.0, |s| {
            s.note(
                "FaceTable",
                Some(f.0),
                format!(
                    "person {id} was deleted on the server during the import; faces not imported"
                ),
            );
        })?;
        Ok(alive.then_some(id))
    }

    /// The cached import roll of a Shotwell import id, if it still exists.
    pub fn live_roll(
        &mut self,
        tx: &Connection,
        import_id: i64,
    ) -> Result<Option<ImportRollId>, ImportError> {
        let Some(id) = self.rolls.get(&import_id).copied() else {
            return Ok(None);
        };
        Ok(self.alive(tx, "import_rolls", id.0, |_| {})?.then_some(id))
    }

    /// The cached media item of a Shotwell row, if it still exists.
    pub fn live_media(
        &mut self,
        tx: &Connection,
        m: MediaRef,
    ) -> Result<Option<MediaId>, ImportError> {
        let Some(id) = self.media.get(&m).copied() else {
            return Ok(None);
        };
        Ok(self.alive(tx, "media", id.0, |_| {})?.then_some(id))
    }
}

/// Runs `f` in one `BEGIN IMMEDIATE` transaction. When the transaction fails because
/// the database is busy (another writer, e.g. the running server), the session is
/// restored to its state before the attempt and the transaction is retried up to
/// [`BUSY_ATTEMPTS`] times with growing pauses; other errors abort.
pub(crate) fn write_tx<R>(
    s: &mut Session<'_>,
    conn: &mut Connection,
    mut f: impl FnMut(&mut Session<'_>, &Transaction<'_>) -> Result<R, ImportError>,
) -> Result<R, ImportError> {
    let mut attempt = 1;
    loop {
        let snap = s.snapshot();
        let result = (|| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let r = f(s, &tx)?;
            tx.commit()?;
            Ok(r)
        })();
        match result {
            Ok(r) => return Ok(r),
            Err(e) if is_busy(&e) && attempt < BUSY_ATTEMPTS => {
                s.restore(snap);
                std::thread::sleep(busy_backoff(attempt));
                attempt += 1;
            }
            Err(e) => {
                s.restore(snap);
                return Err(e);
            }
        }
    }
}

/// Runs `f` for every item in transactions of `chunk` items each ([`write_tx`]),
/// reporting progress after every commit.
pub(crate) fn chunked<T>(
    s: &mut Session<'_>,
    conn: &mut Connection,
    items: &[T],
    phase: &'static str,
    progress: &mut dyn FnMut(Progress),
    mut f: impl FnMut(&mut Session<'_>, &Transaction<'_>, &T) -> Result<(), ImportError>,
) -> Result<(), ImportError> {
    let chunk = s.p.chunk_size.max(1);
    let total = items.len();
    let mut done = 0;
    for part in items.chunks(chunk) {
        write_tx(s, conn, |s, tx| {
            for item in part {
                f(s, tx, item)?;
            }
            Ok(())
        })?;
        done += part.len();
        progress(Progress { phase, done, total });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_backoff_grows_and_is_capped() {
        assert_eq!(busy_backoff(1).as_millis(), 100);
        assert_eq!(busy_backoff(2).as_millis(), 200);
        assert_eq!(busy_backoff(5).as_millis(), 1600);
        assert_eq!(busy_backoff(9).as_millis(), 2000);
    }

    #[test]
    fn sanitize_rules() {
        assert_eq!(
            sanitize(Some("  a b "), 10, false),
            (Some("a b".into()), false)
        );
        assert_eq!(sanitize(Some(" \t "), 10, false), (None, false));
        assert_eq!(
            sanitize(Some("a\u{7}b"), 10, false),
            (Some("ab".into()), true)
        );
        assert_eq!(
            sanitize(Some("a\nb"), 10, true),
            (Some("a\nb".into()), false)
        );
        assert_eq!(
            sanitize(Some("абвгд"), 3, false),
            (Some("абв".into()), true)
        );
    }
}
