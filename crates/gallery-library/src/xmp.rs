//! Optional `.xmp` sidecars with the curated metadata (DESIGN.md §4.1: "curated
//! metadata (tags, rating, title, comment) is also written to `.xmp` sidecar files next
//! to the media, readable by digiKam/darktable — a way out of this application that
//! never touches the media files themselves"). Enabled by `library.xmp_sidecars`.
//!
//! * **Name**: `<master file name>.xmp` (`IMG_1.JPG.xmp`) next to the master. This is
//!   darktable's only convention and digiKam's default (digiKam also reads
//!   `IMG_1.xmp`), and it keeps a RAW+JPEG pair's sidecars apart.
//! * **Content**: `dc:title`, `dc:description`, `xmp:Rating` (−1 = rejected … 5),
//!   `dc:subject` (every tag name on the paths of the attached tags) and
//!   `lr:hierarchicalSubject` (`Parent|Child` paths), the fields both programs import.
//! * **Ownership**: sidecars written here carry `gallery:Writer="gallery"`; a sidecar
//!   without that marker (written by digiKam, darktable, a camera…) is never replaced.
//!   A new one is published with a no-replace rename; ours is replaced by atomically
//!   exchanging it with a finished temporary file (`RENAME_EXCHANGE`) and checking what
//!   came back — a foreign sidecar that appeared meanwhile is exchanged back, never
//!   destroyed (file systems without the exchange keep the old sidecar). Media files
//!   are never opened for writing.
//! * **Job** `xmp_sidecar` (key `sweep`): follows the change log from the last
//!   processed sequence number (`settings` key [`STATE_KEY`]) and rewrites the sidecars
//!   of changed media; a renamed, moved or deleted tag (or a first run, or a change log
//!   that was pruned past the stored position) triggers a full pass over all media in
//!   id order. Content that is already up to date is not rewritten. Sidecars of removed
//!   media are left behind (the row, and with it the path, is gone).

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use gallery_db::jobs::{
    self, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob, priority,
};
use gallery_types::{MediaId, Timestamp};

use crate::error::Result;
use crate::files::{FileLocation, check_rel_path};
use crate::tags::TagTree;

/// Job kind.
pub const KIND: &str = "xmp_sidecar";
/// `settings` key of the sweep position ([`SweepState`]).
pub const STATE_KEY: &str = "xmp.sweep";
/// Marker attribute of sidecars written here.
const MARKER: &str = "gallery:Writer=\"gallery\"";
/// Namespace URI of the marker.
const GALLERY_NS: &str = "urn:x-gallery:xmp:1.0/";
/// Largest sidecar read back to check ownership and content.
const MAX_SIDECAR: u64 = 1 << 20;
/// Media handled per run.
const BATCH: usize = 200;
/// Change-log rows read per run.
const LOG_BATCH: i64 = 2000;
/// Pause between runs when nothing is pending.
const IDLE: Duration = Duration::from_secs(600);

/// The curated metadata of one item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Curated {
    /// Title.
    pub title: Option<String>,
    /// Comment.
    pub comment: Option<String>,
    /// Rating −1…5.
    pub rating: i8,
    /// Attached tags, each as its path from the root (`["Albums", "Дача"]`).
    pub tags: Vec<Vec<String>>,
}

