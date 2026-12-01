//! `/places*` — reverse-geocoded localities (DESIGN.md §7.3, §9.3).
//!
//! Places form a hierarchy country → first-level division (`admin1`) → locality.
//! Media are attached to a locality, or to a country when no locality is near. A
//! place's `media_count` and the `place` filter of `GET /media` cover the place and
//! everything beneath it.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::Cursor;
use crate::example::Example;
use crate::ids::PlaceId;

string_enum! {
    /// Level of a place in the hierarchy.
    pub enum PlaceLevel {
        /// A country.
        Country => "country",
        /// A first-level administrative division (state, region, oblast…).
        Admin1 => "admin1",
        /// A locality (city, town, village).
        City => "city",
    }
}

/// `GET /places` query (ordered by media count, descending; only places with
/// visible media).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlacesQuery {
    /// Name substring (local, ASCII or Russian name; case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Only places of this level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<PlaceLevel>,
    /// Only the direct children of this place (divisions and localities without a
    /// division of a country; localities of a division).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<PlaceId>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for PlacesQuery {
    fn example() -> Self {
        Self {
            level: Some(PlaceLevel::Country),
            ..Self::default()
        }
    }
}

/// A place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceInfo {
    /// Id.
    pub id: PlaceId,
    /// GeoNames id.
    pub geoname_id: i64,
    /// Name (GeoNames local form).
    pub name: String,
    /// First-level administrative division (of a locality, or the division itself).
    pub admin1: Option<String>,
    /// ISO 3166-1 alpha-2 country code.
    pub country: String,
    /// Latitude of the locality (capital or seat for countries and divisions).
    pub lat: f64,
    /// Longitude of the locality.
    pub lon: f64,
    /// Visible media reverse-geocoded to the place or beneath it.
    pub media_count: u64,
    /// Level in the hierarchy.
    pub level: PlaceLevel,
    /// Parent place (division or country), `null` for countries.
    pub parent: Option<PlaceId>,
    /// Names in other languages by language code (`ru`), where GeoNames has them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, String>,
}

impl Example for PlaceInfo {
    fn example() -> Self {
        Self {
            id: PlaceId(17),
            geoname_id: 498_817,
            name: "Saint Petersburg".into(),
            admin1: Some("St.-Petersburg".into()),
            country: "RU".into(),
            lat: 59.93863,
            lon: 30.31413,
            media_count: 5120,
            level: PlaceLevel::City,
            parent: Some(PlaceId(16)),
            names: BTreeMap::from([("ru".into(), "Санкт-Петербург".into())]),
        }
    }
}

/// `GET /places/search?q=`: localities of the embedded geocoder (GeoNames
/// `cities15000`) by name, whether or not any media are there yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceSearchQuery {
    /// Name prefix or word (any language the snapshot has: local, ASCII, Russian);
    /// 1…256 characters.
    pub q: String,
    /// Most results (1…50, default 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Example for PlaceSearchQuery {
    fn example() -> Self {
        Self {
            q: "Петерб".into(),
            limit: Some(10),
        }
    }
}

/// A geocoder locality.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GeocodedPlace {
    /// GeoNames id.
    pub geoname_id: i64,
    /// Name in the local form.
    pub name: String,
    /// Russian name, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_ru: Option<String>,
    /// First-level division name, when known.
    pub admin1: Option<String>,
    /// ISO 3166-1 alpha-2 country code.
    pub country: String,
    /// Latitude of the locality centre.
    pub lat: f64,
    /// Longitude of the locality centre.
    pub lon: f64,
    /// The `places` row of this locality when `GET /places` lists it (visible media are
    /// attached to it).
    pub place_id: Option<PlaceId>,
}

/// `GET /places/search` response, best match first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceSearchResponse {
    /// Matches.
    pub items: Vec<GeocodedPlace>,
}

impl Example for PlaceSearchResponse {
    fn example() -> Self {
        Self {
            items: vec![GeocodedPlace {
                geoname_id: 498_817,
                name: "Saint Petersburg".into(),
                name_ru: Some("Санкт-Петербург".into()),
                admin1: Some("St.-Petersburg".into()),
                country: "RU".into(),
                lat: 59.93863,
                lon: 30.31413,
                place_id: Some(PlaceId(17)),
            }],
        }
    }
}
