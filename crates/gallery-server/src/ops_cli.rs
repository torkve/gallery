//! `gallery import`, `gallery backup`, `gallery jobs …`, `gallery root move`.
//!
//! These commands open `gallery.db` directly, following the precedent of
//! `gallery user …` (see [`crate::user_cli`]), instead of the unix admin socket of
//! DESIGN.md §4.1. That is safe while `serve` runs because:
//!
//! * `backup` only reads (the SQLite backup API on its own connection);
//! * `jobs retry|cancel` are single guarded `UPDATE`s that race safely with the
//!   engine's claims; the server picks re-queued jobs up at its next idle poll (≤ 60 s;
//!   its in-process notifier cannot be reached from another process);
//! * `import` coordinates with a running server through the database, not memory:
//!   `ingest_journal` is `UNIQUE(sha256)` and `UNIQUE(root_id, rel_path)`, placement is a
//!   no-replace rename, every decision is re-taken inside the commit transaction, and
//!   each process holds its own instance lock, so neither recovers the other's
//!   in-flight placements. Follow-up jobs it enqueues are run by the server's engine.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;

use gallery_db::{Db, DbOptions};
use gallery_library::ingest::cli::FileOutcome;
use gallery_types::{JobId, Timestamp};

use crate::cli::{JobsCommand, RootCommand};
use crate::config::Config;
use crate::migrations;

fn open(config: &Config, now: Timestamp) -> anyhow::Result<Db> {
    std::fs::create_dir_all(&config.paths.data_dir)
        .with_context(|| format!("creating {}", config.paths.data_dir.display()))?;
    // Never migrate beneath a running server (see `crate::instance`).
    let _migration_guard = crate::instance::ensure_no_migration_under_server(config)?;
    let mut options = DbOptions::new(config.paths.database());
    options.readers = 1;
    Db::open(&options, &migrations(), now).context("opening the database")
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the runtime")
}

/// `gallery import <paths>`. Returns the number of files that failed.
pub fn import(config: &Config, paths: &[PathBuf], out: &mut dyn Write) -> anyhow::Result<usize> {
    let db = open(config, Timestamp::now())?;
    let ingest = crate::ingest_setup::ingest_service(config, db.clone())?;
    let rt = runtime()?;
    let report = rt.block_on(async {
        ingest
            .recover(Timestamp::now())
            .await
            .context("recovering interrupted imports")?;
        ingest
            .import_paths(paths, &Timestamp::now)
            .await
            .context("importing")
    })?;
    let (mut imported, mut duplicates, mut present) = (0, 0, 0);
    for (path, outcome) in &report.files {
        let line = match outcome {
            FileOutcome::Imported(m) => {
                imported += 1;
                format!("imported   {} → media {m}", path.display())
            }
            FileOutcome::Duplicate(m) => {
                duplicates += 1;
                format!("duplicate  {} = media {m}", path.display())
            }
            FileOutcome::AlreadyInLibrary => {
                present += 1;
                format!("present    {}", path.display())
            }
            FileOutcome::Failed(e) => format!("FAILED     {}: {e}", path.display()),
        };
        writeln!(out, "{line}")?;
    }
    writeln!(
        out,
        "\n{imported} imported, {duplicates} duplicates, {present} already in the library, {} failed",
        report.failures()
    )?;
    Ok(report.failures())
}

/// `gallery backup [--dest DIR]`.
pub fn backup(config: &Config, dest: Option<PathBuf>, out: &mut dyn Write) -> anyhow::Result<()> {
    let now = Timestamp::now();
    let db = open(config, now)?;
    let dir = dest.unwrap_or_else(|| crate::ingest_setup::backup_dir(config));
    let rt = runtime()?;
    let report = rt
        .block_on(db.backup(&dir, now))
        .with_context(|| format!("backing up into {}", dir.display()))?;
    if !report.integrity_ok {
        anyhow::bail!(
            "the copy failed its integrity check; kept as {}",
            report.path.display()
        );
    }
    writeln!(out, "{} ({} bytes)", report.path.display(), report.bytes)?;
    // Same retention as the scheduled backup (`backup.retention_days`).
    let retention = config.backup.retention_days;
    let deleted = gallery_db::backup::prune_backups(&dir, retention, now)
        .with_context(|| format!("pruning old backups in {}", dir.display()))?;
    for path in &deleted {
        writeln!(out, "pruned {}", path.display())?;
    }
    Ok(())
}

