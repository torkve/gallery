//! `GET /map/clusters`: server-side grid clustering of located media.
//!
//! The grid is the web-mercator tile grid at level `zoom + 2` (cells of 64 px of a
//! 256-px tile map). Every located item falls into exactly one cell:
//!
//! * column `floor((lon + 180) / 360 · n)`, clamped to `n − 1` for `lon = 180`;
//! * row = number of interior row edges at or above the item's latitude, where
//!   `edge(k) = atan(sinh(π · (1 − 2k/n)))`; items beyond ±85.0511° fall into the edge
//!   rows.
//!
//! Both functions are monotone in their coordinate (IEEE arithmetic is monotone, and
//! the row is defined by comparisons with a fixed sequence of edges), so the cells
//! partition the globe into lat/lon boxes. A cluster's `bbox` is the hull of its items,
//! which lies inside its cell; therefore `GET /media?bbox=<cluster bbox>` with the same
//! filters returns exactly the items of the cluster (f64 `Display` round-trips, and
//! the bbox filter compares the exact `media.lat/lon`).
//!
//! Edges at level `g − 1` are bit-identical to the even edges at level `g` (the
//! ratios `k/2^g` are exact), so cells merge exactly into their parents; a response
//! that would exceed [`MAX_CLUSTERS`] is coarsened that way.

use std::collections::HashMap;
use std::f64::consts::PI;

use rusqlite::{Connection, params_from_iter};

use gallery_types::api::map::{MAX_CLUSTER_ZOOM, MapCluster, MapClustersQuery};
use gallery_types::{BBox, MediaId, Visibility};

use crate::error::{Error, Result};
use crate::query::{FilterParams, MediaFilter, SqlBuf};
use crate::sqlfn;

/// Grid level offset over the map zoom (4×4 cells per tile).
pub const GRID_OFFSET: u8 = 2;
/// Most clusters in one response; denser grids are coarsened.
pub const MAX_CLUSTERS: usize = 2000;

/// Latitude of the top edge of row `k` of a grid with `n` rows (degrees).
fn edge_lat(k: u64, n: u64) -> f64 {
    let ratio = k as f64 / n as f64;
    (PI * (1.0 - 2.0 * ratio)).sinh().atan().to_degrees()
}

/// A web-mercator grid of `2^level × 2^level` cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    level: u8,
}

impl Grid {
    /// The grid at `level` (0…30).
    pub fn new(level: u8) -> Grid {
        Grid {
            level: level.min(30),
        }
    }

    /// The grid used for map zoom `zoom`.
    pub fn for_zoom(zoom: u8) -> Grid {
        Grid::new(zoom.saturating_add(GRID_OFFSET))
    }

    /// Level.
    pub fn level(&self) -> u8 {
        self.level
    }

    fn n(&self) -> u64 {
        1u64 << self.level
    }

    /// Column of a longitude.
    pub fn col(&self, lon: f64) -> u64 {
        let n = self.n();
        let x = (lon + 180.0) / 360.0 * n as f64;
        if x.is_nan() || x <= 0.0 {
            0
        } else {
            (x.floor() as u64).min(n - 1)
        }
    }

    /// Row of a latitude: the number of interior edges `edge(1..n)` that are `>= lat`.
    pub fn row(&self, lat: f64) -> u64 {
        let n = self.n();
        if n == 1 || lat.is_nan() {
            return 0;
        }
        let phi = lat.clamp(-89.999_999, 89.999_999).to_radians();
        let y = (1.0 - (phi.tan() + 1.0 / phi.cos()).ln() / PI) / 2.0 * n as f64;
        let mut r = if y <= 0.0 {
            0
        } else {
            (y.floor() as u64).min(n - 1)
        };
        // Fix the estimate against the exact edge definition.
        while r + 1 < n && edge_lat(r + 1, n) >= lat {
            r += 1;
        }
        while r > 0 && edge_lat(r, n) < lat {
            r -= 1;
        }
        r
    }

    /// West edge of a column.
    pub fn col_west(&self, col: u64) -> f64 {
        (col as f64 / self.n() as f64).mul_add(360.0, -180.0)
    }

