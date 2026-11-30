//! Offline reverse geocoding: nearest populated place of the [`Dataset`].
//!
//! Places are indexed as unit vectors on the sphere in a static 3-d k-d tree. The
//! Euclidean (chord) distance between unit vectors is a strictly increasing function
//! of the great-circle distance, so the nearest point in the tree is the nearest place
//! on the globe — across the antimeridian and near the poles without special cases.
//! Reported distances are great-circle distances on the mean Earth sphere.

use std::sync::OnceLock;

use super::dataset::{City, Dataset};

/// Mean Earth radius (IUGG), km.
pub const EARTH_RADIUS_KM: f64 = 6371.0088;
/// Beyond this distance from the nearest place a location is not attributed to it.
pub const CITY_RADIUS_KM: f64 = 30.0;
/// Beyond this distance from the nearest place a location gets no country either
/// ("at sea"). Without country polygons the country of a location is the country of
/// its nearest place, which is reliable only near places.
pub const COUNTRY_RADIUS_KM: f64 = 150.0;

/// Unit vector of a WGS84 position (spherical approximation).
pub fn unit_vector(lat: f64, lon: f64) -> [f64; 3] {
    let (phi, lambda) = (lat.to_radians(), lon.to_radians());
    [
        phi.cos() * lambda.cos(),
        phi.cos() * lambda.sin(),
        phi.sin(),
    ]
}

fn chord2(a: &[f64; 3], b: &[f64; 3]) -> f64 {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
}

/// Great-circle distance for a squared chord length between unit vectors.
fn chord2_to_km(c2: f64) -> f64 {
    let half = (c2.max(0.0).sqrt() / 2.0).min(1.0);
    2.0 * half.asin() * EARTH_RADIUS_KM
}

/// Great-circle distance between two WGS84 positions, km (haversine form).
pub fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    chord2_to_km(chord2(&unit_vector(lat1, lon1), &unit_vector(lat2, lon2)))
}

/// Result of a lookup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Located<'a> {
    /// Within [`CITY_RADIUS_KM`] of a place.
    City {
        /// The place.
        city: &'a City,
        /// Great-circle distance, km.
        distance_km: f64,
    },
    /// Farther than [`CITY_RADIUS_KM`] but within [`COUNTRY_RADIUS_KM`] of a place of
    /// this country.
    Country {
        /// Index into [`Dataset::countries`].
        country: usize,
        /// Distance to the nearest place, km.
        distance_km: f64,
    },
    /// Farther than [`COUNTRY_RADIUS_KM`] from any place.
    AtSea,
}

/// A k-d tree over the places of a dataset.
#[derive(Debug, Clone)]
pub struct Geocoder<'a> {
    data: &'a Dataset,
    /// Points in tree order: the median of every range `[lo, hi)` is at `(lo+hi)/2`.
    points: Vec<[f64; 3]>,
    /// City index of each point.
    cities: Vec<u32>,
    /// Split axis of the node at each position.
    axes: Vec<u8>,
}

impl Geocoder<'static> {
    /// The geocoder over [`Dataset::embedded`], built on first use.
    pub fn embedded() -> &'static Geocoder<'static> {
        static GEO: OnceLock<Geocoder<'static>> = OnceLock::new();
        GEO.get_or_init(|| Geocoder::new(Dataset::embedded()))
    }
}

impl<'a> Geocoder<'a> {
    /// Builds the tree (O(n log² n)).
    pub fn new(data: &'a Dataset) -> Geocoder<'a> {
        let mut items: Vec<([f64; 3], u32)> = data
            .cities
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((unit_vector(c.lat, c.lon), u32::try_from(i).ok()?)))
            .collect();
        let mut axes = vec![0u8; items.len()];
        build(&mut items, &mut axes);
        Geocoder {
            data,
            points: items.iter().map(|(p, _)| *p).collect(),
            cities: items.iter().map(|(_, i)| *i).collect(),
            axes,
        }
    }