/// `gallery jobs list|retry|cancel`.
pub fn jobs(config: &Config, command: JobsCommand, out: &mut dyn Write) -> anyhow::Result<()> {
    let now = Timestamp::now();
    let db = open(config, now)?;
    match command {
        JobsCommand::List { state, kind } => {
            let state = match state.as_deref() {
                Some(s) => Some(
                    crate::jobs_admin::parse_state(s)
                        .with_context(|| format!("unknown job state {s:?}"))?,
                ),
                None => None,
            };
            let q = gallery_types::api::admin::JobsQuery {
                state,
                kind,
                limit: Some(200),
                cursor: None,
            };
            let filtered = q.state.is_some() || q.kind.is_some();
            let r = runtime()?
                .block_on(db.read(move |tx| crate::jobs_admin::list(tx, &q)))
                .context("listing jobs")?;
            writeln!(
                out,
                "{:<20} {:>8} {:>8} {:>8} {:>10}",
                "KIND", "QUEUED", "RUNNING", "FAILED", "DONE"
            )?;
            for k in &r.summary {
                writeln!(
                    out,
                    "{:<20} {:>8} {:>8} {:>8} {:>10}",
                    k.kind, k.queued, k.running, k.failed, k.done
                )?;
            }
            if filtered {
                writeln!(out)?;
                for j in &r.items {
                    writeln!(
                        out,
                        "{:>8} {:<16} {:<24} {:<9} attempts={} {}",
                        j.id,
                        j.kind,
                        j.key,
                        j.state,
                        j.attempts,
                        j.error.as_deref().unwrap_or("")
                    )?;
                }
            }
        }
        JobsCommand::Retry { id, kind } => {
            let n = db
                .write_blocking(move |tx| match id {
                    Some(id) => crate::jobs_admin::retry_one(tx, JobId(id), now)
                        .map(usize::from)
                        .map_err(gallery_db::Error::from),
                    None => crate::jobs_admin::retry(tx, None, kind.as_deref(), now)
                        .map_err(gallery_db::Error::from),
                })
                .context("re-queueing jobs")?;
            writeln!(out, "{n} job(s) re-queued")?;
        }
        JobsCommand::Reconcile => {
            let id = db
                .write_blocking(move |tx| gallery_library::ingest::jobs::request_reconcile(tx, now))
                .context("queueing the reconcile")?;
            writeln!(out, "reconcile queued (job {id})")?;
        }
        JobsCommand::Cancel { id } => {
            let done = db
                .write_blocking(move |tx| {
                    crate::jobs_admin::cancel(tx, JobId(id), now).map_err(gallery_db::Error::from)
                })
                .context("cancelling the job")?;
            if !done {
                anyhow::bail!("job {id} is not queued");
            }
            writeln!(out, "job {id} cancelled")?;
        }
    }
    Ok(())
}

/// Whether a gallery process (server or `gallery import`) holds an instance lock in
/// one of the staging directories `config` may use (the configured one and the
/// default `<root>/.gallery-staging` of each root path involved).
fn running_instance(config: &Config, extra_roots: &[&std::path::Path]) -> Option<PathBuf> {
    let mut dirs = vec![crate::ingest_setup::staging_dir(config)];
    dirs.extend(extra_roots.iter().map(|r| r.join(".gallery-staging")));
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

/// `gallery root list|move`.
pub fn root(config: &Config, command: RootCommand, out: &mut dyn Write) -> anyhow::Result<()> {
    let now = Timestamp::now();
    match command {
        RootCommand::List => {
            let db = open(config, now)?;
            let rows = runtime()?
                .block_on(
                    db.read(|tx| -> gallery_db::Result<Vec<(i64, String, String)>> {
                        let mut stmt =
                            tx.prepare("SELECT id, kind, path FROM roots ORDER BY id")?;
                        let rows = stmt
                            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                            .collect::<gallery_db::rusqlite::Result<_>>()?;
                        Ok(rows)
                    }),
                )
                .context("listing roots")?;
            for (id, kind, path) in rows {
                writeln!(out, "{id:>4} {kind:<10} {path}")?;
            }
        }
        RootCommand::Move { old, new } => {
            if !new.is_dir() {
                anyhow::bail!(
                    "{} is not a directory (move the files first)",
                    new.display()
                );
            }
            if let Some(staging) = running_instance(config, &[&old, &new]) {
                anyhow::bail!(
                    "a gallery process is running (instance lock in {}); stop the server first",
                    staging.display()
                );
            }
            let db = open(config, now)?;
            let (o, n) = (old.clone(), new.clone());
            let moved = db
                .write_blocking(move |tx| gallery_library::roots::move_root(tx, &o, &n))
                .with_context(|| format!("moving root {} to {}", old.display(), new.display()))?;
            writeln!(out, "root {} → {}", old.display(), new.display())?;
            for (_, from, to) in &moved.nested {
                writeln!(out, "root {} → {}", from.display(), to.display())?;
            }
            if moved.dropped_empty.is_some() {
                writeln!(
                    out,
                    "(dropped the empty root already registered at {})",
                    new.display()
                )?;
            }
            if !config.library.roots.iter().any(|r| r == &new) {
                writeln!(
                    out,
                    "note: library.roots in the configuration does not list {} yet",
                    new.display()
                )?;
            }
        }
    }
    Ok(())
}
