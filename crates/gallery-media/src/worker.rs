//! The worker side of the protocol: `gallery media-worker`.
//!
//! Reads [`Hello`], resolves ffmpeg, applies the sandbox to itself, answers [`Ready`]
//! and then serves one request at a time until stdin closes. A panic in a handler is
//! caught, reported as [`ErrorKind::Panic`] and retires the worker.

use std::io::{self, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use gallery_types::media::MediaKind;

use crate::decode::{self, DecodeOptions, SourceKind};
use crate::derive::{self, RenderReport};
use crate::error::{ErrorKind, MediaError, Result};
use crate::ffmpeg::FfmpegConfig;
use crate::limits::Limits;
use crate::protocol::{
    Hello, PROTOCOL_VERSION, Ready, RemoteError, Request, RequestFrame, Response, ResponseFrame,
    encode_frame, read_frame, write_frame,
};
use crate::{heif, metadata, render, sandbox, sniff, tiff, video};

/// Entry point of `gallery media-worker`: serves the protocol on stdin/stdout.
/// Debug requests are refused.
pub fn main() -> ExitCode {
    run(false)
}

/// Entry point of this crate's test worker binary: like [`main`], but also executes
/// [`Request::Debug`] hooks (crash, timeout and sandbox tests). Never used by the
/// `gallery` binary, whatever features are enabled.
#[doc(hidden)]
pub fn main_with_debug_hooks() -> ExitCode {
    run(true)
}

fn run(debug_hooks: bool) -> ExitCode {
    let stdin = io::stdin().lock();
    let stdout = io::stdout().lock();
    match serve(stdin, stdout, debug_hooks) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("media-worker: {e}");
            ExitCode::FAILURE
        }
    }
}

struct Ctx {
    ffmpeg: Option<FfmpegConfig>,
    limits: Limits,
    write_dir: PathBuf,
    cpu_budget: Option<u64>,
    debug_hooks: bool,
}

/// Runs a worker session over the given streams; `debug_hooks` enables
/// [`Request::Debug`] (tests only).
pub fn serve(mut input: impl Read, mut output: impl Write, debug_hooks: bool) -> io::Result<()> {
    let hello: Hello =
        read_frame(&mut input)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
    if hello.version != PROTOCOL_VERSION {
        return Err(io::Error::other(format!(
            "protocol version {} (expected {PROTOCOL_VERSION})",
            hello.version
        )));
    }
    let ffmpeg = hello.ffmpeg.resolved();
    let ffmpeg_ok = ffmpeg.available();
    let write_dir = std::fs::canonicalize(&hello.sandbox.write_dir)?;
    if !write_dir.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            write_dir.display()
        )));
    }
    // Probe libheif before the sandbox: its initialisation may look for plugins.
    let libheif_hevc = heif::libheif_has_hevc();
    let mut policy = hello.sandbox.clone();
    policy.write_dir.clone_from(&write_dir);
    let report = sandbox::apply(&policy, &[ffmpeg.ffmpeg.clone(), ffmpeg.ffprobe.clone()]);
    write_frame(
        &mut output,
        &Ready {
            version: PROTOCOL_VERSION,
            pid: std::process::id(),
            sandbox: report,
            ffmpeg: ffmpeg_ok,
            libheif_hevc,
        },
    )?;
    let ctx = Ctx {
        ffmpeg: ffmpeg_ok.then_some(ffmpeg),
        limits: hello.limits,
        write_dir,
        cpu_budget: policy.cpu_secs,
        debug_hooks,
    };
    loop {
        let Some(frame): Option<RequestFrame> = read_frame(&mut input)? else {
            return Ok(());
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| handle(&ctx, frame.request)));
        let (result, mut retire) = match outcome {
            Ok(r) => (
                r.map_err(|e| RemoteError {
                    kind: e.kind(),
                    message: e.to_string(),
                }),
                false,
            ),
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".into());
                (
                    Err(RemoteError {
                        kind: ErrorKind::Panic,
                        message: msg,
                    }),
                    true,
                )
            }
        };
        if let Some(budget) = ctx.cpu_budget
            && cpu_seconds() * 2 >= budget
        {
            retire = true;
        }
        let response = ResponseFrame {
            id: frame.id,
            result,
            retire,
        };
        // A response too large for a frame (e.g. a hostile XMP packet) becomes an
        // error response instead of a protocol failure.
        let bytes = match encode_frame(&response) {
            Ok(b) => b,
            Err(e) => encode_frame(&ResponseFrame {
                id: frame.id,
                result: Err(RemoteError {
                    kind: ErrorKind::Encode,
                    message: format!("response not sendable: {e}"),
                }),
                retire,
            })?,
        };
        output.write_all(&bytes)?;
        output.flush()?;
        if retire {
            return Ok(());
        }
    }
}

fn cpu_seconds() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    u64::try_from(t.tv_sec).unwrap_or(0)
}

fn check_input(p: &Path) -> Result<()> {
    if !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return Err(MediaError::Invalid(format!(
            "input {} must be an absolute normalised path",
            p.display()
        )));
    }
    Ok(())
}

fn check_output(ctx: &Ctx, p: &Path) -> Result<()> {
    let bad = || {
        MediaError::Invalid(format!(
            "output {} must be a new file inside {}",
            p.display(),
            ctx.write_dir.display()
        ))
    };
    if !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return Err(bad());
    }
    let parent = p.parent().ok_or_else(bad)?;
    let parent = std::fs::canonicalize(parent).map_err(|_| bad())?;
    if !parent.starts_with(&ctx.write_dir) {
        return Err(bad());
    }
    Ok(())
}