    /// The dataset.
    pub fn dataset(&self) -> &'a Dataset {
        self.data
    }

    /// The nearest place and its distance in km, `None` for an empty dataset or a
    /// non-finite position.
    pub fn nearest(&self, lat: f64, lon: f64) -> Option<(&'a City, f64)> {
        if !(lat.is_finite() && lon.is_finite()) || self.points.is_empty() {
            return None;
        }
        let q = unit_vector(lat, lon);
        let mut best = (f64::INFINITY, u32::MAX);
        self.search(&q, 0, self.points.len(), &mut best);
        let city = self.data.cities.get(usize::try_from(best.1).ok()?)?;
        Some((city, chord2_to_km(best.0)))
    }

    /// Classifies a position by its distance to the nearest place.
    pub fn locate(&self, lat: f64, lon: f64) -> Located<'a> {
        match self.nearest(lat, lon) {
            Some((city, d)) if d <= CITY_RADIUS_KM => Located::City {
                city,
                distance_km: d,
            },
            Some((city, d)) if d <= COUNTRY_RADIUS_KM => Located::Country {
                country: city.country,
                distance_km: d,
            },
            _ => Located::AtSea,
        }
    }

    fn search(&self, q: &[f64; 3], lo: usize, hi: usize, best: &mut (f64, u32)) {
        if lo >= hi {
            return;
        }
        let mid = lo + (hi - lo) / 2;
        let p = &self.points[mid];
        let d = chord2(p, q);
        // Equidistant places resolve to the lower dataset index (deterministic).
        let city = self.cities[mid];
        if d < best.0 || (d == best.0 && city < best.1) {
            *best = (d, city);
        }
        let axis = usize::from(self.axes[mid]);
        let delta = q[axis] - p[axis];
        let (near, far) = if delta < 0.0 {
            ((lo, mid), (mid + 1, hi))
        } else {
            ((mid + 1, hi), (lo, mid))
        };
        self.search(q, near.0, near.1, best);
        if delta * delta <= best.0 {
            self.search(q, far.0, far.1, best);
        }
    }
}

