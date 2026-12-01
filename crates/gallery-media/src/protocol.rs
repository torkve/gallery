//! The media-worker protocol (DESIGN.md §3.3).
//!
//! # Framing
//!
//! Both directions carry **frames**: a 4-byte big-endian length `n` followed by `n`
//! bytes of UTF-8 JSON. `n` is at most [`MAX_FRAME`]; a larger length is a protocol
//! error and the peer is abandoned. Pixel data never crosses the pipe: derivatives
//! are files the worker creates in its output directory.
//!
//! # Session
//!
//! 1. Parent → worker: [`Hello`] (protocol version, sandbox policy, ffmpeg settings,
//!    caps). The worker resolves ffmpeg on `PATH`, applies the sandbox to itself and
//!    answers [`Ready`] (or exits).
//! 2. Then strictly request/response, one at a time: parent → [`RequestFrame`],
//!    worker → [`ResponseFrame`] with the same `id`.
//! 3. A response with `retire: true` means the worker exits after sending it (it has
//!    used half its CPU budget, or it panicked); the parent spawns a fresh one.
//! 4. EOF on stdin ends the worker. The parent enforces a wall-clock limit per request
//!    and kills the whole process group on timeout or drop.
//!
//! All paths are absolute. Output paths must lie inside the policy's `write_dir` and
//! must not exist yet; inputs are opened read-only.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use gallery_types::edits::{Adjustments, Edits};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::derive::{OutputSpec, RenderReport};
use crate::error::ErrorKind;
use crate::ffmpeg::FfmpegConfig;
use crate::limits::Limits;
use crate::metadata::Metadata;
use crate::sandbox::{SandboxPolicy, SandboxReport};
use crate::video::{Playability, TranscodeReport};

/// Protocol version; [`Hello`] and [`Ready`] must agree.
pub const PROTOCOL_VERSION: u32 = 2;

/// Largest frame accepted in either direction.
pub const MAX_FRAME: usize = 16 << 20;

/// First message, parent → worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// [`PROTOCOL_VERSION`].
    pub version: u32,
    /// Sandbox to apply.
    pub sandbox: SandboxPolicy,
    /// ffmpeg settings.
    pub ffmpeg: FfmpegConfig,
    /// Decode caps.
    pub limits: Limits,
}

/// Answer to [`Hello`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    /// [`PROTOCOL_VERSION`].
    pub version: u32,
    /// Worker pid.
    pub pid: u32,
    /// What the sandbox achieved.
    pub sandbox: SandboxReport,
    /// Whether ffmpeg/ffprobe were found.
    pub ffmpeg: bool,
    /// Whether libheif in this build can decode HEVC.
    pub libheif_hevc: bool,
}

/// A request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Liveness check.
    Ping,
    /// Metadata of a still image (own readers) or video (ffprobe).
    Metadata {
        /// File to read.
        input: PathBuf,
    },
    /// Decode `input` (or `development`), apply `edits`, write `outputs`.
    Render {
        /// Master file.
        input: PathBuf,
        /// Rendition to use instead of the master's pixels (RAW development,
        /// edited version).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        development: Option<PathBuf>,
        /// Edit document.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edits: Option<Edits>,
        /// Files to produce.
        outputs: Vec<OutputSpec>,
    },
    /// Decode `input` (or `development`) and compute Shotwell's auto-enhance
    /// adjustments from the unedited pixels ([`crate::render::enhance::enhance`]).
    Enhance {
        /// Master file.
        input: PathBuf,
        /// Rendition to use instead of the master's pixels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        development: Option<PathBuf>,
    },
    /// Copy the largest embedded JPEG preview of a RAW file to `output` unchanged.
    RawPreview {
        /// RAW file.
        input: PathBuf,
        /// File to create.
        output: PathBuf,
    },
    /// Poster frame of a video, written as the requested variants.
    VideoFrames {
        /// Video file.
        input: PathBuf,
        /// Position in seconds (default: [`crate::video::default_poster_time`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_s: Option<f64>,
        /// Files to produce.
        outputs: Vec<OutputSpec>,
    },
    /// Transcode to browser-playable H.264/AAC MP4.
    Transcode {
        /// Video file.
        input: PathBuf,
        /// File to create.
        output: PathBuf,
        /// Longest edge of the result.
        max_edge: u32,
    },
    /// Test hooks; executed only by the crate's test worker binary
    /// ([`crate::worker::main_with_debug_hooks`]), refused by `gallery media-worker`.
    #[doc(hidden)]
    Debug {
        /// What to do.
        action: DebugAction,
    },
}

/// Test hooks for the worker's crash/timeout/sandbox tests.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugAction {
    /// Sleep this many milliseconds.
    Sleep(u64),
    /// Abort the process.
    Abort,
    /// Panic inside the handler.
    Panic,
    /// Try to create and write a file; reports the outcome.
    TryWrite(PathBuf),
    /// Try to read a file; reports the outcome.
    TryRead(PathBuf),
    /// Try a TCP connection; reports the outcome.
    TryConnect(String),
    /// Spawn `sleep 600` as a child and wait for it.
    SpawnSleeper,
}

