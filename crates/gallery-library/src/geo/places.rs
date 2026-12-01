//! Places: lazy creation of `places` rows from the dataset, place assignment of media,
//! the place hierarchy (`geo_places`), `/places` listing and the dominant place of a
//! set of media.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use gallery_types::api::Page;
use gallery_types::api::common::{Cursor, effective_limit};
use gallery_types::api::media::PlaceRef;
use gallery_types::api::places::{PlaceInfo, PlaceLevel, PlacesQuery};
use gallery_types::tags::name_key;
use gallery_types::{ChangeEntity, ChangeOp, MediaId, PlaceId, Timestamp};

use super::dataset::{Dataset, Entry};
use super::geocoder::{Geocoder, Located};
use gallery_db::changelog::ChangeScope;

use crate::error::{Error, Result};

/// Longest accepted `q` of `GET /places`, in characters.
pub const MAX_Q_CHARS: usize = 256;

struct NewPlace<'a> {
    geoname_id: i64,
    name: &'a str,
    admin1: Option<&'a str>,
    country: &'a str,
    lat: f64,
    lon: f64,
    level: PlaceLevel,
    country_id: Option<PlaceId>,
    admin1_id: Option<PlaceId>,
    name_ru: Option<&'a str>,
}

/// Inserts a `places` row (and its hierarchy row) unless the GeoNames id exists. The
/// insert is recorded for administrators only: a place shows to anybody else once it is
/// listed (visible media there), which [`announce_listed`] records.
fn upsert(conn: &Connection, p: &NewPlace<'_>, now: Timestamp) -> Result<PlaceId> {
    let inserted: Option<PlaceId> = conn
        .query_row(
            "INSERT INTO places (geoname_id, name, admin1, country, lat, lon) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (geoname_id) DO NOTHING RETURNING id",
            params![p.geoname_id, p.name, p.admin1, p.country, p.lat, p.lon],
            |r| r.get(0),
        )
        .optional()?;
    let id = match inserted {
        Some(id) => {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Place,
                id.0,
                ChangeOp::Insert,
                ChangeScope::Restricted,
                now,
            )?;
            id
        }
        None => conn.query_row(
            "SELECT id FROM places WHERE geoname_id = ?1",
            [p.geoname_id],
            |r| r.get(0),
        )?,
    };
    conn.execute(
        "INSERT INTO geo_places (place_id, level, country_id, admin1_id, name_ru) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (place_id) DO UPDATE SET level = excluded.level, \
             country_id = excluded.country_id, admin1_id = excluded.admin1_id, \
             name_ru = excluded.name_ru \
         WHERE level IS NOT excluded.level OR country_id IS NOT excluded.country_id \
             OR admin1_id IS NOT excluded.admin1_id OR name_ru IS NOT excluded.name_ru",
        params![id, p.level, p.country_id, p.admin1_id, p.name_ru],
    )?;
    Ok(id)
}

/// The `places` row of a dataset entry (country, division or locality), created with
/// its ancestors when missing.
pub fn ensure_place(
    conn: &Connection,
    data: &Dataset,
    entry: Entry,
    now: Timestamp,
) -> Result<PlaceId> {
    match entry {
        Entry::Country(i) => {
            let c = &data.countries[i];
            upsert(
                conn,
                &NewPlace {
                    geoname_id: c.geoname_id,
                    name: &c.name,
                    admin1: None,
                    country: &c.code,
                    lat: c.lat,
                    lon: c.lon,
                    level: PlaceLevel::Country,
                    country_id: None,
                    admin1_id: None,
                    name_ru: c.name_ru.as_deref(),
                },
                now,
            )
        }
        Entry::Admin1(i) => {
            let a = &data.admin1[i];
            let country = data
                .country_index(&a.country)
                .ok_or_else(|| Error::invalid("place", "division of an unknown country"))?;
            let country_id = ensure_place(conn, data, Entry::Country(country), now)?;
            upsert(
                conn,
                &NewPlace {
                    geoname_id: a.geoname_id,
                    name: &a.name,
                    admin1: Some(&a.name),
                    country: &a.country,
                    lat: a.lat,
                    lon: a.lon,
                    level: PlaceLevel::Admin1,
                    country_id: Some(country_id),
                    admin1_id: None,
                    name_ru: a.name_ru.as_deref(),
                },
                now,
            )
        }
        Entry::City(i) => {
            let c = &data.cities[i];
            let country = &data.countries[c.country];
            let country_id = ensure_place(conn, data, Entry::Country(c.country), now)?;
            let admin1_id = c
                .admin1
                .map(|a| ensure_place(conn, data, Entry::Admin1(a), now))
                .transpose()?;
            upsert(
                conn,
                &NewPlace {
                    geoname_id: c.geoname_id,
                    name: &c.name,
                    admin1: c.admin1.map(|a| data.admin1[a].name.as_str()),
                    country: &country.code,
                    lat: c.lat,
                    lon: c.lon,
                    level: PlaceLevel::City,
                    country_id: Some(country_id),
                    admin1_id,
                    name_ru: c.name_ru.as_deref(),
                },
                now,
            )
        }
    }
}

