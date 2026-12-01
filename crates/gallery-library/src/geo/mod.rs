//! Geolocation (DESIGN.md §7.3): GPS extraction, offline reverse geocoding, places and
//! map clustering.
//!
//! * [`dataset`] — the embedded GeoNames `cities15000` snapshot (CC BY 4.0,
//!   [`ATTRIBUTION`]);
//! * [`geocoder`] — nearest-place lookup (k-d tree over unit vectors);
//! * [`places`] — lazily created `places` rows with a country → division → locality
//!   hierarchy (`geo_places`), place assignment, `/places`, the dominant place of a
//!   set of media (events' smart mode);
//! * [`job`] — the `geo` job (position from the media worker's metadata, place) and the
//!   backfill;
//! * [`cluster`] — `/map/clusters`.
//!
//! Writers that change `media.lat/lon` outside this module call
//! [`places::assign_place`] in their transaction; otherwise the backfill's place sweep
//! repairs the place later. Schema: namespace `geo` ([`MIGRATIONS`]), applied after
//! `library`.

use gallery_db::{Db, Migration, MigrationSet};
use gallery_types::PlaceId;
use gallery_types::api::Page;
use gallery_types::api::map::{MapCluster, MapClustersQuery};
use gallery_types::api::places::{PlaceInfo, PlacesQuery};

use crate::error::Result;

pub mod cluster;
pub mod dataset;
pub mod geocoder;
pub mod job;
pub mod naming;
pub mod places;
pub mod search;

pub use dataset::ATTRIBUTION;
pub use job::{BackfillReport, GeoJob, GeoPayload, KIND, backfill, register_handlers, warm_up};
pub use places::{DominantPlace, RefreshReport, assign_place, dominant_place, refresh_places};

/// Migrations of the `geo` namespace (after `library`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "geo",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../../migrations/geo/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "event_names",
            sql: include_str!("../../migrations/geo/0002_event_names.sql"),
        },
        Migration {
            version: 3,
            name: "rescan_unreadable_videos",
            sql: include_str!("../../migrations/geo/0003_rescan_unreadable_videos.sql"),
        },
        Migration {
            version: 4,
            name: "places_announced",
            sql: include_str!("../../migrations/geo/0004_places_announced.sql"),
        },
    ],
};

/// `GET /map/clusters` on the reader pool.
pub async fn map_clusters(
    db: &Db,
    q: MapClustersQuery,
    vis: gallery_types::Visibility,
) -> Result<Vec<MapCluster>> {
    db.read(move |tx| cluster::clusters(tx, &q, vis)).await
}

/// `GET /places` on the reader pool.
pub async fn list_places(db: &Db, q: PlacesQuery) -> Result<Page<PlaceInfo>> {
    db.read(move |tx| places::list(tx, &q)).await
}

/// `GET /places/search` on the reader pool.
pub async fn search_places(
    db: &Db,
    q: String,
    limit: Option<u32>,
) -> Result<Vec<gallery_types::api::places::GeocodedPlace>> {
    db.read(move |tx| search::search(tx, &q, limit)).await
}

/// `GET /places/{id}` on the reader pool.
pub async fn get_place(db: &Db, id: PlaceId) -> Result<PlaceInfo> {
    db.read(move |tx| places::get(tx, id)).await
}