    /// The request box widened to whole cells, so panning does not change the clusters
    /// at the view's edges. Rows at the grid's top and bottom extend to the poles.
    pub fn snap(&self, b: &BBox) -> BBox {
        let n = self.n();
        let (c0, c1) = (self.col(b.min_lon), self.col(b.max_lon));
        let (r_top, r_bottom) = (self.row(b.max_lat), self.row(b.min_lat));
        let min_lon = self.col_west(c0).max(-180.0);
        let max_lon = if c1 + 1 >= n {
            180.0
        } else {
            self.col_west(c1 + 1).min(180.0)
        };
        let max_lat = if r_top == 0 { 90.0 } else { edge_lat(r_top, n) };
        let min_lat = if r_bottom + 1 >= n {
            -90.0
        } else {
            edge_lat(r_bottom + 1, n)
        };
        // A box crossing the antimeridian whose snapped ends meet covers every column.
        let (min_lon, max_lon) = if b.crosses_antimeridian() && min_lon <= max_lon {
            (-180.0, 180.0)
        } else {
            (min_lon, max_lon)
        };
        BBox {
            min_lon,
            min_lat: min_lat.min(b.min_lat),
            max_lon,
            max_lat: max_lat.max(b.max_lat),
        }
    }
}

/// Running aggregate of one cell.
#[derive(Debug, Clone, Copy)]
struct Acc {
    count: u64,
    sum_lat: f64,
    sum_lon: f64,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    /// (rating, taken_utc with unknown lowest, id) of the cover.
    cover: (i64, i64, i64),
}

impl Acc {
    fn new(p: &Point) -> Acc {
        Acc {
            count: 1,
            sum_lat: p.lat,
            sum_lon: p.lon,
            min_lat: p.lat,
            max_lat: p.lat,
            min_lon: p.lon,
            max_lon: p.lon,
            cover: p.rank(),
        }
    }

    fn merge(&mut self, o: &Acc) {
        self.count += o.count;
        self.sum_lat += o.sum_lat;
        self.sum_lon += o.sum_lon;
        self.min_lat = self.min_lat.min(o.min_lat);
        self.max_lat = self.max_lat.max(o.max_lat);
        self.min_lon = self.min_lon.min(o.min_lon);
        self.max_lon = self.max_lon.max(o.max_lon);
        self.cover = self.cover.max(o.cover);
    }

    fn cluster(&self) -> MapCluster {
        let n = self.count as f64;
        MapCluster {
            lat: (self.sum_lat / n).clamp(self.min_lat, self.max_lat),
            lon: (self.sum_lon / n).clamp(self.min_lon, self.max_lon),
            count: self.count,
            cover: MediaId(self.cover.2),
            bbox: BBox {
                min_lon: self.min_lon,
                min_lat: self.min_lat,
                max_lon: self.max_lon,
                max_lat: self.max_lat,
            },
        }
    }
}

/// A located item.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Media id.
    pub id: i64,
    /// Latitude.
    pub lat: f64,
    /// Longitude.
    pub lon: f64,
    /// Rating.
    pub rating: i64,
    /// Capture instant (unix ms).
    pub taken_utc: Option<i64>,
}

impl Point {
    /// Cover order: highest rating, then most recent capture (unknown last), then the
    /// highest id.
    fn rank(&self) -> (i64, i64, i64) {
        (self.rating, self.taken_utc.unwrap_or(i64::MIN), self.id)
    }
}

/// Clusters `points` on `grid`, coarsening while there are more than `max` cells.
/// Returns the clusters (ordered by cell) and the grid level used.
pub fn cluster_points(points: &[Point], grid: Grid, max: usize) -> (Vec<MapCluster>, u8) {
    let mut cells: HashMap<(u64, u64), Acc> = HashMap::new();
    for p in points {
        let key = (grid.col(p.lon), grid.row(p.lat));
        match cells.get_mut(&key) {
            Some(a) => a.merge(&Acc::new(p)),
            None => {
                cells.insert(key, Acc::new(p));
            }
        }
    }
    let mut level = grid.level();
    while cells.len() > max.max(1) && level > 0 {
        let mut parent: HashMap<(u64, u64), Acc> = HashMap::with_capacity(cells.len() / 2);
        for ((c, r), a) in cells {
            match parent.get_mut(&(c >> 1, r >> 1)) {
                Some(p) => p.merge(&a),
                None => {
                    parent.insert((c >> 1, r >> 1), a);
                }
            }
        }
        cells = parent;
        level -= 1;
    }
    let mut keyed: Vec<((u64, u64), Acc)> = cells.into_iter().collect();
    keyed.sort_by_key(|(k, _)| (k.1, k.0));
    (keyed.iter().map(|(_, a)| a.cluster()).collect(), level)
}

