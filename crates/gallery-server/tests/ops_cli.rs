//! `gallery import`, `gallery backup`, `gallery jobs …` against a temp configuration.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use gallery_media::fixtures::{self, ExifSpec};
use gallery_server::cli::JobsCommand;
use gallery_server::config::Config;
use gallery_server::ops_cli;

fn config(dir: &std::path::Path) -> Config {
    let mut c = Config::for_tests(dir);
    c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
    c.uploads.min_free_mb = 0;
    c
}

fn run_jobs(c: &Config, cmd: JobsCommand) -> String {
    let mut out = Vec::new();
    ops_cli::jobs(c, cmd, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn import_backup_and_jobs_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let c = config(&dir);
    let src = dir.join("incoming");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("IMG_1.JPG"),
        fixtures::jpeg_with_exif(&fixtures::quadrants(64, 48), &ExifSpec::default()),
    )
    .unwrap();
    std::fs::write(src.join("broken.jpg"), b"nope").unwrap();

    let mut out = Vec::new();
    let failed = ops_cli::import(&c, std::slice::from_ref(&src), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(failed, 1, "{text}");
    assert!(
        text.contains("imported") && text.contains("FAILED"),
        "{text}"
    );
    assert!(dir.join("library/2021/07/04/IMG_1.JPG").is_file());
    // Running again: the content is known.
    let mut out = Vec::new();
    ops_cli::import(&c, &[src.join("IMG_1.JPG")], &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("duplicate"));

    // The import queued follow-up jobs for the server's engine.
    let list = run_jobs(
        &c,
        JobsCommand::List {
            state: None,
            kind: None,
        },
    );
    assert!(list.contains("derivatives"), "{list}");
    let detail = run_jobs(
        &c,
        JobsCommand::List {
            state: Some("queued".into()),
            kind: Some("derivatives".into()),
        },
    );
    assert!(detail.contains("media:1"), "{detail}");
    let id: i64 = detail
        .lines()
        .find(|l| l.contains("media:1"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        run_jobs(&c, JobsCommand::Cancel { id }).contains("cancelled"),
        "queued job cancelled"
    );
    let mut sink = Vec::new();
    assert!(ops_cli::jobs(&c, JobsCommand::Cancel { id }, &mut sink).is_err());
    assert!(
        run_jobs(
            &c,
            JobsCommand::Retry {
                id: None,
                kind: Some("derivatives".into())
            }
        )
        .contains("0 job(s)"),
        "only failed jobs are retried"
    );
    let mut sink = Vec::new();
    assert!(
        ops_cli::jobs(
            &c,
            JobsCommand::List {
                state: Some("bogus".into()),
                kind: None
            },
            &mut sink
        )
        .is_err()
    );

    let mut out = Vec::new();
    ops_cli::backup(&c, Some(dir.join("snap")), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("gallery-"), "{text}");
    assert_eq!(std::fs::read_dir(dir.join("snap")).unwrap().count(), 1);
}

#[test]
fn backup_command_prunes_by_retention() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let mut c = config(&dir);
    c.backup.retention_days = 7;
    let snap = dir.join("snap");
    std::fs::create_dir_all(&snap).unwrap();
    // A snapshot from 2001 is far outside the retention.
    let old = snap.join("gallery-20010101T000000000Z.db");
    std::fs::write(&old, b"old").unwrap();
    let mut out = Vec::new();
    ops_cli::backup(&c, Some(snap.clone()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("pruned"), "{text}");
    assert!(!old.exists());
    assert_eq!(std::fs::read_dir(&snap).unwrap().count(), 1);
}
