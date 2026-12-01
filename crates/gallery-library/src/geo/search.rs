//! `GET /places/search`: localities of the embedded geocoder by name, including places
//! no media has been attached to yet (setting a location by place name).
//!
//! Every city name form the snapshot has (local, ASCII, Russian) is folded once
//! (NFC + Unicode lowercase, [`name_key`]) into an in-memory index. A query matches a
//! name exactly, as a prefix, or as the prefix of one of its words; results are ranked
//! in that order, then by name.

use std::sync::OnceLock;

use rusqlite::{Connection, params_from_iter};

use gallery_types::PlaceId;
use gallery_types::api::places::GeocodedPlace;
use gallery_types::tags::name_key;

use super::dataset::Dataset;
use crate::error::{Error, Result};

/// Longest accepted query, in characters.
pub const MAX_QUERY_CHARS: usize = 256;
/// Default and largest number of results.
pub const DEFAULT_LIMIT: u32 = 20;
/// Largest `limit`.
pub const MAX_LIMIT: u32 = 50;

/// Folded name forms of one city.
struct Indexed {
    city: usize,
    names: Vec<String>,
}

fn index(data: &'static Dataset) -> &'static [Indexed] {
    static INDEX: OnceLock<Vec<Indexed>> = OnceLock::new();
    INDEX.get_or_init(|| {
        data.cities
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut names = vec![name_key(&c.name)];
                for alt in [c.ascii.as_deref(), c.name_ru.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let k = name_key(alt);
                    if !names.contains(&k) {
                        names.push(k);
                    }
                }
                Indexed { city: i, names }
            })
            .collect()
    })
}

/// How well a folded name matches the folded query (lower is better).
fn rank(name: &str, q: &str) -> Option<u8> {
    if name == q {
        Some(0)
    } else if name.starts_with(q) {
        Some(1)
    } else if name
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| !w.is_empty() && w.starts_with(q))
    {
        Some(2)
    } else {
        None
    }
}

/// Searches the embedded snapshot; `place_id` is filled from existing `places` rows.
pub fn search(conn: &Connection, q: &str, limit: Option<u32>) -> Result<Vec<GeocodedPlace>> {
    let q = q.trim();
    if q.is_empty() || q.chars().count() > MAX_QUERY_CHARS {
        return Err(Error::invalid(
            "q",
            format!("must be 1…{MAX_QUERY_CHARS} characters"),
        ));
    }
    let limit = match limit {
        None => DEFAULT_LIMIT,
        Some(n) if (1..=MAX_LIMIT).contains(&n) => n,
        Some(_) => return Err(Error::invalid("limit", format!("must be 1…{MAX_LIMIT}"))),
    } as usize;
    let data = Dataset::embedded();
    let key = name_key(q);
    let mut hits: Vec<(u8, &str, usize)> = index(data)
        .iter()
        .filter_map(|e| {
            let best = e.names.iter().filter_map(|n| rank(n, &key)).min()?;
            Some((best, data.cities[e.city].name.as_str(), e.city))
        })
        .collect();
    hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    hits.truncate(limit);
    let mut out: Vec<GeocodedPlace> = hits
        .iter()
        .map(|&(_, _, i)| {
            let c = &data.cities[i];
            GeocodedPlace {
                geoname_id: c.geoname_id,
                name: c.name.clone(),
                name_ru: c.name_ru.clone(),
                admin1: c.admin1.map(|a| data.admin1[a].name.clone()),
                country: data.countries[c.country].code.clone(),
                lat: c.lat,
                lon: c.lon,
                place_id: None,
            }
        })
        .collect();
    if !out.is_empty() {
        // Only places `GET /places` lists: one created only for hidden (or trashed)
        // media is not named.
        let listed = super::places::listed_places(conn)?;
        let placeholders = crate::rows::placeholders(out.len());
        let mut stmt = conn.prepare(&format!(
            "SELECT geoname_id, id FROM places WHERE geoname_id IN ({placeholders})"
        ))?;
        let rows = stmt.query_map(params_from_iter(out.iter().map(|p| p.geoname_id)), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, PlaceId>(1)?))
        })?;
        for row in rows {
            let (g, id) = row?;
            if !listed.contains(&id) {
                continue;
            }
            for p in out.iter_mut().filter(|p| p.geoname_id == g) {
                p.place_id = Some(id);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking() {
        assert_eq!(rank("moscow", "moscow"), Some(0));
        assert_eq!(rank("moscow", "mos"), Some(1));
        assert_eq!(rank("nizhniy novgorod", "nov"), Some(2));
        assert_eq!(rank("moscow", "cow"), None);
    }
}