/// The SQL selecting the located items of a query (bbox snapped to the grid).
fn points_sql(
    conn: &Connection,
    q: &MapClustersQuery,
    grid: Grid,
    vis: Visibility,
) -> Result<SqlBuf> {
    if q.zoom > MAX_CLUSTER_ZOOM {
        return Err(Error::invalid(
            "zoom",
            format!("must be 0…{MAX_CLUSTER_ZOOM}"),
        ));
    }
    let mut params = FilterParams::from(q);
    params.bbox = q.bbox.map(|b| grid.snap(&b));
    let filter = MediaFilter::resolve(conn, &params, vis)?;
    let mut sql = SqlBuf::default();
    sql.sql
        .push_str("SELECT m.id, m.lat, m.lon, m.rating, m.taken_utc FROM media m WHERE ");
    filter.to_sql(&mut sql)?;
    sql.sql
        .push_str(" AND m.lat IS NOT NULL AND m.lon IS NOT NULL");
    Ok(sql)
}

/// `GET /map/clusters`.
pub fn clusters(
    conn: &Connection,
    q: &MapClustersQuery,
    vis: Visibility,
) -> Result<Vec<MapCluster>> {
    sqlfn::register(conn)?;
    let grid = Grid::for_zoom(q.zoom);
    let sql = points_sql(conn, q, grid, vis)?;
    let mut stmt = conn.prepare(&sql.sql)?;
    let points = stmt
        .query_map(params_from_iter(sql.params.iter()), |r| {
            Ok(Point {
                id: r.get(0)?,
                lat: r.get(1)?,
                lon: r.get(2)?,
                rating: r.get(3)?,
                taken_utc: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(cluster_points(&points, grid, MAX_CLUSTERS).0)
}

/// `EXPLAIN QUERY PLAN` of the point query of `q` (index tests).
pub fn explain_clusters(
    conn: &Connection,
    q: &MapClustersQuery,
    vis: Visibility,
) -> Result<Vec<String>> {
    sqlfn::register(conn)?;
    let sql = points_sql(conn, q, Grid::for_zoom(q.zoom), vis)?;
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", sql.sql))?;
    let lines = stmt
        .query_map(params_from_iter(sql.params.iter()), |r| {
            r.get::<_, String>(3)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn grid_edges() {
        let g = Grid::new(0);
        assert_eq!(
            (g.col(-180.0), g.col(180.0), g.row(90.0), g.row(-90.0)),
            (0, 0, 0, 0)
        );
        let g = Grid::new(1);
        assert_eq!(g.col(-180.0), 0);
        assert_eq!(g.col(-0.000_001), 0);
        assert_eq!(g.col(0.0), 1);
        assert_eq!(g.col(180.0), 1);
        // The equator is the edge of rows 0 and 1; an edge belongs to the row below.
        assert_eq!(g.row(0.0), 1);
        assert_eq!(g.row(1e-9), 0);
        assert_eq!(g.row(90.0), 0);
        assert_eq!(g.row(-90.0), 1);
        let g = Grid::new(24);
        let n = 1u64 << 24;
        assert_eq!(g.row(85.06), 0);
        assert_eq!(g.row(-85.06), n - 1);
        assert_eq!(g.col(179.999_999_999), n - 1);
    }

    #[test]
    fn parent_edges_are_identical() {
        for level in 1..=24u8 {
            let n = 1u64 << level;
            for k in [0, 1, n / 3, n / 2, n - 1] {
                assert_eq!(edge_lat(2 * k, 2 * n), edge_lat(k, n));
            }
        }
    }

    #[test]
    fn snapping_widens_to_cells() {
        let g = Grid::new(4);
        let b: BBox = "30.2,59.8,30.5,60".parse().unwrap();
        let s = g.snap(&b);
        assert!(s.min_lon <= b.min_lon && s.max_lon >= b.max_lon);
        assert!(s.min_lat <= b.min_lat && s.max_lat >= b.max_lat);
        assert_eq!(s.min_lon, 22.5);
        assert_eq!(s.max_lon, 45.0);
        let w: BBox = "170,-10,-170,10".parse().unwrap();
        let s = g.snap(&w);
        assert!(s.crosses_antimeridian());
        assert_eq!((s.min_lon, s.max_lon), (157.5, -157.5));
        let all: BBox = "-180,-90,180,90".parse().unwrap();
        assert_eq!(g.snap(&all), all);
    }

    fn point() -> impl Strategy<Value = Point> {
        (
            Just(0i64),
            -90.0f64..=90.0,
            prop_oneof![-180.0f64..=180.0, Just(180.0), Just(-180.0), Just(0.0)],
            -1i64..=5,
            proptest::option::of(0i64..2_000_000_000_000),
        )
            .prop_map(|(id, lat, lon, rating, taken_utc)| Point {
                id,
                lat,
                lon,
                rating,
                taken_utc,
            })
    }

    proptest! {
        #[test]
        fn rows_and_cols_are_monotone(a in -90.0f64..=90.0, b in -90.0f64..=90.0, level in 0u8..=24) {
            let g = Grid::new(level);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(g.row(lo) >= g.row(hi));
            let (lo, hi) = (lo * 2.0, hi * 2.0);
            prop_assert!(g.col(lo) <= g.col(hi));
        }

        #[test]
        fn clusters_partition_the_points(
            raw in proptest::collection::vec(point(), 0..300),
            level in 0u8..=24,
            max in 1usize..50,
        ) {
            // Unique ids, as in the database.
            let points: Vec<Point> = raw.into_iter().enumerate()
                .map(|(i, p)| Point { id: i as i64 + 1, ..p })
                .collect();
            let (clusters, used) = cluster_points(&points, Grid::new(level), max);
            prop_assert!(clusters.len() <= max || used == 0);
            prop_assert_eq!(clusters.iter().map(|c| c.count).sum::<u64>(), points.len() as u64);
            let grid = Grid::new(used);
            for p in &points {
                // Exactly one cluster's bbox holds each point, and it is the cluster of
                // the point's cell.
                let holding: Vec<&MapCluster> = clusters
                    .iter()
                    .filter(|c| c.bbox.min_lat <= p.lat && p.lat <= c.bbox.max_lat
                        && c.bbox.min_lon <= p.lon && p.lon <= c.bbox.max_lon)
                    .collect();
                prop_assert_eq!(holding.len(), 1, "{:?} in {:?}", p, holding);
                let c = holding[0];
                prop_assert_eq!(grid.col(c.bbox.min_lon), grid.col(p.lon));
                prop_assert_eq!(grid.row(c.bbox.max_lat), grid.row(p.lat));
            }
            for c in &clusters {
                prop_assert!(c.bbox.min_lat <= c.lat && c.lat <= c.bbox.max_lat);
                prop_assert!(c.bbox.min_lon <= c.lon && c.lon <= c.bbox.max_lon);
                prop_assert!(!c.bbox.crosses_antimeridian());
                let members: Vec<&Point> = points.iter().filter(|p| {
                    c.bbox.min_lat <= p.lat && p.lat <= c.bbox.max_lat
                        && c.bbox.min_lon <= p.lon && p.lon <= c.bbox.max_lon
                }).collect();
                prop_assert_eq!(members.len() as u64, c.count);
                let best = members.iter().map(|p| p.rank()).max();
                let cover = members.iter().find(|p| p.id == c.cover.0).map(|p| p.rank());
                prop_assert_eq!(cover, best);
                // The bbox round-trips through its wire form.
                let wire: BBox = c.bbox.to_string().parse().unwrap();
                prop_assert_eq!(wire, c.bbox);
            }
        }
    }
}