/// The place of a position (created lazily), `None` at sea.
pub fn place_for(
    conn: &Connection,
    geocoder: &Geocoder<'_>,
    lat: f64,
    lon: f64,
    now: Timestamp,
) -> Result<Option<PlaceId>> {
    let data = geocoder.dataset();
    let entry = match geocoder.locate(lat, lon) {
        Located::City { city, .. } => data.entry(city.geoname_id),
        Located::Country { country, .. } => Some(Entry::Country(country)),
        Located::AtSea => None,
    };
    entry.map(|e| ensure_place(conn, data, e, now)).transpose()
}

/// Recomputes `media.place_id` from the row's current coordinates and records what it
/// was computed from in `geo_media`. Returns whether `place_id` changed; the caller
/// records the media change. Missing rows are ignored.
pub fn geocode_media(
    conn: &Connection,
    geocoder: &Geocoder<'_>,
    id: MediaId,
    now: Timestamp,
) -> Result<bool> {
    let Some((lat, lon)): Option<(Option<f64>, Option<f64>)> = conn
        .query_row("SELECT lat, lon FROM media WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?
    else {
        return Ok(false);
    };
    let place = match lat.zip(lon) {
        Some((lat, lon)) => place_for(conn, geocoder, lat, lon, now)?,
        None => None,
    };
    let changed = conn.execute(
        "UPDATE media SET place_id = ?2 WHERE id = ?1 AND place_id IS NOT ?2",
        params![id, place],
    )? > 0;
    conn.execute(
        "INSERT INTO geo_media (media_id, geocoded_lat, geocoded_lon, dataset, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (media_id) DO UPDATE SET geocoded_lat = excluded.geocoded_lat, \
             geocoded_lon = excluded.geocoded_lon, dataset = excluded.dataset, \
             updated_at = excluded.updated_at",
        params![id, lat, lon, geocoder.dataset().version, now],
    )?;
    if changed {
        announce_listed(conn, &[id], now)?;
    }
    Ok(changed)
}

/// Places become listed: records a public `insert` of every place in the chains of the
/// places of `items` (the place, its division, its country) that no visible item other
/// than `items` is at — the items just became visible members of them (located there,
/// unhidden, restored from the trash, copied). Call it right after that change, in the
/// same transaction, with every item the change made visible; items that are hidden,
/// trashed or not placed are ignored. A place stays recorded for administrators only
/// until then ([`upsert`]), and answers `404` once no visible item is there any more
/// (no entry is recorded for that).
pub(crate) fn announce_listed(conn: &Connection, items: &[MediaId], now: Timestamp) -> Result<()> {
    let batch = serde_json::to_string(items)?;
    let mut chain_stmt = conn.prepare_cached(
        "SELECT m.place_id, g.admin1_id, g.country_id FROM media m \
         LEFT JOIN geo_places g ON g.place_id = m.place_id \
         WHERE m.id = ?1 AND m.hidden = 0 AND m.trashed_at IS NULL \
           AND m.place_id IS NOT NULL",
    )?;
    let mut others = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM media m LEFT JOIN geo_places g ON g.place_id = m.place_id \
         WHERE m.id NOT IN (SELECT value FROM json_each(?2)) \
           AND m.hidden = 0 AND m.trashed_at IS NULL \
           AND (m.place_id = ?1 OR g.admin1_id = ?1 OR g.country_id = ?1))",
    )?;
    let mut appeared: Vec<PlaceId> = Vec::new();
    for id in items {
        type Chain = (Option<PlaceId>, Option<PlaceId>, Option<PlaceId>);
        let chain: Option<Chain> = chain_stmt
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((place, admin1, country)) = chain else {
            continue;
        };
        for p in [place, admin1, country].into_iter().flatten() {
            if appeared.contains(&p) {
                continue;
            }
            let listed: bool = others.query_row(params![p, batch], |r| r.get(0))?;
            if !listed {
                appeared.push(p);
            }
        }
    }
    gallery_db::changelog::record_changes(
        conn,
        ChangeEntity::Place,
        appeared.iter().map(|p| p.0),
        ChangeOp::Insert,
        ChangeScope::Public,
        now,
    )?;
    Ok(())
}