/// Arranges `items` so that every range's median is the node splitting it on the axis
/// of largest spread.
fn build(items: &mut [([f64; 3], u32)], axes: &mut [u8]) {
    if items.len() <= 1 {
        return;
    }
    let mut axis = 0;
    let mut spread = f64::NEG_INFINITY;
    for a in 0..3 {
        let (mn, mx) = items
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(mn, mx), (p, _)| {
                (mn.min(p[a]), mx.max(p[a]))
            });
        if mx - mn > spread {
            spread = mx - mn;
            axis = a;
        }
    }
    let mid = items.len() / 2;
    items.select_nth_unstable_by(mid, |a, b| a.0[axis].total_cmp(&b.0[axis]));
    axes[mid] = u8::try_from(axis).unwrap_or(0);
    let (left, rest) = items.split_at_mut(mid);
    let (left_axes, rest_axes) = axes.split_at_mut(mid);
    build(left, left_axes);
    build(&mut rest[1..], &mut rest_axes[1..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SMALL: &str = "#gallery-geodata 1\n#dataset 1\n\
        K\tFJ\t2205218\t-18.14161\t178.44149\tFiji\tФиджи\n\
        K\tRU\t2017370\t55.75204\t37.61781\tRussia\tРоссия\n\
        K\tNO\t3144096\t59.91273\t10.74609\tNorway\tНорвегия\n\
        K\tNZ\t2186224\t-41.28664\t174.77557\tNew Zealand\t\n\
        K\tAQ\t6697173\t-77.846\t166.676\tAntarctica\t\n\
        P\t2198148\t-16.81667\t179.4\tFJ\t\tLabasa\t\t\n\
        P\t2122311\t64.7333\t177.5\tRU\t\tAnadyr\t\tАнадырь\n\
        P\t2729907\t78.22334\t15.64689\tNO\t\tLongyearbyen\t\tЛонгйир\n\
        P\t6255153\t-77.846\t166.676\tAQ\t\tMcMurdo\t\t\n\
        P\t2179537\t-41.28664\t174.77557\tNZ\t\tWellington\t\t\n";

    fn brute(d: &Dataset, lat: f64, lon: f64) -> (&City, f64) {
        let q = unit_vector(lat, lon);
        let mut best: Option<(&City, f64)> = None;
        for c in &d.cities {
            let c2 = chord2(&unit_vector(c.lat, c.lon), &q);
            if best.is_none_or(|(_, b)| c2 < b) {
                best = Some((c, c2));
            }
        }
        let (c, c2) = best.unwrap();
        (c, chord2_to_km(c2))
    }

    #[test]
    fn distances_are_great_circle() {
        // One degree of longitude on the equator.
        let d = distance_km(0.0, 0.0, 0.0, 1.0);
        assert!((d - 111.195).abs() < 0.01, "{d}");
        // Across the antimeridian: 179.5 E to 179.5 W is one degree.
        let d = distance_km(0.0, 179.5, 0.0, -179.5);
        assert!((d - 111.195).abs() < 0.01, "{d}");
        // Pole to pole.
        let d = distance_km(90.0, 0.0, -90.0, 0.0);
        assert!(
            (d - std::f64::consts::PI * EARTH_RADIUS_KM).abs() < 1e-6,
            "{d}"
        );
        // Near the pole all meridians converge.
        assert!(distance_km(89.9999, 0.0, 89.9999, 180.0) < 0.03);
        // Moscow – Saint Petersburg ≈ 634 km.
        let d = distance_km(55.75204, 37.61781, 59.93863, 30.31413);
        assert!((d - 634.0).abs() < 5.0, "{d}");
    }

    #[test]
    fn antimeridian_and_poles() {
        let d = Dataset::parse(SMALL).unwrap();
        let g = Geocoder::new(&d);
        // East of Labasa across 180°: the nearest place is Labasa, not Anadyr.
        let (c, km) = g.nearest(-16.9, -179.9).unwrap();
        assert_eq!(c.name, "Labasa");
        assert!(km < 80.0, "{km}");
        // Chukotka, just west of the antimeridian, from the other side.
        let (c, _) = g.nearest(64.7, -179.99).unwrap();
        assert_eq!(c.name, "Anadyr");
        // The North Pole: Longyearbyen is the nearest.
        let (c, km) = g.nearest(90.0, 0.0).unwrap();
        assert_eq!(c.name, "Longyearbyen");
        assert!((km - distance_km(90.0, 123.0, 78.22334, 15.64689)).abs() < 1e-6);
        // The South Pole: McMurdo, whatever the longitude.
        for lon in [-180.0, -90.0, 0.0, 45.0, 180.0] {
            assert_eq!(g.nearest(-90.0, lon).unwrap().0.name, "McMurdo");
        }
        assert!(matches!(g.locate(-90.0, 0.0), Located::AtSea));
        assert!(matches!(
            g.locate(-16.82, 179.4),
            Located::City { city, .. } if city.name == "Labasa"
        ));
        // 100 km from Wellington: country only.
        let Located::Country { country, .. } = g.locate(-42.1, 174.77557) else {
            panic!("expected country");
        };
        assert_eq!(d.countries[country].code, "NZ");
        assert!(g.nearest(f64::NAN, 0.0).is_none());
    }

    #[test]
    fn embedded_known_coordinates() {
        let g = Geocoder::embedded();
        let city = |lat: f64, lon: f64| match g.locate(lat, lon) {
            Located::City { city, .. } => {
                let d = g.dataset();
                format!("{}/{}", city.name, d.countries[city.country].code)
            }
            other => format!("{other:?}"),
        };
        // The fixture photo's position (Palace Square).
        assert_eq!(city(59.94, 30.31), "Saint Petersburg/RU");
        assert_eq!(city(55.7539, 37.6208), "Moscow/RU");
        // GeoNames lists the Paris arrondissements as places of their own.
        assert_eq!(city(48.8584, 2.2945), "Paris 16 Passy/FR");
        assert_eq!(city(48.8534, 2.3488), "Paris/FR");
        assert_eq!(city(40.6892, -74.0445), "New York City/US");
        assert_eq!(city(-33.8568, 151.2153), "Sydney/AU");
        assert_eq!(city(35.6586, 139.7454), "Minato City/JP");
        assert_eq!(city(-22.9519, -43.2105), "Botafogo/BR");
        assert_eq!(city(64.1466, -21.9426), "Reykjavík/IS");
        assert_eq!(city(78.2232, 15.6267), "Longyearbyen/SJ");
        // Taveuni, east of the antimeridian: 82 km from Labasa (west of it), so Fiji
        // only.
        let Located::Country {
            country,
            distance_km,
        } = g.locate(-16.8, -179.97)
        else {
            panic!("{:?}", g.locate(-16.8, -179.97));
        };
        assert_eq!(g.dataset().countries[country].code, "FJ");
        assert!((70.0..90.0).contains(&distance_km), "{distance_km}");
        // Middle of the Pacific and the South Pole.
        assert_eq!(g.locate(0.0, -150.0), Located::AtSea);
        assert_eq!(g.locate(-90.0, 0.0), Located::AtSea);
    }

    proptest! {
        #[test]
        fn tree_matches_brute_force(lat in -90.0f64..=90.0, lon in -180.0f64..=180.0) {
            let d = Dataset::embedded();
            let g = Geocoder::embedded();
            let (c, km) = g.nearest(lat, lon).unwrap();
            let (b, bkm) = brute(d, lat, lon);
            prop_assert!((km - bkm).abs() < 1e-9, "{} {} vs {} {}", c.name, km, b.name, bkm);
        }
    }
}
