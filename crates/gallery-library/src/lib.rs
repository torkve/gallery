//! Library domain (DESIGN.md §4.2, §5, §7, §11.3): media, files, tags, events, saved
//! searches, trash, ingest pipeline, Shotwell mapping, geo and phone-sync rules.
//!
//! Phase 3a (this code) provides:
//!
//! * [`query`]: the one query builder behind `/media?…` filters and saved searches
//!   ([`gallery_types::SearchQuery`]), keyset pagination and timeline buckets;
//! * [`media`]: media detail and every media mutation (each one transaction with a
//!   `change_log` row);
//! * [`events`], [`tags`], [`searches`], [`rolls`], [`duplicates`];
//! * [`files`]: beneath-root file access and the [`files::LibraryFiles`] trait for
//!   file moves shared with the ingest package;
//! * [`derivatives`]: the [`derivatives::DerivativeSource`] trait the media package
//!   implements (thumbnails, previews, playable video, full renders);
//! * [`export`]: the streaming ZIP writer of `POST /export`;
//! * [`Library`]: an async facade over all of the above for the HTTP layer.
//!
//! Every function that mutates takes the write transaction (`&Connection`) and `now`;
//! callers (the facade, the ingest package, the Shotwell mapping) compose them inside
//! one `Db::write`. Reserved module names for later packages: `ingest` (3b),
//! `import::shotwell` (3c), `geo` (5), `sync` (7).

use gallery_db::{Migration, MigrationSet};

pub mod derivatives;
pub mod duplicates;
pub mod error;
pub mod events;
pub mod export;
pub mod files;
pub mod geo;
pub mod import;
pub mod ingest;
pub mod media;
pub mod query;
pub mod rolls;
pub mod roots;
pub mod searches;
pub mod service;
pub mod settings;
pub mod sqlfn;
pub mod sync;
pub mod tags;
pub mod testing;
pub mod xmp;

mod rows;

pub use error::{Error, Result};
pub use service::{DeleteHook, Library};
pub use settings::{EventMode, EventRules, LibrarySettings};

/// Migrations of the `library` namespace. Applied after `core` and `auth` (it
/// references `users` and `devices`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "library",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/library/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "content_id",
            sql: include_str!("../migrations/library/0002_content_id.sql"),
        },
        Migration {
            version: 3,
            name: "offline_index",
            sql: include_str!("../migrations/library/0003_offline_index.sql"),
        },
        Migration {
            version: 4,
            name: "hidden_changes",
            sql: include_str!("../migrations/library/0004_hidden_changes.sql"),
        },
        Migration {
            version: 5,
            name: "place_announced",
            sql: include_str!("../migrations/library/0005_place_announced.sql"),
        },
    ],
};

/// Largest number of media ids written in one transaction by bulk operations; longer
/// selections are split so that interactive writes are not starved (DESIGN.md §4.1).
pub const WRITE_CHUNK: usize = 500;
