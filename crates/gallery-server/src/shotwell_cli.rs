//! `gallery import-shotwell`: maps a Shotwell `photo.db` into `gallery.db`
//! (DESIGN.md §5, runbook in docs/IMPORT.md).
//!
//! The command opens `gallery.db` directly, like `gallery user`: the database is in WAL
//! mode, the importer writes in short chunked transactions, and the running server keeps
//! no library data in memory that the writes could contradict. `--dry-run` never opens
//! `gallery.db` for writing: it imports into a private copy in the system temp directory
//! and deletes it.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;

use gallery_library::import::shotwell::{self, ImportConfig, ImportReport, PathMapping, Progress};
use gallery_types::Timestamp;

use crate::config::Config;
use crate::migrations;

/// Arguments of `gallery import-shotwell`.
#[derive(Debug, Clone, Default)]
pub struct ImportArgs {
    /// `--db`.
    pub db: Option<PathBuf>,
    /// `--dry-run`.
    pub dry_run: bool,
    /// `--path-map FROM=TO`, in addition to `import.path_map`.
    pub path_map: Vec<String>,
    /// `--timezone`, overriding `import.shotwell_timezone`.
    pub timezone: Option<String>,
    /// `--report out.json`.
    pub report: Option<PathBuf>,
}

/// Builds the importer settings from the configuration and the command line.
pub fn import_config(config: &Config, args: &ImportArgs) -> anyhow::Result<ImportConfig> {
    let mut path_map: Vec<PathMapping> = config
        .import
        .path_map
        .iter()
        .map(|e| PathMapping {
            from: e.from.clone(),
            to: e.to.clone(),
        })
        .collect();
    for m in &args.path_map {
        path_map.push(
            m.parse::<PathMapping>()
                .map_err(|e| anyhow::anyhow!("--path-map: {e}"))?,
        );
    }
    Ok(ImportConfig {
        library_roots: config.library.roots.clone(),
        path_map,
        timezone: args
            .timezone
            .clone()
            .or_else(|| config.import.shotwell_timezone.clone()),
        ..ImportConfig::default()
    })
}

/// Runs the import (or the dry run) and prints the summary on `out`; progress goes to
/// stderr. Returns the report.
pub fn run(
    config: &Config,
    args: &ImportArgs,
    now: Timestamp,
    out: &mut dyn Write,
) -> anyhow::Result<ImportReport> {
    let db = args
        .db
        .clone()
        .or_else(|| config.import.shotwell_db.clone())
        .context("no Shotwell database given: pass --db <photo.db> or set import.shotwell_db")?;
    let settings = import_config(config, args)?;
    eprintln!("reading {} …", db.display());
    let prepared = shotwell::prepare(&db, &settings)?;
    let mut last_phase = "";
    let mut progress = |p: Progress| {
        let step = (p.total / 20).max(1);
        if p.phase != last_phase || p.done == p.total || p.done % step < settings.chunk_size {
            eprintln!("  {}: {}/{}", p.phase, p.done, p.total);
            last_phase = p.phase;
        }
    };
    let report = if args.dry_run {
        shotwell::dry_run(
            &prepared,
            &config.paths.database(),
            &migrations(),
            &std::env::temp_dir(),
            now,
            &mut progress,
        )?
    } else {
        std::fs::create_dir_all(&config.paths.data_dir)
            .with_context(|| format!("creating {}", config.paths.data_dir.display()))?;
        // Never migrate beneath a running server (see `crate::instance`).
        let _migration_guard = crate::instance::ensure_no_migration_under_server(config)?;
        let mut conn = gallery_db::open_connection(
            &config.paths.database(),
            gallery_db::Access::ReadWrite,
            Duration::from_secs(5),
        )
        .context("opening gallery.db")?;
        gallery_db::migrate(&mut conn, &migrations(), now).context("migrating gallery.db")?;
        let report = shotwell::apply(&mut conn, &prepared, now, &mut progress)?;
        // Served by `GET /admin/import-report` (DESIGN.md §11.1); a failure here does
        // not undo the import, so it is reported, not returned.
        if let Err(e) = store_report(&conn, &report, now) {
            eprintln!("warning: cannot store the import report in gallery.db: {e}");
        }
        report
    };
    out.write_all(report.summary().as_bytes())?;
    if let Some(path) = &args.report {
        let file =
            std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        serde_json::to_writer_pretty(std::io::BufWriter::new(file), &report)
            .with_context(|| format!("writing {}", path.display()))?;
        writeln!(out, "full report written to {}", path.display())?;
    }
    Ok(report)
}

