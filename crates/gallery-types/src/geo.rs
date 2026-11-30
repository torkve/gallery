//! Geographic values.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::InvalidValue;

/// A WGS84 position (`media.lat`, `media.lon`, `media.alt`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GeoPoint {
    /// Latitude in degrees, −90…90.
    pub lat: f64,
    /// Longitude in degrees, −180…180.
    pub lon: f64,
    /// Altitude in metres above sea level, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<f64>,
}

impl GeoPoint {
    /// Checks the coordinate ranges.
    pub fn validate(&self) -> Result<(), InvalidValue> {
        let ok = self.lat.is_finite()
            && self.lon.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lon)
            && self.alt.is_none_or(f64::is_finite);
        if ok {
            Ok(())
        } else {
            Err(InvalidValue::new(
                "GeoPoint",
                format!("{self:?} is out of range"),
            ))
        }
    }
}

/// A lat/lon bounding box. Wire (query string and JSON): the string
/// `"min_lon,min_lat,max_lon,max_lat"` (GeoJSON `bbox` order, i.e. west,south,east,north).
/// `min_lon > max_lon` denotes a box crossing the antimeridian.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BBox {
    /// West edge.
    pub min_lon: f64,
    /// South edge.
    pub min_lat: f64,
    /// East edge.
    pub max_lon: f64,
    /// North edge.
    pub max_lat: f64,
}

impl BBox {
    /// Whether the box wraps across ±180°.
    pub fn crosses_antimeridian(&self) -> bool {
        self.min_lon > self.max_lon
    }
}

impl fmt::Display for BBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{},{},{},{}",
            self.min_lon, self.min_lat, self.max_lon, self.max_lat
        )
    }
}

impl FromStr for BBox {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || {
            InvalidValue::new(
                "BBox",
                format!("{s:?} is not min_lon,min_lat,max_lon,max_lat"),
            )
        };
        let parts: Vec<f64> = s
            .split(',')
            .map(|p| p.trim().parse::<f64>())
            .collect::<Result<_, _>>()
            .map_err(|_| err())?;
        let [min_lon, min_lat, max_lon, max_lat] = parts[..] else {
            return Err(err());
        };
        let lon_ok = |v: f64| v.is_finite() && (-180.0..=180.0).contains(&v);
        let lat_ok = |v: f64| v.is_finite() && (-90.0..=90.0).contains(&v);
        if !(lon_ok(min_lon) && lon_ok(max_lon) && lat_ok(min_lat) && lat_ok(max_lat))
            || min_lat > max_lat
        {
            return Err(err());
        }
        Ok(Self {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        })
    }
}

impl Serialize for BBox {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for BBox {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for BBox {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "BBox".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Bounding box \"min_lon,min_lat,max_lon,max_lat\" (west,south,east,north)",
            "examples": ["30.2,59.8,30.5,60.0"],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_parse_and_serde() {
        let b: BBox = "30.2,59.8,30.5,60".parse().unwrap();
        assert_eq!(b.min_lat, 59.8);
        assert!(!b.crosses_antimeridian());
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<BBox>(&json).unwrap(), b);
        assert!("1,2,3".parse::<BBox>().is_err());
        assert!("0,10,1,5".parse::<BBox>().is_err());
        assert!(
            "170,0,-170,1"
                .parse::<BBox>()
                .unwrap()
                .crosses_antimeridian()
        );
    }

    #[test]
    fn geo_point_validation() {
        let p = GeoPoint {
            lat: 59.94,
            lon: 30.31,
            alt: None,
        };
        p.validate().unwrap();
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"lat":59.94,"lon":30.31}"#
        );
        assert!(GeoPoint { lat: 91.0, ..p }.validate().is_err());
    }
}