impl Curated {
    fn is_empty(&self) -> bool {
        self.title.is_none() && self.comment.is_none() && self.rating == 0 && self.tags.is_empty()
    }
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Characters XML 1.0 cannot carry.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Namespace of `x:xmpmeta`.
const NS_META: &str = "adobe:ns:meta/";
/// Namespace of RDF.
const NS_RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// Most XML events looked at when checking ownership.
const MAX_OWNERSHIP_EVENTS: usize = 100_000;

/// Whether `text` is a sidecar this program wrote: an XMP packet whose top-level
/// `rdf:Description` (`x:xmpmeta` › `rdf:RDF` › `rdf:Description`) carries the
/// attribute `Writer="gallery"` in the [`GALLERY_NS`] namespace, whatever its prefix.
/// The marker text anywhere else (a title, a description, a history entry, an
/// attribute in another namespace) does not count, and malformed XML is never ours,
/// so a sidecar another program wrote is never replaced.
pub fn is_ours(text: &str) -> bool {
    use quick_xml::NsReader;
    use quick_xml::events::Event;
    use quick_xml::name::ResolveResult;

    let mut reader = NsReader::from_str(text);
    // (namespace, local name) of the open elements.
    let mut stack: Vec<(String, String)> = Vec::new();
    let mut marked = false;
    // Root elements seen: a document has exactly one.
    let mut roots = 0usize;
    for _ in 0..MAX_OWNERSHIP_EVENTS {
        let (ns, ev) = match reader.read_resolved_event() {
            Ok(v) => v,
            Err(_) => return false,
        };
        let ns = match ns {
            ResolveResult::Bound(n) => n.into_inner().to_owned(),
            ResolveResult::Unbound => String::new(),
            // An undeclared prefix: not namespace-well-formed.
            ResolveResult::Unknown(_) => return false,
        };
        let (e, empty) = match ev {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::End(_) => {
                if stack.pop().is_none() {
                    return false;
                }
                continue;
            }
            // Ours only when the whole document parsed, every element closed and
            // there was exactly one root.
            Event::Eof => return marked && stack.is_empty() && roots == 1,
            // Character data outside the root element is not XML.
            Event::Text(t) if stack.is_empty() => {
                if t.as_ref().chars().any(|c| !c.is_ascii_whitespace()) {
                    return false;
                }
                continue;
            }
            Event::CData(_) | Event::GeneralRef(_) if stack.is_empty() => return false,
            _ => continue,
        };
        if stack.is_empty() {
            roots += 1;
            if roots > 1 {
                return false;
            }
        }
        let local = e.local_name().into_inner().to_owned();
        let top_level = stack.len() == 2
            && stack[0] == (NS_META.to_owned(), "xmpmeta".to_owned())
            && stack[1] == (NS_RDF.to_owned(), "RDF".to_owned());
        let candidate = top_level && ns == NS_RDF && local == "Description";
        // Every element's attributes must parse and resolve; the marker counts only on
        // the candidate description.
        for a in e.attributes() {
            let Ok(a) = a else {
                return false;
            };
            let (rns, l) = reader.resolver().resolve_attribute(a.key);
            if matches!(rns, ResolveResult::Unknown(_)) {
                return false;
            }
            if candidate
                && matches!(rns, ResolveResult::Bound(n) if n.into_inner() == GALLERY_NS)
                && l.into_inner() == "Writer"
                && a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .is_ok_and(|v| v == "gallery")
            {
                marked = true;
            }
        }
        if !empty {
            stack.push((ns, local));
        }
    }
    false
}

/// The XMP packet for `c`.
pub fn render(c: &Curated) -> String {
    let mut s = String::new();
    s.push_str("<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n");
    s.push_str("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n");
    s.push_str(" <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n");
    s.push_str("  <rdf:Description rdf:about=\"\"\n");
    s.push_str("    xmlns:dc=\"http://purl.org/dc/elements/1.1/\"\n");
    s.push_str("    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n");
    s.push_str("    xmlns:lr=\"http://ns.adobe.com/lightroom/1.0/\"\n");
    s.push_str(&format!("    xmlns:gallery=\"{GALLERY_NS}\"\n"));
    s.push_str(&format!("    {MARKER}\n"));
    s.push_str(&format!("    xmp:Rating=\"{}\">\n", c.rating));
    for (el, v) in [("dc:title", &c.title), ("dc:description", &c.comment)] {
        if let Some(v) = v {
            s.push_str(&format!(
                "   <{el}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </{el}>\n",
                esc(v)
            ));
        }
    }
    if !c.tags.is_empty() {
        let mut subjects: Vec<&str> = Vec::new();
        for path in &c.tags {
            for name in path {
                if !subjects.contains(&name.as_str()) {
                    subjects.push(name);
                }
            }
        }
        s.push_str("   <dc:subject>\n    <rdf:Bag>\n");
        for name in subjects {
            s.push_str(&format!("     <rdf:li>{}</rdf:li>\n", esc(name)));
        }
        s.push_str("    </rdf:Bag>\n   </dc:subject>\n");
        s.push_str("   <lr:hierarchicalSubject>\n    <rdf:Bag>\n");
        for path in &c.tags {
            s.push_str(&format!("     <rdf:li>{}</rdf:li>\n", esc(&path.join("|"))));
        }
        s.push_str("    </rdf:Bag>\n   </lr:hierarchicalSubject>\n");
    }
    s.push_str("  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>\n");
    s
}

/// Where an item's sidecar goes and what it should say.
#[derive(Debug, Clone, PartialEq)]
pub struct SidecarPlan {
    /// The media item.
    pub media: MediaId,
    /// The sidecar beneath the master's root.
    pub location: FileLocation,
    /// Curated metadata.
    pub curated: Curated,
}

/// Loads the sidecar plan of `id` (`None` when the item is gone or offline).
pub fn plan(conn: &Connection, tree: &TagTree, id: MediaId) -> Result<Option<SidecarPlan>> {
    type Row = (i64, String, Option<String>, Option<String>, i64, bool);
    let row: Option<Row> = conn
        .query_row(
            "SELECT root_id, rel_path, title, comment, rating, offline FROM media WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    // Offline items have no file to sit next to; reconcile bringing one back online is
    // a media change, which the sweep follows.
    let Some((root, rel, title, comment, rating, false)) = row else {
        return Ok(None);
    };
    let root = crate::roots::root_path(conn, gallery_types::RootId(root))?;
    let mut tags = Vec::new();
    let mut stmt = conn.prepare_cached("SELECT tag_id FROM media_tags WHERE media_id = ?1")?;
    let ids = stmt
        .query_map([id], |r| r.get::<_, gallery_types::TagId>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for tag in ids {
        if let Some(chain) = tree.lineage(tag) {
            let names: Option<Vec<String>> = chain
                .iter()
                .map(|t| tree.get(*t).map(|n| n.name.clone()))
                .collect();
            if let Some(n) = names {
                tags.push(n);
            }
        }
    }
    tags.sort();
    Ok(Some(SidecarPlan {
        media: id,
        location: FileLocation {
            root,
            rel_path: format!("{rel}.xmp"),
        },
        curated: Curated {
            title: title.filter(|t| !t.is_empty()),
            comment: comment.filter(|c| !c.is_empty()),
            rating: i8::try_from(rating).unwrap_or(0),
            tags,
        },
    }))
}

/// What [`write_sidecar`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    /// A new sidecar was created or ours was updated.
    Written,
    /// Ours already had this content.
    Unchanged,
    /// Nothing curated and no sidecar of ours: nothing to write.
    Skipped,
    /// A sidecar not written by this server exists; left alone.
    Foreign,
    /// Ours exists but cannot be replaced safely here (no `RENAME_EXCHANGE`).
    Unsupported,
}

fn split_rel(rel: &Path) -> io::Result<(Option<&Path>, &str)> {
    let name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    Ok((rel.parent().filter(|p| !p.as_os_str().is_empty()), name))
}

/// Reads an existing sidecar: `Ok(None)` when missing.
fn read_existing(dir: &Dir, name: &str) -> io::Result<Option<String>> {
    let f = match dir.open(name) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut f = f.into_std();
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sidecar path is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    (&mut f).take(MAX_SIDECAR + 1).read_to_end(&mut buf)?;
    // Larger than any sidecar we write, or not UTF-8: not ours, whatever its prefix
    // says (an empty text is never recognised as ours, so it is left alone).
    if buf.len() as u64 > MAX_SIDECAR {
        return Ok(Some(String::new()));
    }
    Ok(Some(String::from_utf8(buf).unwrap_or_default()))
}

/// Writes (or updates) the sidecar of `plan`. Blocking file I/O beneath the root:
/// never call inside a database transaction.
pub fn write_sidecar(plan: &SidecarPlan) -> io::Result<Written> {
    let rel = check_rel_path(&plan.location.rel_path)?;
    let (parent, name) = split_rel(rel)?;
    let root = Dir::open_ambient_dir(&plan.location.root, ambient_authority())?;
    let dir = match parent {
        Some(p) => root.open_dir(p)?,
        None => root,
    };
    let existing = read_existing(&dir, name)?;
    let content = render(&plan.curated);
    // Never write what could not be read back as ours (and then never updated).
    if content.len() as u64 > MAX_SIDECAR {
        tracing::warn!(path = %plan.location.display_path().display(), "curated metadata exceeds the sidecar size limit; sidecar not written");
        return Ok(Written::Skipped);
    }
    match &existing {
        Some(text) if !is_ours(text) => return Ok(Written::Foreign),
        Some(text) if *text == content => return Ok(Written::Unchanged),
        None if plan.curated.is_empty() => return Ok(Written::Skipped),
        _ => {}
    }
    // A fresh name per attempt (`.gallery-tmp-…`, swept by reconcile when stale):
    // nothing that might hold another program's file is ever deleted by name.
    let tmp = random_name(".gallery-tmp-")?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let written = dir.open_with(&tmp, &opts).and_then(|f| {
        let mut f = f.into_std();
        f.write_all(content.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = dir.remove_file(&tmp);
        return Err(e);
    }
    if existing.is_some() {
        match replace_own(&dir, &tmp, name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {} // gone meanwhile: create
            other => return other,
        }
    }
    let published =
        match crate::files::rename_no_replace(&dir, Path::new(&tmp), &dir, Path::new(name)) {
            // No RENAME_NOREPLACE (e.g. NFS): a hard link never replaces either.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                dir.hard_link(&tmp, &dir, name).map(|()| {
                    let _ = dir.remove_file(&tmp);
                })
            }
            other => other,
        };
    match published {
        Ok(()) => Ok(Written::Written),
        Err(e) => {
            let _ = dir.remove_file(&tmp);
            if e.kind() == io::ErrorKind::AlreadyExists {
                // A sidecar appeared since the check: someone else's.
                return Ok(Written::Foreign);
            }
            Err(e)
        }
    }
}

/// `prefix` followed by 16 random hex digits.
fn random_name(prefix: &str) -> io::Result<String> {
    let mut raw = [0u8; 8];
    getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
    let suffix: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{prefix}{suffix}"))
}

/// `renameat2(RENAME_EXCHANGE)` of two names in `dir`.
fn exchange(dir: &Dir, a: &str, b: &str) -> io::Result<()> {
    match rustix::fs::renameat_with(dir, a, dir, b, rustix::fs::RenameFlags::EXCHANGE) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the file system cannot exchange names atomically",
            ))
        }
        Err(e) => Err(e.into()),
    }
}

