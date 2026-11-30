//! `gallery import <paths>`: imports files and directory trees.
//!
//! A file outside the library roots is copied into staging (hashed while copying; the
//! source is never modified or removed) and goes through the normal pipeline; a file
//! already inside a root is imported in place. Directories are walked for files with
//! media extensions; dot-entries are skipped.

use std::path::{Path, PathBuf};

use gallery_types::client_meta::ClientMeta;
use gallery_types::{MediaId, Timestamp};

use super::error::{IngestError, IngestResult};
use super::reconcile::is_media_name;
use super::{Committed, Ingest, Origin, StagedFile};
use crate::files::FileLocation;

/// Outcome of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOutcome {
    /// Imported as a new item (or attached).
    Imported(MediaId),
    /// Identical content was already in the library.
    Duplicate(MediaId),
    /// Already a library file at this path.
    AlreadyInLibrary,
    /// Not imported (unsupported, ignored, error).
    Failed(String),
}

/// Outcome of a whole run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Per file, in the order found (stills are processed before videos).
    pub files: Vec<(PathBuf, FileOutcome)>,
}

impl ImportReport {
    /// Files that failed.
    pub fn failures(&self) -> usize {
        self.files
            .iter()
            .filter(|(_, o)| matches!(o, FileOutcome::Failed(_)))
            .count()
    }
}

/// A walk result: a file to import, or a path that could not be read (reported as a
/// failure of that path; the rest of the walk continues).
type Found = (PathBuf, Option<String>);

fn collect(path: &Path, out: &mut Vec<Found>, explicit: bool) {
    let mut fail = |e: String| out.push((path.to_path_buf(), Some(e)));
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => return fail(e.to_string()),
    };
    if meta.is_dir() {
        let mut entries = Vec::new();
        match std::fs::read_dir(path) {
            Ok(rd) => {
                for e in rd {
                    match e {
                        Ok(e) => entries.push(e),
                        Err(e) => fail(format!("reading directory: {e}")),
                    }
                }
            }
            Err(e) => return fail(format!("reading directory: {e}")),
        }
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if e.file_name().to_str().is_some_and(|n| n.starts_with('.')) {
                continue;
            }
            collect(&e.path(), out, false);
        }
    } else if meta.is_file() {
        let media = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_media_name);
        if explicit || media {
            out.push((path.to_path_buf(), None));
        }
    }
}

fn mtime_of(meta: &std::fs::Metadata) -> Option<Timestamp> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .map(Timestamp::from_unix_ms)
}

impl Ingest {
    /// Imports `paths` (files or directories). Per-file failures — including a missing
    /// input or an unreadable directory — are reported, not fatal; `now` is read for
    /// every file.
    pub async fn import_paths(
        &self,
        paths: &[PathBuf],
        now: &(dyn Fn() -> Timestamp + Sync),
    ) -> IngestResult<ImportReport> {
        let mut files = Vec::new();
        for p in paths {
            let p2 = p.clone();
            let found = tokio::task::spawn_blocking(move || {
                let mut found = Vec::new();
                collect(&p2, &mut found, true);
                found
            })
            .await
            .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
            files.extend(found);
        }
        let roots: Vec<(gallery_types::RootId, PathBuf)> = self
            .roots()
            .await?
            .iter()
            .map(|(id, p)| (*id, std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
            .collect();
        // Stills first, so that a Live Photo movie joins its still; the report keeps
        // the walk order.
        let mut order: Vec<usize> = (0..files.len()).collect();
        order.sort_by_key(|&i| {
            files[i]
                .0
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(super::reconcile::is_video_name)
        });
        let mut outcomes: Vec<Option<FileOutcome>> = files.iter().map(|_| None).collect();
        for i in order {
            let (f, walk_error) = &files[i];
            outcomes[i] = Some(match walk_error {
                Some(e) => FileOutcome::Failed(e.clone()),
                None => match self.import_one(f, &roots, now).await {
                    Ok(o) => o,
                    Err(e) => FileOutcome::Failed(e.to_string()),
                },
            });
        }
        let mut report = ImportReport::default();
        for ((f, _), outcome) in files.into_iter().zip(outcomes) {
            if let Some(o) = outcome {
                report.files.push((f, o));
            }
        }
        Ok(report)
    }

    async fn import_one(
        &self,
        path: &Path,
        roots: &[(gallery_types::RootId, PathBuf)],
        now: &(dyn Fn() -> Timestamp + Sync),
    ) -> IngestResult<FileOutcome> {
        let canonical = std::fs::canonicalize(path)?;
        let meta = std::fs::metadata(&canonical)?;
        let mtime = mtime_of(&meta);
        // Inside a library root: import in place.
        for (root_id, root) in roots {
            let Ok(rel) = canonical.strip_prefix(root) else {
                continue;
            };
            let Some(rel) = rel.to_str().map(str::to_owned) else {
                return Err(IngestError::invalid("paths", "path is not valid UTF-8"));
            };
            crate::files::check_rel_path(&rel)?;
            let (rid, r) = (*root_id, rel.clone());
            let taken = self
                .db()
                .read(move |tx| super::commit::path_taken(tx, rid, &r))
                .await?;
            if taken {
                return Ok(FileOutcome::AlreadyInLibrary);
            }
            let loc = FileLocation {
                root: root.clone(),
                rel_path: rel,
            };
            let l = loc.clone();
            let digests = self
                .cpu()
                .run(move || crate::files::open_beneath(&l).and_then(super::hash::hash_reader))
                .await??;
            return Ok(
                match self
                    .import_in_place(*root_id, &loc, digests, mtime, Origin::Cli, now())
                    .await?
                {
                    Committed::Imported(m) => FileOutcome::Imported(m),
                    Committed::Duplicate(m) => FileOutcome::Duplicate(m),
                },
            );
        }
        // Outside: copy into staging (never touching the source), then import.
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| IngestError::invalid("paths", "file name is not valid UTF-8"))?
            .to_owned();
        let mut raw = [0u8; 12];
        getrandom::fill(&mut raw)
            .map_err(|e| IngestError::Io(std::io::Error::other(e.to_string())))?;
        let tmp: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let staged = self.config().staging_dir.join(format!("cli-{tmp}.part"));
        let (src, dst) = (canonical.clone(), staged.clone());
        let digests = self
            .cpu()
            .run(move || -> std::io::Result<super::Digests> {
                use std::os::unix::fs::OpenOptionsExt;
                let input = std::fs::File::open(&src)?;
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&dst)?;
                let r = super::hash::copy_hashed(input, &mut out);
                if r.is_err() {
                    let _ = std::fs::remove_file(&dst);
                }
                r
            })
            .await??;
        let file = StagedFile {
            path: staged.clone(),
            digests,
            file_name: name,
            mtime,
            client_meta: ClientMeta::default(),
        };
        match self.import_staged(&file, Origin::Cli, now()).await {
            Ok(Committed::Imported(m)) => Ok(FileOutcome::Imported(m)),
            Ok(Committed::Duplicate(m)) => Ok(FileOutcome::Duplicate(m)),
            Err(e) => {
                let _ = std::fs::remove_file(&staged);
                Err(e)
            }
        }
    }
}