/// A successful response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Response {
    /// Answer to [`Request::Ping`].
    Pong,
    /// Answer to [`Request::Metadata`].
    Metadata {
        /// Extracted metadata.
        metadata: Box<Metadata>,
        /// For videos: whether a browser can play the original.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        playability: Option<Playability>,
    },
    /// Answer to [`Request::Render`] and [`Request::VideoFrames`].
    Rendered(RenderReport),
    /// Answer to [`Request::Enhance`].
    Enhanced {
        /// The suggested adjustments (replacing all current ones).
        adjustments: Adjustments,
    },
    /// Answer to [`Request::RawPreview`].
    RawPreview {
        /// Preview width.
        width: u32,
        /// Preview height.
        height: u32,
        /// Bytes written.
        bytes: u64,
    },
    /// Answer to [`Request::Transcode`].
    Transcoded(TranscodeReport),
    /// Answer to [`Request::Debug`].
    #[doc(hidden)]
    Debug {
        /// Outcome.
        outcome: String,
    },
}

/// A failure reported by the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct RemoteError {
    /// Classification.
    pub kind: ErrorKind,
    /// Human-readable detail.
    pub message: String,
}

/// Parent → worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Correlation id.
    pub id: u64,
    /// The request.
    pub request: Request,
}

/// Worker → parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseFrame {
    /// Id of the request answered.
    pub id: u64,
    /// Outcome.
    pub result: Result<Response, RemoteError>,
    /// The worker exits after this response.
    #[serde(default)]
    pub retire: bool,
}

/// Writes one frame.
pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::other("frame too large"));
    }
    w.write_all(&(body.len() as u32).to_be_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// Reads one frame; `Ok(None)` on a clean EOF before the length prefix.
pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Encodes a frame into bytes (async callers write it in one go).
pub fn encode_frame<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    write_frame(&mut v, msg)?;
    Ok(v)
}

/// Decodes a frame body.
pub fn decode_body<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    serde_json::from_slice(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derive::Variant;

    fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
        let bytes = encode_frame(v).unwrap();
        let back: T = read_frame(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(&back, v);
    }

    #[test]
    fn every_message_roundtrips() {
        let out = OutputSpec {
            variant: Variant::Full {
                max_edge: Some(100),
                max_width: Some(80),
                max_height: None,
                quality: 90,
                format: crate::derive::OutputFormat::Png,
                exif: Some(crate::metadata::exif_out::ExifFacts {
                    taken: Some("2024-05-17T15:00:00".parse().unwrap()),
                    offset_min: Some(180),
                    location: Some(gallery_types::GeoPoint {
                        lat: 59.9,
                        lon: 30.3,
                        alt: Some(12.5),
                    }),
                }),
            },
            path: "/o/x.png".into(),
        };
        let jpeg = OutputSpec {
            variant: Variant::full_jpeg(None, 85),
            path: "/o/x.jpg".into(),
        };
        let requests = vec![
            Request::Ping,
            Request::Metadata {
                input: "/i/a.jpg".into(),
            },
            Request::Render {
                input: "/i/a.nef".into(),
                development: Some("/i/a.jpg".into()),
                edits: Some(Edits::default()),
                outputs: vec![out.clone(), jpeg],
            },
            Request::RawPreview {
                input: "/i/a.nef".into(),
                output: "/o/p.jpg".into(),
            },
            Request::VideoFrames {
                input: "/i/a.mov".into(),
                at_s: Some(1.5),
                outputs: vec![out],
            },
            Request::Transcode {
                input: "/i/a.avi".into(),
                output: "/o/a.mp4".into(),
                max_edge: 1920,
            },
            Request::Debug {
                action: DebugAction::Sleep(5),
            },
            Request::Debug {
                action: DebugAction::Abort,
            },
            Request::Debug {
                action: DebugAction::TryWrite("/x".into()),
            },
        ];
        for (id, request) in requests.into_iter().enumerate() {
            roundtrip(&RequestFrame {
                id: id as u64,
                request,
            });
        }
        roundtrip(&ResponseFrame {
            id: 1,
            result: Err(RemoteError {
                kind: ErrorKind::Decode,
                message: "bad".into(),
            }),
            retire: true,
        });
        roundtrip(&ResponseFrame {
            id: 2,
            result: Ok(Response::Debug {
                outcome: "ok".into(),
            }),
            retire: false,
        });
    }

    #[test]
    fn framing_limits() {
        // Clean EOF, truncated length, truncated body, oversized length.
        assert!(read_frame::<Request>(&mut &b""[..]).unwrap().is_none());
        assert!(read_frame::<Request>(&mut &b"\0\0"[..]).is_err());
        assert!(read_frame::<Request>(&mut &b"\0\0\0\x05{}"[..]).is_err());
        let huge = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert!(read_frame::<Request>(&mut &huge[..]).is_err());
        assert!(read_frame::<Request>(&mut &b"\0\0\0\x02{}"[..]).is_err());
    }
}