/// Replaces our sidecar `name` with the finished `tmp` without ever destroying a
/// sidecar another program wrote meanwhile: the two names are exchanged atomically and
/// the file that comes back is checked; if it is not ours it is exchanged back. On
/// file systems without `RENAME_EXCHANGE` the sidecar is left as it is.
fn replace_own(dir: &Dir, tmp: &str, name: &str) -> io::Result<Written> {
    match exchange(dir, tmp, name) {
        Ok(()) => {}
        // Our sidecar is gone: `tmp` is kept so the caller can publish it.
        Err(e) if e.kind() == io::ErrorKind::NotFound && dir.exists(tmp) => return Err(e),
        Err(e) => {
            let _ = dir.remove_file(tmp);
            return if e.kind() == io::ErrorKind::Unsupported {
                Ok(Written::Unsupported)
            } else {
                Err(e)
            };
        }
    }
    // `tmp` now names what was at `name`.
    let ours = matches!(read_existing(dir, tmp), Ok(Some(text)) if is_ours(&text));
    if ours {
        let _ = dir.remove_file(tmp);
        return Ok(Written::Written);
    }
    match exchange(dir, tmp, name) {
        Ok(()) => {
            // `tmp` is our new content again.
            let _ = dir.remove_file(tmp);
            Ok(Written::Foreign)
        }
        Err(e) => {
            // Never delete the foreign file: move it to a recovery name that no sweep
            // removes (or, failing that, leave it under the temporary name).
            let kept = random_name(&format!("{name}.foreign-"))
                .and_then(|r| {
                    crate::files::rename_no_replace(dir, Path::new(tmp), dir, Path::new(&r))
                        .map(|()| r)
                })
                .unwrap_or_else(|_| tmp.to_owned());
            tracing::error!(name, kept = %kept, error = %e, "a foreign XMP sidecar appeared during an update and could not be put back; it was kept under another name");
            Err(e)
        }
    }
}

