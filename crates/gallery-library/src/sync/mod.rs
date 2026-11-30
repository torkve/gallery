//! Phone-sync rules (DESIGN.md §9.4, §10 "Device scope", §11.3; `docs/PROTOCOL.md` §7).
//!
//! * [`links`]: link facts recorded with every phone upload or known-content link
//!   (albums, favourite, hidden, burst, Live Photo pairing id) — used by the ingest
//!   commit and `POST /uploads` (`known`), so sync deltas can later undo exactly what
//!   the link did;
//! * [`albums`]: album membership per asset link and the album → tag/event mapping,
//!   with sync-created attachments tracked in `sync_tag_claims`;
//! * [`delta`]: one `/sync/assets` item applied by the mapping rules;
//! * [`service::SyncService`]: the async facade (per-device serialisation, chunked
//!   writer transactions, cursor).
//!
//! Device scope is a security boundary: a delta only reaches media linked to the
//! calling device through `asset_links`, album memberships and per-link state are
//! keyed by the device, and [`authority`] decides what a link may change: everything
//! on items the device's own import created, only the link's own claims and
//! assertions on content it merely linked as `known`/`duplicate`. A propagated
//! deletion only moves an item to the trash when the server allows it, the device
//! created the item and no other device links it, within the per-call cap.

use gallery_db::{Migration, MigrationSet};
use gallery_types::api::sync::{BurstPolicy, SyncRules};

use crate::ingest::ClientMapping;

pub mod albums;
pub mod authority;
pub mod delta;
pub mod links;
pub mod service;

pub use service::SyncService;

/// Migrations of the `sync` namespace (after `library`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "sync",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../migrations/sync/0001_init.sql"),
    }],
};

/// Longest accepted local id, album name/id, Live Photo or burst id (bytes).
pub const MAX_ID_LEN: usize = 512;
/// Most albums per asset.
pub const MAX_ALBUMS_PER_ASSET: usize = 200;
/// Items per writer transaction of `/sync/assets` (DESIGN.md §4.1: short, chunked).
pub const CHUNK: usize = 200;

/// The server-side mapping rules (`[sync]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// Album, favourite and screenshot mapping (shared with the ingest commit).
    pub mapping: ClientMapping,
    /// Upload hidden assets (as hidden media).
    pub upload_hidden: bool,
    /// Burst handling announced to clients.
    pub bursts: BurstPolicy,
    /// Phone deletions move linked media to the trash.
    pub propagate_deletions: bool,
    /// Deletions applied per call.
    pub max_deletions_per_call: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            mapping: ClientMapping::default(),
            upload_hidden: false,
            bursts: BurstPolicy::All,
            propagate_deletions: false,
            max_deletions_per_call: 50,
        }
    }
}

impl Rules {
    /// The wire form (`GET /sync/state`).
    pub fn wire(&self) -> SyncRules {
        SyncRules {
            album_tag_root: self.mapping.album_tag_root.clone(),
            album_mapping: self.mapping.album_mapping,
            favorite: self.mapping.favorite,
            upload_hidden: self.upload_hidden,
            screenshots: self.mapping.screenshots,
            bursts: self.bursts,
            propagate_deletions: self.propagate_deletions,
            max_deletions_per_call: self.max_deletions_per_call,
        }
    }
}

/// Checks one client-supplied id or name (`local_id`, album, …).
pub fn valid_text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_ID_LEN && !s.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gallery_types::api::sync::{AlbumMapping, FavoriteMapping, ScreenshotPolicy};

    #[test]
    fn wire_rules() {
        let r = Rules {
            mapping: ClientMapping {
                album_tag_root: "Phone".into(),
                album_mapping: AlbumMapping::Event,
                favorite: FavoriteMapping::Flagged,
                screenshots: ScreenshotPolicy::Tag,
            },
            ..Rules::default()
        };
        let w = r.wire();
        assert_eq!(w.album_tag_root, "Phone");
        assert_eq!(w.album_mapping, AlbumMapping::Event);
        assert_eq!(w.favorite, FavoriteMapping::Flagged);
        assert_eq!(w.screenshots, ScreenshotPolicy::Tag);
        assert_eq!(w.max_deletions_per_call, 50);
        assert!(valid_text("9F98/L0/001"));
        assert!(!valid_text("  "));
        assert!(!valid_text("a\u{0}b"));
        assert!(!valid_text(&"x".repeat(MAX_ID_LEN + 1)));
    }
}