/// [`geocode_media`] with the embedded geocoder, recording a `change_log` row when the
/// place changed. For writers that change `media.lat/lon` outside the geo code
/// (ingest, Shotwell mapping, phone sync): call it in the same transaction.
pub fn assign_place(conn: &Connection, id: MediaId, now: Timestamp) -> Result<bool> {
    let changed = geocode_media(conn, Geocoder::embedded(), id, now)?;
    if changed {
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Media,
            id.0,
            ChangeOp::Update,
            gallery_db::changelog::media_scope(conn, id.0)?,
            now,
        )?;
    }
    Ok(changed)
}

struct PlaceRow {
    id: PlaceId,
    geoname_id: i64,
    name: String,
    admin1: Option<String>,
    country: String,
    lat: f64,
    lon: f64,
    level: PlaceLevel,
    country_id: Option<PlaceId>,
    admin1_id: Option<PlaceId>,
}

impl PlaceRow {
    fn parent(&self) -> Option<PlaceId> {
        self.admin1_id.or(self.country_id)
    }

    fn info(&self, data: &Dataset, media_count: u64) -> PlaceInfo {
        let mut names = BTreeMap::new();
        if let Some(ru) = data.name_ru(self.geoname_id) {
            names.insert("ru".to_owned(), ru.to_owned());
        }
        PlaceInfo {
            id: self.id,
            geoname_id: self.geoname_id,
            name: self.name.clone(),
            admin1: self.admin1.clone(),
            country: self.country.clone(),
            lat: self.lat,
            lon: self.lon,
            media_count,
            level: self.level,
            parent: self.parent(),
            names,
        }
    }
}

