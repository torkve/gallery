//! People domain, face pipeline and the `FaceEngine` trait (DESIGN.md §8).
//!
//! * [`engine`]: the [`engine::FaceEngine`] trait; tract (default), ONNX Runtime
//!   (feature `ort`) and a fake for tests; YuNet decoding.
//! * [`models`]: the pinned model catalogue and checksum checks.
//! * [`align`], [`quality`], [`geometry`]: alignment, quality score, box geometry.
//! * [`pipeline`]: the per-photo job (`faces`) and the [`pipeline::PixelSource`] seam.
//! * [`index`], [`recognize`], [`cluster`]: recognition and clustering (`faces-index`).
//! * [`references`]: person-level reference embeddings (contact photos) as seeds.
//! * [`apple`]: the experimental `gallery apple-people import` of a Photos People export.
//! * [`jobs`]: job kinds and registration; [`ops`] / [`store`]: people and face
//!   mutations and queries; [`service::Faces`]: the façade for HTTP routes.
//!
//! Engines: feature `ort` compiles and is lint-clean; it has never been executed; the default pure-Rust tract engine is the tested one.
//!
//! Face data never leaves the machine: engines run in-process on pixels from the
//! media worker, and the only network access of the faces feature is the explicit
//! `gallery models fetch` command (in `gallery-server`).

pub mod align;
pub mod apple;
pub mod cluster;
pub mod engine;
pub mod error;
pub mod geometry;
pub mod index;
pub mod jobs;
pub mod models;
pub mod ops;
pub mod pipeline;
pub mod quality;
pub mod recognize;
pub mod references;
pub mod service;
pub mod settings;
pub mod status;
pub mod store;
pub mod vectors;

use gallery_db::{Migration, MigrationSet};

pub use error::{Error, Result};
pub use image;
pub use service::Faces;
pub use settings::{FacesSettings, Thresholds};

/// Migrations of the `faces` namespace. Applied after `library` (it references
/// `media` and `devices`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "faces",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/faces/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "pipeline",
            sql: include_str!("../migrations/faces/0002_pipeline.sql"),
        },
        Migration {
            version: 3,
            name: "references",
            sql: include_str!("../migrations/faces/0003_references.sql"),
        },
        Migration {
            version: 4,
            name: "restore",
            sql: include_str!("../migrations/faces/0004_restore.sql"),
        },
        Migration {
            version: 5,
            name: "purge_dirty",
            sql: include_str!("../migrations/faces/0005_purge_dirty.sql"),
        },
        Migration {
            version: 6,
            name: "hidden_changes",
            sql: include_str!("../migrations/faces/0006_hidden_changes.sql"),
        },
        Migration {
            version: 7,
            name: "resync_clients",
            sql: include_str!("../migrations/faces/0007_resync_clients.sql"),
        },
    ],
};
