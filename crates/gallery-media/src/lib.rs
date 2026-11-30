//! Media pipeline (DESIGN.md §3.3, §6): metadata extraction, decoding (including
//! HEIC and RAW previews), rendering, derivatives, video probing/transcoding, the
//! sandboxed `gallery media-worker` protocol and its client, and the derivative cache.
//!
//! Decoders and ffmpeg only ever run inside the media worker. The server uses
//! [`client::MediaWorkerPool`] and [`cache::DerivativeCache`]; the in-process modules
//! ([`decode`], [`derive`], [`video`], …) exist for the worker itself and for tests.
//! The wire protocol is documented in [`protocol`].

pub mod cache;
pub mod client;
pub mod color;
pub mod decode;
pub mod derive;
pub mod error;
pub mod ffmpeg;
#[cfg(feature = "fixtures")]
pub mod fixtures;
pub mod heif;
pub mod isobmff;
pub mod jpeg;
pub mod limits;
pub mod metadata;
pub mod producer;
pub mod protocol;
pub mod render;
pub mod resize;
pub mod sandbox;
pub mod singleflight;
pub mod sniff;
pub mod tiff;
pub mod video;
pub mod worker;

pub use cache::{CacheKey, DerivativeCache};
pub use client::{MediaWorkerPool, WorkerConfig, WorkerError};
pub use derive::{OutputSpec, Variant};
pub use error::{ErrorKind, MediaError};
pub use limits::Limits;
pub use metadata::{CaptureTime, Metadata, VideoInfo};
pub use producer::{Derivatives, ProduceError, Produced, Source};
pub use protocol::{Request, Response};
pub use sandbox::SandboxPolicy;