/// Every place with its hierarchy row (places without one count as localities with no
/// parent).
fn all_places(conn: &Connection) -> Result<Vec<PlaceRow>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.geoname_id, p.name, p.admin1, p.country, p.lat, p.lon, \
             coalesce(g.level, 'city'), g.country_id, g.admin1_id \
         FROM places p LEFT JOIN geo_places g ON g.place_id = p.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PlaceRow {
                id: r.get(0)?,
                geoname_id: r.get(1)?,
                name: r.get(2)?,
                admin1: r.get(3)?,
                country: r.get(4)?,
                lat: r.get(5)?,
                lon: r.get(6)?,
                level: r.get(7)?,
                country_id: r.get(8)?,
                admin1_id: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Visible (non-trashed, non-hidden) media per place, rolled up to the ancestors.
fn rolled_up_counts(conn: &Connection, places: &[PlaceRow]) -> Result<HashMap<PlaceId, u64>> {
    let mut stmt = conn.prepare(
        "SELECT place_id, count(*) FROM media \
         WHERE place_id IS NOT NULL AND trashed_at IS NULL AND hidden = 0 GROUP BY place_id",
    )?;
    let direct = stmt
        .query_map([], |r| Ok((r.get::<_, PlaceId>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let by_id: HashMap<PlaceId, &PlaceRow> = places.iter().map(|p| (p.id, p)).collect();
    let mut total: HashMap<PlaceId, u64> = HashMap::new();
    for (place, n) in direct {
        let n = u64::try_from(n).unwrap_or(0);
        *total.entry(place).or_default() += n;
        if let Some(p) = by_id.get(&place) {
            for ancestor in [p.admin1_id, p.country_id].into_iter().flatten() {
                *total.entry(ancestor).or_default() += n;
            }
        }
    }
    Ok(total)
}

/// Keyset position of `/places` pages: (media count, id) of the last row.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct PlacePosition {
    c: u64,
    id: i64,
}

fn matches_q(p: &PlaceRow, data: &Dataset, key: &str) -> bool {
    let hit = |s: &str| name_key(s).contains(key);
    hit(&p.name)
        || data.ascii_name(p.geoname_id).is_some_and(hit)
        || data.name_ru(p.geoname_id).is_some_and(hit)
}

/// `GET /places`.
pub fn list(conn: &Connection, q: &PlacesQuery) -> Result<Page<PlaceInfo>> {
    let data = Dataset::embedded();
    let key = match &q.q {
        Some(s) if s.chars().count() > MAX_Q_CHARS => {
            return Err(Error::invalid(
                "q",
                format!("longer than {MAX_Q_CHARS} characters"),
            ));
        }
        Some(s) => Some(name_key(s.trim())).filter(|k| !k.is_empty()),
        None => None,
    };
    let after = q
        .cursor
        .as_ref()
        .map(|c| {
            c.decode::<PlacePosition>()
                .map_err(|_| Error::InvalidCursor)
        })
        .transpose()?;
    let places = all_places(conn)?;
    let counts = rolled_up_counts(conn, &places)?;
    let mut rows: Vec<(u64, &PlaceRow)> = places
        .iter()
        .filter_map(|p| Some((*counts.get(&p.id).filter(|&&n| n > 0)?, p)))
        .filter(|(_, p)| q.level.is_none_or(|l| p.level == l))
        .filter(|(_, p)| q.parent.is_none_or(|parent| p.parent() == Some(parent)))
        .filter(|(_, p)| key.as_deref().is_none_or(|k| matches_q(p, data, k)))
        .filter(|(n, p)| after.is_none_or(|a| *n < a.c || (*n == a.c && p.id.0 > a.id)))
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.0.cmp(&b.1.id.0)));
    let limit = effective_limit(q.limit) as usize;
    let next = (rows.len() > limit).then(|| {
        let (c, p) = rows[limit - 1];
        Cursor::encode(&PlacePosition { c, id: p.id.0 })
    });
    rows.truncate(limit);
    Ok(Page {
        items: rows.into_iter().map(|(n, p)| p.info(data, n)).collect(),
        next,
    })
}

/// `GET /places/{id}`. Like the listing, a place no visible media is at (rolled up) is
/// `NotFound`: a place created only for hidden (or trashed) media does not show.
pub fn get(conn: &Connection, id: PlaceId) -> Result<PlaceInfo> {
    let places = all_places(conn)?;
    let place = places
        .iter()
        .find(|p| p.id == id)
        .ok_or(Error::NotFound("place"))?;
    let counts = rolled_up_counts(conn, &places)?;
    let n = counts
        .get(&id)
        .copied()
        .filter(|n| *n > 0)
        .ok_or(Error::NotFound("place"))?;
    Ok(place.info(Dataset::embedded(), n))
}

/// Places that visible media are at (rolled up to their ancestors), as `GET /places`
/// lists them.
pub(crate) fn listed_places(conn: &Connection) -> Result<std::collections::HashSet<PlaceId>> {
    let places = all_places(conn)?;
    Ok(rolled_up_counts(conn, &places)?
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(id, _)| id)
        .collect())
}

/// The most frequent place among `media` (events' smart mode names events after it).
#[derive(Debug, Clone, PartialEq)]
pub struct DominantPlace {
    /// The place.
    pub place: PlaceRef,
    /// Its Russian name, when known.
    pub name_ru: Option<String>,
    /// Items of `media` attached to it.
    pub count: u64,
    /// Items of `media` that have a place at all.
    pub located: u64,
}