/// The ffmpeg configuration, or an `FfmpegUnavailable` error (transient: callers retry
/// once ffmpeg is installed, instead of recording the video as unsupported).
fn need_ffmpeg(ctx: &Ctx) -> Result<&FfmpegConfig> {
    ctx.ffmpeg
        .as_ref()
        .ok_or_else(|| MediaError::FfmpegUnavailable("ffmpeg/ffprobe not available".into()))
}

fn handle(ctx: &Ctx, req: Request) -> Result<Response> {
    match req {
        Request::Ping => Ok(Response::Pong),
        Request::Metadata { input } => {
            check_input(&input)?;
            let s = sniff::sniff_path(&input)?
                .ok_or_else(|| MediaError::Unsupported("unrecognised file format".into()))?;
            if s.kind == MediaKind::Video {
                let mut md = video::probe(&input, need_ffmpeg(ctx)?)?;
                md.format = Some(s.format);
                let playability = md.video.as_ref().map(video::playability);
                Ok(Response::Metadata {
                    metadata: Box::new(md),
                    playability,
                })
            } else {
                let md = metadata::read_image_metadata(&input, &ctx.limits)?;
                Ok(Response::Metadata {
                    metadata: Box::new(md),
                    playability: None,
                })
            }
        }
        Request::Render {
            input,
            development,
            edits,
            outputs,
        } => {
            check_input(&input)?;
            if let Some(d) = &development {
                check_input(d)?;
            }
            for o in &outputs {
                check_output(ctx, &o.path)?;
            }
            let opts = DecodeOptions {
                limits: ctx.limits,
                ffmpeg: ctx.ffmpeg.as_ref(),
                scratch_dir: &ctx.write_dir,
            };
            derive::render_derivatives(
                &input,
                development.as_deref(),
                edits.as_ref(),
                &outputs,
                &opts,
            )
            .map(Response::Rendered)
        }
        Request::Enhance { input, development } => {
            check_input(&input)?;
            if let Some(d) = &development {
                check_input(d)?;
            }
            let opts = DecodeOptions {
                limits: ctx.limits,
                ffmpeg: ctx.ffmpeg.as_ref(),
                scratch_dir: &ctx.write_dir,
            };
            let decoded = decode::decode_still(&input, development.as_deref(), &opts)?;
            Ok(Response::Enhanced {
                adjustments: render::enhance::enhance(&decoded.image),
            })
        }
        Request::RawPreview { input, output } => {
            check_input(&input)?;
            check_output(ctx, &output)?;
            let data = ctx.limits.read_checked(&input)?;
            let p = tiff::largest_preview(&data)
                .ok_or_else(|| MediaError::Unsupported("no embedded JPEG preview".into()))?;
            let bytes = data
                .get(p.range.clone())
                .ok_or_else(|| MediaError::Decode("preview outside the file".into()))?;
            write_new(&output, bytes)?;
            Ok(Response::RawPreview {
                width: p.width,
                height: p.height,
                bytes: bytes.len() as u64,
            })
        }
        Request::VideoFrames {
            input,
            at_s,
            outputs,
        } => {
            check_input(&input)?;
            for o in &outputs {
                check_output(ctx, &o.path)?;
            }
            let ff = need_ffmpeg(ctx)?;
            let at = match at_s {
                Some(t) if t.is_finite() && t >= 0.0 => t,
                _ => {
                    let md = video::probe(&input, ff)?;
                    video::default_poster_time(md.video.and_then(|v| v.duration_s))
                }
            };
            let frame = video::poster_frame(&input, at, ff, &ctx.limits)?;
            let (width, height) = frame.dimensions();
            let outputs = derive::write_variants(&frame, &outputs)?;
            Ok(Response::Rendered(RenderReport {
                outputs,
                source: SourceKind::VideoFrame,
                width,
                height,
            }))
        }
        Request::Transcode {
            input,
            output,
            max_edge,
        } => {
            check_input(&input)?;
            check_output(ctx, &output)?;
            // `transcode` reserves `output` itself and removes only what it created.
            video::transcode(&input, &output, max_edge, need_ffmpeg(ctx)?).map(Response::Transcoded)
        }
        Request::Debug { action } => debug(ctx, action),
    }
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| MediaError::io(path, e))?;
    if let Err(e) = f.write_all(bytes) {
        drop(f);
        let _ = std::fs::remove_file(path);
        return Err(MediaError::io(path, e));
    }
    Ok(())
}

fn debug(ctx: &Ctx, action: crate::protocol::DebugAction) -> Result<Response> {
    if !ctx.debug_hooks {
        return Err(MediaError::Invalid(
            "debug requests are disabled in this worker".into(),
        ));
    }
    use crate::protocol::DebugAction as A;
    let report = |r: std::io::Result<()>| match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("denied: {e}"),
    };
    let outcome = match action {
        A::Sleep(ms) => {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            "slept".into()
        }
        A::Abort => std::process::abort(),
        A::Panic => panic!("debug panic"),
        A::TryWrite(p) => report(std::fs::write(&p, b"x")),
        A::TryRead(p) => report(std::fs::read(&p).map(drop)),
        A::TryConnect(addr) => report(
            addr.parse::<std::net::SocketAddr>()
                .map_err(std::io::Error::other)
                .and_then(|a| {
                    std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(2))
                })
                .map(drop),
        ),
        A::SpawnSleeper => report(
            std::process::Command::new("sleep")
                .arg("600")
                .status()
                .map(drop),
        ),
    };
    Ok(Response::Debug { outcome })
}