/// Most items kept for a retry after a failed write.
const MAX_PENDING: usize = 1000;

/// Persistent position of the sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepState {
    /// Last change-log sequence number handled.
    pub seq: i64,
    /// During a full pass: the last media id handled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_after: Option<i64>,
    /// Items whose sidecar could not be written (root missing, read-only, full):
    /// retried by every run until they succeed (at most [`MAX_PENDING`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<i64>,
    /// More failures than [`MAX_PENDING`] were seen: a full pass starts at this time
    /// (delayed, so persistently failing roots cost one pass a day, not one per run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_pass_at: Option<Timestamp>,
}

fn load_state(conn: &Connection) -> Result<Option<SweepState>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [STATE_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

fn save_state(conn: &Connection, s: &SweepState, now: Timestamp) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
             updated_at = excluded.updated_at",
        params![STATE_KEY, serde_json::to_string(s)?, now],
    )?;
    Ok(())
}

/// One unit of sweep work: which items to write, and the state after writing them.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepStep {
    /// Plans of the items to write.
    pub plans: Vec<SidecarPlan>,
    /// State to store once they are written.
    pub next: SweepState,
    /// More work is pending right away.
    pub more: bool,
}

/// Decides the next step from the stored state and the change log (read-only).
pub fn next_step(conn: &Connection, now: Timestamp) -> Result<SweepStep> {
    let max_seq: i64 = conn.query_row("SELECT coalesce(max(seq), 0) FROM change_log", [], |r| {
        r.get(0)
    })?;
    let min_seq: Option<i64> =
        conn.query_row("SELECT min(seq) FROM change_log", [], |r| r.get(0))?;
    let mut state = match load_state(conn)? {
        Some(s) => s,
        // First run: everything, then follow the log from here.
        None => SweepState {
            seq: max_seq,
            full_after: Some(0),
            ..SweepState::default()
        },
    };
    // The log was pruned past our position: changes may be lost; start over.
    if state.full_after.is_none() && min_seq.is_some_and(|m| m > state.seq + 1) {
        state = SweepState {
            seq: max_seq,
            full_after: Some(0),
            pending: std::mem::take(&mut state.pending),
            full_pass_at: None,
        };
    }
    // A delayed full pass after too many failures is due.
    if state.full_after.is_none() && state.full_pass_at.is_some_and(|at| at <= now) {
        state.full_after = Some(0);
        state.full_pass_at = None;
    }
    let full_pass_at = state.full_pass_at;
    let tree = TagTree::load(conn)?;
    // Earlier failures are retried by every run.
    let mut plans: Vec<SidecarPlan> = Vec::new();
    for id in &state.pending {
        plans.extend(plan(conn, &tree, MediaId(*id))?);
    }
    let retried: Vec<i64> = state.pending.clone();
    if let Some(after) = state.full_after {
        let ids: Vec<MediaId> = conn
            .prepare("SELECT id FROM media WHERE id > ?1 ORDER BY id LIMIT ?2")?
            .query_map(params![after, BATCH as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let more = ids.len() == BATCH;
        for id in &ids {
            if !retried.contains(&id.0) {
                plans.extend(plan(conn, &tree, *id)?);
            }
        }
        let next = SweepState {
            seq: state.seq,
            full_after: if more { ids.last().map(|m| m.0) } else { None },
            pending: Vec::new(),
            full_pass_at,
        };
        return Ok(SweepStep { plans, next, more });
    }
    let rows: Vec<(i64, String, i64, String)> = conn
        .prepare(
            "SELECT seq, entity, entity_id, op FROM change_log WHERE seq > ?1 \
             ORDER BY seq LIMIT ?2",
        )?
        .query_map(params![state.seq, LOG_BATCH], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let more = rows.len() as i64 == LOG_BATCH;
    let last = rows.last().map_or(state.seq, |r| r.0);
    if rows
        .iter()
        .any(|(_, e, _, op)| e == "tag" && (op == "update" || op == "delete"))
    {
        // A renamed/moved tag changes the paths of every item beneath it.
        return Ok(SweepStep {
            plans,
            next: SweepState {
                seq: last,
                full_after: Some(0),
                pending: Vec::new(),
                full_pass_at: None,
            },
            more: true,
        });
    }
    let mut ids: Vec<i64> = rows
        .iter()
        .filter(|(_, e, _, op)| e == "media" && op != "delete")
        .map(|r| r.2)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        if !retried.contains(&id) {
            plans.extend(plan(conn, &tree, MediaId(id))?);
        }
    }
    Ok(SweepStep {
        plans,
        next: SweepState {
            seq: last,
            full_after: None,
            pending: Vec::new(),
            full_pass_at,
        },
        more,
    })
}

/// Outcome of [`write_all`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteReport {
    /// Sidecars written.
    pub written: usize,
    /// Items whose write failed (to retry).
    pub failed: Vec<i64>,
}

/// Writes the sidecars of a step. Failures are logged and reported per item, so one
/// read-only or missing root neither stalls the sweep nor loses the item.
pub fn write_all(plans: &[SidecarPlan]) -> WriteReport {
    let mut report = WriteReport::default();
    for p in plans {
        match write_sidecar(p) {
            Ok(Written::Written) => report.written += 1,
            Ok(Written::Foreign) => {
                tracing::debug!(path = %p.location.display_path().display(), "foreign XMP sidecar left alone");
            }
            Ok(Written::Unsupported) => {
                tracing::warn!(path = %p.location.display_path().display(), "cannot update the XMP sidecar safely on this file system (no RENAME_EXCHANGE)");
            }
            Ok(Written::Unchanged | Written::Skipped) => {}
            Err(e) => {
                tracing::warn!(path = %p.location.display_path().display(), error = %e, "cannot write the XMP sidecar; will retry");
                report.failed.push(p.media.0);
            }
        }
    }
    report
}

/// Delay of the full pass that recovers failures beyond [`MAX_PENDING`].
const OVERFLOW_PASS_DELAY: Duration = Duration::from_secs(24 * 3600);

/// The state to store after a step whose writes reported `failed`: the first
/// [`MAX_PENDING`] are retried by every run; beyond that a full pass is scheduled a
/// day later (unless one is already scheduled), so no failed item is lost.
pub fn after_writes(mut next: SweepState, failed: &[i64], now: Timestamp) -> SweepState {
    next.pending = failed.iter().copied().take(MAX_PENDING).collect();
    if failed.len() > MAX_PENDING {
        tracing::warn!(
            beyond = failed.len() - MAX_PENDING,
            "too many failed XMP sidecar writes; a full pass retries the rest in a day"
        );
        next.full_pass_at = next
            .full_pass_at
            .or(Some(now.saturating_add(OVERFLOW_PASS_DELAY)));
    }
    next
}

/// Persists `next` (call inside the completing transaction).
pub fn commit_step(conn: &Connection, next: &SweepState, now: Timestamp) -> Result<()> {
    save_state(conn, next, now)
}

/// Payload of the sweep job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct XmpPayload {}

fn sweep_job(at: Timestamp) -> NewJob {
    NewJob {
        kind: KIND.into(),
        key: "sweep".into(),
        payload: serde_json::json!({}),
        priority: priority::BACKFILL,
        run_after: Some(at),
        max_attempts: 100_000,
    }
}

/// The `xmp_sidecar` sweep.
#[derive(Debug, Clone, Copy, Default)]
pub struct XmpJob;

impl JobHandler for XmpJob {
    const KIND: &'static str = KIND;
    type Payload = XmpPayload;

    async fn run(
        &self,
        ctx: JobContext,
        _payload: XmpPayload,
    ) -> std::result::Result<(), JobError> {
        let now0 = ctx.now();
        let step =
            ctx.db()
                .read(move |tx| next_step(tx, now0))
                .await
                .map_err(|e: crate::Error| JobError::Retry {
                    message: e.to_string(),
                    after: None,
                })?;
        let plans = step.plans.clone();
        let report = ctx
            .cpu()
            .run(move || write_all(&plans))
            .await
            .map_err(|e| JobError::Retry {
                message: e.to_string(),
                after: None,
            })?;
        if report.written > 0 {
            tracing::debug!(written = report.written, "XMP sidecars written");
        }
        let now = ctx.now();
        let at = if step.more {
            now
        } else {
            now.saturating_add(IDLE)
        };
        let next = after_writes(step.next, &report.failed, now);
        ctx.complete_with(move |tx| -> std::result::Result<(), crate::Error> {
            commit_step(tx, &next, now)?;
            jobs::enqueue(tx, &sweep_job(at), now)?;
            Ok(())
        })
        .await
        .map_err(|e| JobError::Retry {
            message: e.to_string(),
            after: None,
        })?;
        Ok(())
    }
}

/// Registers the sweep when sidecars are enabled.
pub fn register_handlers(engine: &mut JobEngine, enabled: bool) {
    if enabled {
        engine.register(XmpJob, KindConfig::default());
    }
}

/// Schedules the sweep (start-up, inside a write) when enabled.
pub fn schedule(conn: &Connection, enabled: bool, now: Timestamp) -> Result<()> {
    if enabled {
        jobs::enqueue(conn, &sweep_job(now), now)?;
    }
    Ok(())
}
