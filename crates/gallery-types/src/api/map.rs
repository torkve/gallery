//! `/map/*` (DESIGN.md §7.3, §9.3, §10 tile proxy).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::media::media_filter_query;
use crate::example::Example;
use crate::geo::BBox;
use crate::ids::*;
use crate::media::Rating;
use crate::search::KindFilter;
use crate::time::Timestamp;

/// Highest zoom level of `GET /map/clusters`.
pub const MAX_CLUSTER_ZOOM: u8 = 22;

media_filter_query! {
    /// `GET /map/clusters` query: the `GET /media` filters (same names and meaning;
    /// `bbox` is the visible area, the whole world when absent) plus the zoom level.
    pub struct MapClustersQuery {
        /// Web-map zoom level 0…22; sets the clustering grid.
        pub zoom: u8,
    }
}

impl Example for MapClustersQuery {
    fn example() -> Self {
        Self {
            bbox: Some(BBox::example()),
            zoom: 11,
            tag: Some(TagId(12)),
            ..Self::default()
        }
    }
}

/// A map cluster: centroid, size, extent and a cover item. The response is a JSON
/// array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MapCluster {
    /// Centroid latitude.
    pub lat: f64,
    /// Centroid longitude.
    pub lon: f64,
    /// Items in the cluster.
    pub count: u64,
    /// Highest-rated, most recent item of the cluster.
    pub cover: MediaId,
    /// Bounding box of the cluster's items. `GET /media?bbox=<this>` with the same
    /// filters lists exactly the items of the cluster.
    pub bbox: BBox,
}

impl Example for MapCluster {
    fn example() -> Self {
        Self {
            lat: 59.94,
            lon: 30.31,
            count: 318,
            cover: MediaId(1201),
            bbox: BBox {
                min_lon: 30.2101,
                min_lat: 59.8803,
                max_lon: 30.4502,
                max_lat: 59.9987,
            },
        }
    }
}

/// `GET /map/config`: what the web map needs to know about the tile source and the
/// place data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MapConfig {
    /// Tile URL template relative to the API (`/api/v1/map/tiles/{z}/{x}/{y}`).
    pub tile_url: String,
    /// Highest tile zoom level the proxy serves.
    pub max_zoom: u8,
    /// Attribution of the tile provider (shown on the map).
    pub tile_attribution: String,
    /// Attribution of the place names (GeoNames, CC BY 4.0).
    pub places_attribution: String,
}

impl Example for MapConfig {
    fn example() -> Self {
        Self {
            tile_url: "/api/v1/map/tiles/{z}/{x}/{y}".into(),
            max_zoom: 19,
            tile_attribution: "© OpenStreetMap contributors".into(),
            places_attribution:
                "Place names: GeoNames (https://www.geonames.org/), licensed under CC BY 4.0".into(),
        }
    }
}