/// The place most of `media` are attached to (ties: the lower place id); `None` when
/// none has a place. Counts direct attachments, so a locality wins over its country.
pub fn dominant_place(conn: &Connection, media: &[MediaId]) -> Result<Option<DominantPlace>> {
    let ids = serde_json::to_string(media)?;
    let rows: Vec<(PlaceId, i64)> = conn
        .prepare(
            "SELECT place_id, count(*) AS n FROM media \
             WHERE id IN (SELECT value FROM json_each(?1)) AND place_id IS NOT NULL \
             GROUP BY place_id ORDER BY n DESC, place_id",
        )?
        .query_map([ids], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let Some(&(place, n)) = rows.first() else {
        return Ok(None);
    };
    let located = rows
        .iter()
        .map(|(_, n)| u64::try_from(*n).unwrap_or(0))
        .sum();
    let (name, country, geoname_id): (String, String, i64) = conn.query_row(
        "SELECT name, country, geoname_id FROM places WHERE id = ?1",
        [place],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(Some(DominantPlace {
        place: PlaceRef {
            id: place,
            name,
            country,
        },
        name_ru: Dataset::embedded().name_ru(geoname_id).map(str::to_owned),
        count: u64::try_from(n).unwrap_or(0),
        located,
    }))
}

/// `settings` key holding the GeoNames snapshot version the `places` rows were last
/// refreshed from.
pub const PLACES_DATASET_KEY: &str = "geo.places_dataset";

/// What [`refresh_places`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefreshReport {
    /// The stored snapshot version differed, so the rows were compared.
    pub ran: bool,
    /// `places` rows whose name, division, country or coordinates changed.
    pub updated: u64,
}

/// `(name, admin1, country, lat, lon, name_ru)` of a dataset entry.
type EntryValues<'a> = (&'a str, Option<&'a str>, &'a str, f64, f64, Option<&'a str>);

/// The values a dataset entry gives a `places` row: `(name, admin1, country, lat,
/// lon, name_ru)`.
fn entry_values(data: &Dataset, entry: Entry) -> Option<EntryValues<'_>> {
    Some(match entry {
        Entry::Country(i) => {
            let c = data.countries.get(i)?;
            (
                c.name.as_str(),
                None,
                c.code.as_str(),
                c.lat,
                c.lon,
                c.name_ru.as_deref(),
            )
        }
        Entry::Admin1(i) => {
            let a = data.admin1.get(i)?;
            (
                a.name.as_str(),
                Some(a.name.as_str()),
                a.country.as_str(),
                a.lat,
                a.lon,
                a.name_ru.as_deref(),
            )
        }
        Entry::City(i) => {
            let c = data.cities.get(i)?;
            let country = data.countries.get(c.country)?;
            let admin1 = c
                .admin1
                .and_then(|a| data.admin1.get(a))
                .map(|a| a.name.as_str());
            (
                c.name.as_str(),
                admin1,
                country.code.as_str(),
                c.lat,
                c.lon,
                c.name_ru.as_deref(),
            )
        }
    })
}

