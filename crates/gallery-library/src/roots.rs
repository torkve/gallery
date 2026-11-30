//! Library roots (`roots`): media paths are stored relative to a root.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::{RootId, Timestamp};

use crate::error::{Error, Result};

/// `roots.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// A library root receiving and holding media.
    Library,
    /// The server trash directory.
    Trash,
    /// An extra directory holding companion files (Shotwell developments outside the
    /// library tree).
    Companion,
}

impl RootKind {
    /// Database spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Trash => "trash",
            Self::Companion => "companion",
        }
    }
}

/// Returns the id of the root with `path`, inserting it when missing. `path` must be
/// absolute and valid UTF-8.
pub fn ensure_root(
    conn: &Connection,
    path: &Path,
    kind: RootKind,
    now: Timestamp,
) -> Result<RootId> {
    let text = path
        .to_str()
        .filter(|p| path.is_absolute() && !p.is_empty())
        .ok_or_else(|| {
            Error::invalid(
                "root",
                format!("{} is not an absolute UTF-8 path", path.display()),
            )
        })?;
    if let Some(id) = conn
        .query_row("SELECT id FROM roots WHERE path = ?1", [text], |r| r.get(0))
        .optional()?
    {
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO roots (path, kind, created_at) VALUES (?1, ?2, ?3)",
        params![text, kind.as_str(), now],
    )?;
    Ok(RootId(conn.last_insert_rowid()))
}

/// Absolute path of a root.
pub fn root_path(conn: &Connection, id: RootId) -> Result<PathBuf> {
    let p: String = conn
        .query_row("SELECT path FROM roots WHERE id = ?1", [id], |r| r.get(0))
        .optional()?
        .ok_or(Error::NotFound("root"))?;
    Ok(PathBuf::from(p))
}

/// What [`move_root`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedRoot {
    /// The root that was renamed.
    pub id: RootId,
    /// Roots nested below the old path (companion directories inside the library
    /// tree) that moved along: `(id, old path, new path)`.
    pub nested: Vec<(RootId, PathBuf, PathBuf)>,
    /// An empty root already registered at the new path (created by a server that
    /// was started with the new configuration before the move) that was dropped.
    pub dropped_empty: Option<RootId>,
}

fn utf8_abs<'a>(field: &'static str, p: &'a Path) -> Result<&'a str> {
    p.to_str()
        .filter(|s| p.is_absolute() && s.len() > 1)
        .ok_or_else(|| {
            Error::invalid(
                field,
                format!("{} is not an absolute UTF-8 path", p.display()),
            )
        })
}

fn trim_slash(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    if t.is_empty() { "/" } else { t }
}

fn root_in_use(conn: &Connection, id: RootId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media WHERE root_id = ?1 \
             UNION ALL SELECT 1 FROM media_files WHERE root_id = ?1 \
             UNION ALL SELECT 1 FROM ingest_journal WHERE root_id = ?1 LIMIT 1",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Re-points the root registered at `old` (and every root nested below it) to `new`,
/// so a library moved or mounted elsewhere keeps its items instead of being
/// re-imported (DESIGN.md §4.1 "the library can be moved"). Media paths are relative
/// to their root, so nothing else changes. Refused when `old` is not a root, when a
/// non-empty root already exists at `new` (or at a nested target), or while imports
/// into the moved roots are in flight (`ingest_journal`). Never touches the file
/// system. Run in one write transaction.
pub fn move_root(conn: &Connection, old: &Path, new: &Path) -> Result<MovedRoot> {
    let old_s = trim_slash(utf8_abs("old", old)?).to_owned();
    let new_s = trim_slash(utf8_abs("new", new)?).to_owned();
    if old_s == new_s {
        return Err(Error::invalid("new", "the new path equals the old one"));
    }
    if new_s.starts_with(&format!("{old_s}/")) || old_s.starts_with(&format!("{new_s}/")) {
        return Err(Error::invalid(
            "new",
            "the new path must not lie inside the old root or contain it",
        ));
    }
    let id: RootId = conn
        .query_row("SELECT id FROM roots WHERE path = ?1", [&old_s], |r| {
            r.get(0)
        })
        .optional()?
        .ok_or_else(|| Error::invalid("old", format!("{old_s} is not a registered root")))?;
    // Roots nested below the old path move along.
    let prefix = format!("{old_s}/");
    let nested: Vec<(RootId, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, path FROM roots WHERE substr(path, 1, length(?1)) = ?1 ORDER BY id",
        )?;
        stmt.query_map([&prefix], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut moves: Vec<(RootId, String, String)> = vec![(id, old_s.clone(), new_s.clone())];
    for (nid, path) in &nested {
        let rest = &path[old_s.len()..];
        moves.push((*nid, path.clone(), format!("{new_s}{rest}")));
    }
    let journal_busy = |rid: RootId| -> Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM ingest_journal WHERE root_id = ?1 LIMIT 1",
                [rid],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    let mut dropped_empty = None;
    for (rid, _, target) in &moves {
        if journal_busy(*rid)? {
            return Err(Error::Conflict(
                "imports into this root are in flight; let them finish (start and stop the server once) and retry"
                    .into(),
            ));
        }
        let existing: Option<RootId> = conn
            .query_row("SELECT id FROM roots WHERE path = ?1", [target], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(e) = existing {
            if root_in_use(conn, e)? {
                return Err(Error::Conflict(format!(
                    "{target} is already a root with media; it cannot take over another root"
                )));
            }
            conn.execute("DELETE FROM roots WHERE id = ?1", [e])?;
            if *rid == id {
                dropped_empty = Some(e);
            }
        }
    }
    for (rid, _, target) in &moves {
        conn.execute(
            "UPDATE roots SET path = ?2 WHERE id = ?1",
            params![rid, target],
        )?;
    }
    Ok(MovedRoot {
        id,
        nested: moves
            .into_iter()
            .skip(1)
            .map(|(rid, from, to)| (rid, PathBuf::from(from), PathBuf::from(to)))
            .collect(),
        dropped_empty,
    })
}

/// Start-up check for a library that was moved without `gallery root move`: library
/// roots registered in the database that are neither configured nor present on disk,
/// paired with configured roots the database does not know (or knows only as an empty
/// root). Each pair is a likely `gallery root move OLD NEW`.
pub fn moved_root_hints(
    conn: &Connection,
    configured: &[PathBuf],
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let configured: Vec<String> = configured
        .iter()
        .filter_map(|p| p.to_str().map(|s| trim_slash(s).to_owned()))
        .collect();
    let rows: Vec<(RootId, String)> = {
        let mut stmt =
            conn.prepare("SELECT id, path FROM roots WHERE kind = 'library' ORDER BY id")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut new_candidates = Vec::new();
    for c in &configured {
        match rows.iter().find(|(_, p)| p == c) {
            None => new_candidates.push(c.clone()),
            Some((id, _)) if !root_in_use(conn, *id)? => new_candidates.push(c.clone()),
            Some(_) => {}
        }
    }
    let mut hints = Vec::new();
    for (id, path) in &rows {
        if configured.contains(path) || !root_in_use(conn, *id)? {
            continue;
        }
        if Path::new(path).exists() {
            continue;
        }
        for c in &new_candidates {
            hints.push((PathBuf::from(path), PathBuf::from(c)));
        }
    }
    Ok(hints)
}