/// `settings` key of the last import's report.
const REPORT_KEY: &str = "shotwell.import_report";

/// Stores the report of a (non-dry-run) import for `GET /admin/import-report`,
/// replacing the previous one.
pub fn store_report(
    conn: &gallery_db::rusqlite::Connection,
    report: &ImportReport,
    now: Timestamp,
) -> anyhow::Result<()> {
    let value = gallery_types::api::admin::ImportReportResponse {
        finished_at: now,
        summary: report.summary(),
        report: serde_json::to_value(report)?,
    };
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
             updated_at = excluded.updated_at",
        gallery_db::rusqlite::params![REPORT_KEY, serde_json::to_string(&value)?, now],
    )?;
    Ok(())
}

/// The stored report of the last import, if any.
pub fn stored_report(
    conn: &gallery_db::rusqlite::Connection,
) -> gallery_db::Result<Option<gallery_types::api::admin::ImportReportResponse>> {
    use gallery_db::rusqlite::OptionalExtension;
    let json: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [REPORT_KEY],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|j| serde_json::from_str(&j))
        .transpose()
        .map_err(gallery_db::Error::from)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/shotwell")
            .join(name);
        std::fs::read_to_string(&p).unwrap()
    }

    fn setup() -> (tempfile::TempDir, Config, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let photo_db = dir.path().join("photo.db");
        let conn = rusqlite::Connection::open(&photo_db).unwrap();
        conn.execute_batch(&fixture("schema20.sql")).unwrap();
        conn.execute_batch(&fixture("data20.sql")).unwrap();
        drop(conn);
        let config = Config::for_tests(dir.path());
        (dir, config, photo_db)
    }

    #[test]
    fn missing_timezone_is_a_clear_error() {
        let (_dir, config, db) = setup();
        let args = ImportArgs {
            db: Some(db),
            ..ImportArgs::default()
        };
        let err = run(
            &config,
            &args,
            Timestamp::from_unix_secs(1_764_400_000),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("shotwell_timezone"), "{err:#}");
        assert!(!config.paths.database().exists());
    }

    #[test]
    fn dry_run_then_real_run_with_faces() {
        let (dir, mut config, db) = setup();
        config.import.shotwell_timezone = Some("Europe/Moscow".into());
        let report_path = dir.path().join("report.json");
        let mut args = ImportArgs {
            db: Some(db),
            dry_run: true,
            path_map: vec![format!(
                "/srv/photos={}",
                dir.path().join("library").display()
            )],
            report: Some(report_path.clone()),
            ..ImportArgs::default()
        };
        let now = Timestamp::from_unix_secs(1_764_400_000);
        let mut out = Vec::new();
        let dry = run(&config, &args, now, &mut out).unwrap();
        assert!(dry.dry_run);
        assert!(
            !config.paths.database().exists(),
            "dry run creates no gallery.db"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("DRY RUN"), "{text}");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
        assert_eq!(json["dry_run"], true);
        assert_eq!(json["counts"]["photos"]["read"], 16);

        args.dry_run = false;
        let real = run(&config, &args, now, &mut Vec::new()).unwrap();
        assert_eq!(real.counts.photos.inserted, dry.counts.photos.inserted);
        assert_eq!(real.counts.faces.inserted, 4);
        assert_eq!(real.unmapped.len(), dry.unmapped.len());
        let conn = rusqlite::Connection::open(config.paths.database()).unwrap();
        let faces: i64 = conn
            .query_row(
                "SELECT count(*) FROM faces WHERE source = 'shotwell'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(faces, 4);
        // Every photo is offline: no file exists in this test.
        let offline: i64 = conn
            .query_row("SELECT count(*) FROM media WHERE offline = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(offline, 19);
    }

    #[test]
    fn bad_path_map_is_rejected() {
        let (_dir, config, db) = setup();
        let args = ImportArgs {
            db: Some(db),
            path_map: vec!["relative=/x".into()],
            timezone: Some("UTC".into()),
            ..ImportArgs::default()
        };
        assert!(import_config(&config, &args).is_err());
    }
}
