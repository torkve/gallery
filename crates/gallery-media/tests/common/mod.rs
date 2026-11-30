//! Shared helpers for the integration tests. All media is generated in temp dirs.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use gallery_media::decode::DecodeOptions;
use gallery_media::ffmpeg::FfmpegConfig;
use gallery_media::{Limits, SandboxPolicy, WorkerConfig};
use image::{Rgb, RgbImage};

/// A test sandbox: `input/` (read-only for the worker) and `output/` (writable).
pub struct Dirs {
    pub tmp: tempfile::TempDir,
    pub input: PathBuf,
    pub output: PathBuf,
}

impl Dirs {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("input");
        let output = tmp.path().join("output");
        std::fs::create_dir(&input).unwrap();
        std::fs::create_dir(&output).unwrap();
        // Canonical paths: the worker compares canonicalised output parents.
        let input = std::fs::canonicalize(input).unwrap();
        let output = std::fs::canonicalize(output).unwrap();
        Self { tmp, input, output }
    }

    /// Writes `bytes` to `input/<name>` and returns the path.
    pub fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.input.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// A not-yet-existing path in `output/`.
    pub fn out(&self, name: &str) -> PathBuf {
        self.output.join(name)
    }
}

pub fn ffmpeg_config() -> FfmpegConfig {
    FfmpegConfig {
        timeout_secs: 60,
        ..FfmpegConfig::default()
    }
    .resolved()
}

pub fn opts<'a>(scratch: &'a Path, ff: Option<&'a FfmpegConfig>) -> DecodeOptions<'a> {
    DecodeOptions {
        limits: Limits::default(),
        ffmpeg: ff,
        scratch_dir: scratch,
    }
}

/// Skips the calling test (returns `true`) when ffmpeg/ffprobe are not installed.
pub fn skip_without_ffmpeg(test: &str) -> bool {
    if gallery_media::fixtures::have_ffmpeg() {
        return false;
    }
    eprintln!("SKIPPED {test}: ffmpeg/ffprobe not found on PATH");
    true
}

/// Worker configuration that always uses this crate's test worker binary, which
/// executes debug hooks (crash, timeout and sandbox tests).
pub fn debug_worker_config(d: &Dirs) -> WorkerConfig {
    let mut cfg = worker_config(d);
    cfg.program = PathBuf::from(env!("CARGO_BIN_EXE_gallery-media-worker"));
    cfg.args = Vec::new();
    cfg
}

/// Worker configuration for the test binary of this crate.
pub fn worker_config(d: &Dirs) -> WorkerConfig {
    let policy = SandboxPolicy::new(vec![d.input.clone()], d.output.clone(), 4096, 120);
    let mut cfg = WorkerConfig::new(policy);
    // `GALLERY_MEDIA_WORKER=/path/to/gallery` runs the tests against the real
    // `gallery media-worker` subcommand (debug hooks are then unavailable).
    match std::env::var_os("GALLERY_MEDIA_WORKER") {
        Some(p) => {
            cfg.program = PathBuf::from(p);
            cfg.args = vec!["media-worker".into()];
        }
        None => {
            cfg.program = PathBuf::from(env!("CARGO_BIN_EXE_gallery-media-worker"));
            cfg.args = Vec::new();
        }
    }
    cfg.workers = 2;
    cfg.request_timeout = Duration::from_secs(60);
    cfg.ffmpeg = ffmpeg_config();
    cfg
}

/// Whether two colours are within `tol` per channel.
pub fn near(a: Rgb<u8>, b: [u8; 3], tol: i32) -> bool {
    a.0.iter()
        .zip(b)
        .all(|(x, y)| (i32::from(*x) - i32::from(y)).abs() <= tol)
}

pub const RED: [u8; 3] = [255, 0, 0];
pub const GREEN: [u8; 3] = [0, 255, 0];
pub const BLUE: [u8; 3] = [0, 0, 255];
pub const WHITE: [u8; 3] = [255, 255, 255];

/// Colours at the centres of the four quadrants of `img`: TL, TR, BL, BR.
pub fn quadrant_colours(img: &RgbImage) -> [Rgb<u8>; 4] {
    let (w, h) = img.dimensions();
    let (x0, x1, y0, y1) = (w / 4, 3 * w / 4, h / 4, 3 * h / 4);
    [
        *img.get_pixel(x0, y0),
        *img.get_pixel(x1, y0),
        *img.get_pixel(x0, y1),
        *img.get_pixel(x1, y1),
    ]
}

/// Asserts the quadrant colours of `img` match `expected` (TL, TR, BL, BR).
pub fn assert_quadrants(img: &RgbImage, expected: [[u8; 3]; 4], tol: i32, what: &str) {
    let got = quadrant_colours(img);
    for (i, (g, e)) in got.iter().zip(expected).enumerate() {
        assert!(
            near(*g, e, tol),
            "{what}: quadrant {i} is {g:?}, expected {e:?}"
        );
    }
}
