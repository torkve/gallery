//! Builds synthetic Shotwell databases from `tests/fixtures/shotwell/*.sql`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use shotwell_import::{Issue, IssueKind, ReadOptions, ReadOutcome, Severity, read_library};

/// A scratch directory under Cargo's per-target temp dir, removed on drop.
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("shotwell-import-tests")
            .join(format!("{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        if let Err(err) = std::fs::create_dir_all(&path) {
            panic!("cannot create {}: {err}", path.display());
        }
        Self { path }
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn fixture_sql(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/shotwell")
        .join(name);
    match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) => panic!("cannot read {}: {err}", path.display()),
    }
}

/// Creates `<dir>/photo.db` by running the given SQL scripts in order.
pub fn build_db(dir: &TempDir, scripts: &[&str]) -> PathBuf {
    let db = dir.join("photo.db");
    let conn = match rusqlite::Connection::open(&db) {
        Ok(c) => c,
        Err(err) => panic!("cannot create fixture db: {err}"),
    };
    for script in scripts {
        if let Err(err) = conn.execute_batch(script) {
            panic!("fixture SQL failed: {err}");
        }
    }
    if let Err((_, err)) = conn.close() {
        panic!("cannot close fixture db: {err}");
    }
    db
}

pub fn schema20_db(dir: &TempDir) -> PathBuf {
    build_db(
        dir,
        &[&fixture_sql("schema20.sql"), &fixture_sql("data20.sql")],
    )
}

pub fn schema24_db(dir: &TempDir) -> PathBuf {
    build_db(
        dir,
        &[&fixture_sql("schema24.sql"), &fixture_sql("data24.sql")],
    )
}

pub fn options(dir: &TempDir) -> ReadOptions {
    let temp = dir.join("snapshots");
    if let Err(err) = std::fs::create_dir_all(&temp) {
        panic!("cannot create {}: {err}", temp.display());
    }
    ReadOptions {
        library_root: Some(PathBuf::from("/srv/photos")),
        temp_dir: Some(temp),
        ..ReadOptions::default()
    }
}

pub fn read(db: &Path, opts: &ReadOptions) -> ReadOutcome {
    match read_library(db, opts) {
        Ok(o) => o,
        Err(err) => panic!("read_library failed: {err}"),
    }
}

/// Issues of `kind` about `table`/`row`.
pub fn issues<'a>(
    outcome: &'a ReadOutcome,
    kind: IssueKind,
    table: &str,
    row: Option<i64>,
) -> Vec<&'a Issue> {
    outcome
        .report
        .issues
        .iter()
        .filter(|i| i.kind == kind && i.table == table && i.row_id == row)
        .collect()
}

pub fn has_issue(
    outcome: &ReadOutcome,
    severity: Severity,
    kind: IssueKind,
    table: &str,
    row: Option<i64>,
) -> bool {
    issues(outcome, kind, table, row)
        .iter()
        .any(|i| i.severity == severity)
}