/// Brings existing `places` rows up to date with `data` when its snapshot version
/// differs from the one recorded in `settings` ([`PLACES_DATASET_KEY`]): name,
/// division, country code and coordinates of every row whose GeoNames id the snapshot
/// still has, plus its `geo_places` row (level, country and division links — new
/// ancestors are created — and the Russian name); each changed row gets a
/// change-log `Update`. Rows whose id vanished from the snapshot are kept as they are
/// (media still reference them). Media places themselves are recomputed by the
/// backfill's stale sweep (`geo_media.dataset`). Run in one write transaction; cheap
/// when the version is unchanged.
pub fn refresh_places(conn: &Connection, data: &Dataset, now: Timestamp) -> Result<RefreshReport> {
    let stored: Option<i64> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [PLACES_DATASET_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|j| serde_json::from_str(&j).ok());
    if stored == Some(data.version) {
        return Ok(RefreshReport::default());
    }
    // A place no visible media are at does not show anywhere (`GET /places`): its
    // refresh is the administrators' business (one created only for hidden media).
    let listed = listed_places(conn)?;
    type Row = (PlaceId, i64, String, Option<String>, String, f64, f64);
    let rows: Vec<Row> = {
        let mut stmt =
            conn.prepare("SELECT id, geoname_id, name, admin1, country, lat, lon FROM places")?;
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut report = RefreshReport {
        ran: true,
        updated: 0,
    };
    for (id, geoname_id, name, admin1, country, lat, lon) in rows {
        let Some(values) = data.entry(geoname_id).and_then(|e| entry_values(data, e)) else {
            continue;
        };
        let (n_name, n_admin1, n_country, n_lat, n_lon, n_ru) = values;
        let changed = n_name != name
            || n_admin1 != admin1.as_deref()
            || n_country != country
            || n_lat != lat
            || n_lon != lon;
        if changed {
            conn.execute(
                "UPDATE places SET name = ?2, admin1 = ?3, country = ?4, lat = ?5, lon = ?6 \
                 WHERE id = ?1",
                params![id, n_name, n_admin1, n_country, n_lat, n_lon],
            )?;
        }
        // The hierarchy too: a division or country may have changed (ancestors are
        // created when missing). A place no visible media are at does not show
        // anywhere: its changes are the administrators' business (one created only for
        // hidden media).
        let scope = if listed.contains(&id) {
            ChangeScope::Public
        } else {
            ChangeScope::Restricted
        };
        let entry = data.entry(geoname_id);
        let (level, country_id, admin1_id) = match entry {
            Some(Entry::Country(_)) | None => (PlaceLevel::Country, None, None),
            Some(Entry::Admin1(i)) => {
                let country = data
                    .admin1
                    .get(i)
                    .and_then(|a| data.country_index(&a.country))
                    .map(|c| ensure_place(conn, data, Entry::Country(c), now))
                    .transpose()?;
                (PlaceLevel::Admin1, country, None)
            }
            Some(Entry::City(i)) => {
                let c = data
                    .cities
                    .get(i)
                    .ok_or_else(|| Error::invalid("place", "dataset index out of range"))?;
                let country = ensure_place(conn, data, Entry::Country(c.country), now)?;
                let admin1 = c
                    .admin1
                    .map(|a| ensure_place(conn, data, Entry::Admin1(a), now))
                    .transpose()?;
                (PlaceLevel::City, Some(country), admin1)
            }
        };
        let ru_changed = conn.execute(
            "INSERT INTO geo_places (place_id, level, country_id, admin1_id, name_ru) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (place_id) DO UPDATE SET level = excluded.level, \
                 country_id = excluded.country_id, admin1_id = excluded.admin1_id, \
                 name_ru = excluded.name_ru \
             WHERE level IS NOT excluded.level OR country_id IS NOT excluded.country_id \
                 OR admin1_id IS NOT excluded.admin1_id OR name_ru IS NOT excluded.name_ru",
            params![id, level, country_id, admin1_id, n_ru],
        )? > 0;
        if changed || ru_changed {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Place,
                id.0,
                ChangeOp::Update,
                scope,
                now,
            )?;
            report.updated += 1;
        }
    }
    // A new hierarchy can list a place that was not listed before (a division that a
    // city with visible media now belongs to, created now or earlier for hidden media):
    // it becomes listed, as in `announce_listed`.
    let mut appeared: Vec<PlaceId> = listed_places(conn)?
        .into_iter()
        .filter(|p| !listed.contains(p))
        .collect();
    appeared.sort_unstable();
    gallery_db::changelog::record_changes(
        conn,
        ChangeEntity::Place,
        appeared.iter().map(|p| p.0),
        ChangeOp::Insert,
        ChangeScope::Public,
        now,
    )?;
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
             updated_at = excluded.updated_at",
        params![PLACES_DATASET_KEY, data.version.to_string(), now],
    )?;
    Ok(report)
}
