//! The one media query builder (DESIGN.md §4.2 "Saved searches are a JSON query AST
//! evaluated by the same query builder as `/media` filters").
//!
//! `/media` filter parameters are translated into a [`SearchQuery`] AST, a saved
//! search (`search=`) contributes its stored AST, and both are compiled by
//! [`compile`] into one parameterised `WHERE` clause over `media m`. Only the
//! visibility rules (trash, hidden) and the instant range (`from`/`to`) stay outside the
//! AST because the AST has no node for them.
//!
//! Pagination is keyset on `(sort key, id)`. Sort keys that can be NULL (`taken`) are
//! paged in two phases — rows with a key in key order, then rows without one by id —
//! so every phase is an index range scan and "items without capture time" come last
//! in both directions.

use std::collections::BTreeMap;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde::{Deserialize, Serialize};

use gallery_types::api::Page;
use gallery_types::api::common::{Cursor, effective_limit};
use gallery_types::api::map::MapClustersQuery;
use gallery_types::api::media::{
    Bucket, BucketBy, BucketsQuery, BucketsResponse, DeviceRef, FolderEntry, FoldersQuery,
    FoldersResponse, HiddenFilter, MediaListQuery, MediaSort, MediaSummary, OriginCount,
    OriginsQuery, OriginsResponse, SortOrder,
};
use gallery_types::search::{Cmp, DateCmp, KindFilter, ModifiedChange, TextField, TextMode};
use gallery_types::tags::name_key;
use gallery_types::{
    BBox, DeviceId, EventId, ImportRollId, LocalDate, MediaOrigin, PersonId, PlaceId, Rating,
    RootId, SavedSearchId, SearchQuery, TagId, Timestamp, Visibility,
};

use crate::error::{Error, Result};
use crate::rows::{SUMMARY_COLS, summary_from_row};
use crate::sqlfn;

/// Longest accepted free-text query, in characters.
pub const MAX_Q_CHARS: usize = 256;
/// Longest accepted `query=` (AST JSON) parameter, in bytes.
pub const MAX_QUERY_JSON: usize = 16 * 1024;
/// Most whitespace-separated terms in a free-text query.
pub const MAX_Q_TERMS: usize = 16;

/// A SQL fragment with its positional (`?`) parameters.
#[derive(Debug, Default, Clone)]
pub struct SqlBuf {
    /// SQL text.
    pub sql: String,
    /// Parameters, in order of their `?`.
    pub params: Vec<Value>,
}

impl SqlBuf {
    fn push(&mut self, s: &str) -> &mut Self {
        self.sql.push_str(s);
        self
    }

    fn param(&mut self, v: impl Into<Value>) -> &mut Self {
        self.sql.push('?');
        self.params.push(v.into());
        self
    }
}

/// Filters shared by `GET /media` and `GET /media/buckets`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilterParams {
    /// Event.
    pub event: Option<EventId>,
    /// Tag including descendants.
    pub tag: Option<TagId>,
    /// Person (confirmed or manual faces).
    pub person: Option<PersonId>,
    /// Minimum rating.
    pub rating_min: Option<Rating>,
    /// Flag state.
    pub flagged: Option<bool>,
    /// Kind.
    pub kind: Option<KindFilter>,
    /// Captured at or after.
    pub from: Option<Timestamp>,
    /// Captured before.
    pub to: Option<Timestamp>,
    /// Located inside.
    pub bbox: Option<BBox>,
    /// Place.
    pub place: Option<PlaceId>,
    /// Free text.
    pub q: Option<String>,
    /// Saved search.
    pub search: Option<SavedSearchId>,
    /// `true` = only trashed items, otherwise only non-trashed.
    pub trash: Option<bool>,
    /// Hidden items: excluded (default), included, or only them.
    pub hidden: Option<HiddenFilter>,
    /// Import roll.
    pub roll: Option<ImportRollId>,
    /// Import origin.
    pub origin: Option<MediaOrigin>,
    /// Uploading device (implies `origin = device`).
    pub origin_device: Option<DeviceId>,
    /// `true` = only items without capture time, `false` = only items with one.
    pub undated: Option<bool>,
    /// `true` = only items whose master file is missing, `false` = only present ones.
    pub offline: Option<bool>,
    /// Library root of the folder filter.
    pub folder_root: Option<RootId>,
    /// Directory relative to `folder_root` (`None` = the root's top directory).
    pub folder: Option<String>,
    /// Include subdirectories of the folder.
    pub subfolders: Option<bool>,
    /// Local capture day lower bound (inclusive).
    pub local_from: Option<LocalDate>,
    /// Local capture day upper bound (exclusive).
    pub local_to: Option<LocalDate>,
    /// Extra criteria as `SearchQuery` JSON.
    pub query: Option<String>,
}

macro_rules! filter_params_from {
    ($t:ty) => {
        impl From<&$t> for FilterParams {
            fn from(q: &$t) -> FilterParams {
                FilterParams {
                    event: q.event,
                    tag: q.tag,
                    person: q.person,
                    rating_min: q.rating_min,
                    flagged: q.flagged,
                    kind: q.kind,
                    from: q.from,
                    to: q.to,
                    bbox: q.bbox,
                    place: q.place,
                    q: q.q.clone(),
                    search: q.search,
                    trash: q.trash,
                    hidden: q.hidden,
                    roll: q.roll,
                    origin: q.origin,
                    origin_device: q.origin_device,
                    undated: q.undated,
                    offline: q.offline,
                    folder_root: q.folder_root,
                    folder: q.folder.clone(),
                    subfolders: q.subfolders,
                    local_from: q.local_from,
                    local_to: q.local_to,
                    query: q.query.clone(),
                }
            }
        }
    };
}

filter_params_from!(MediaListQuery);
filter_params_from!(BucketsQuery);
filter_params_from!(MapClustersQuery);
filter_params_from!(FoldersQuery);
filter_params_from!(OriginsQuery);

/// A resolved filter: the AST plus the conditions the AST cannot express.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaFilter {
    /// Criteria (an empty `All` matches everything).
    pub query: SearchQuery,
    /// Capture instant lower bound (inclusive).
    pub from: Option<Timestamp>,
    /// Capture instant upper bound (exclusive).
    pub to: Option<Timestamp>,
    /// Local capture day lower bound (inclusive; `taken_local`, as buckets count).
    pub local_from: Option<LocalDate>,
    /// Local capture day upper bound (exclusive).
    pub local_to: Option<LocalDate>,
    /// List trashed items instead of non-trashed ones.
    pub trash: bool,
    /// Hidden items: excluded, included or only them.
    pub hidden: HiddenFilter,
}

impl MediaFilter {
    /// Everything visible by default (non-trashed, non-hidden).
    pub fn all() -> MediaFilter {
        MediaFilter {
            query: SearchQuery::All { of: Vec::new() },
            from: None,
            to: None,
            local_from: None,
            local_to: None,
            trash: false,
            hidden: HiddenFilter::Exclude,
        }
    }

    /// Visible media matching a saved-search AST.
    pub fn search(query: SearchQuery) -> MediaFilter {
        MediaFilter {
            query,
            ..MediaFilter::all()
        }
    }

    /// Translates request parameters, loading the saved search when `search` is given.
    /// `hidden=true|only` is [`Error::Forbidden`] unless `vis` sees hidden items.
    pub fn resolve(conn: &Connection, p: &FilterParams, vis: Visibility) -> Result<MediaFilter> {
        let hidden = p.hidden.unwrap_or(HiddenFilter::Exclude);
        if hidden != HiddenFilter::Exclude && !vis.sees_hidden() {
            return Err(Error::Forbidden("hidden"));
        }
        let mut of = Vec::new();
        if let Some(event) = p.event {
            of.push(SearchQuery::Event { event });
        }
        if let Some(tag) = p.tag {
            of.push(SearchQuery::Tag {
                tag,
                descendants: true,
            });
        }
        if let Some(person) = p.person {
            of.push(SearchQuery::Person { person });
        }
        if let Some(value) = p.rating_min {
            of.push(SearchQuery::Rating {
                cmp: Cmp::Gte,
                value,
            });
        }
        if let Some(value) = p.flagged {
            of.push(SearchQuery::Flagged { value });
        }
        if let Some(kind) = p.kind {
            of.push(SearchQuery::Kind { kind });
        }
        if let Some(bbox) = p.bbox {
            of.push(SearchQuery::Within { bbox });
        }
        if let Some(place) = p.place {
            of.push(SearchQuery::Place { place });
        }
        if let Some(roll) = p.roll {
            of.push(SearchQuery::Roll { roll });
        }
        match (p.origin, p.origin_device) {
            (Some(MediaOrigin::Device) | None, Some(device)) => of.push(SearchQuery::Origin {
                origin: MediaOrigin::Device,
                device: Some(device),
            }),
            (Some(_), Some(_)) => {
                return Err(Error::invalid(
                    "origin_device",
                    "requires `origin=device` (or no `origin`)",
                ));
            }
            (Some(origin), None) => of.push(SearchQuery::Origin {
                origin,
                device: None,
            }),
            (None, None) => {}
        }
        if let Some(q) = &p.q {
            of.extend(free_text(q)?);
        }
        if let Some(undated) = p.undated {
            let unset = SearchQuery::Taken {
                cmp: gallery_types::search::DateCmp::Unset,
                date: None,
                until: None,
            };
            of.push(if undated {
                unset
            } else {
                SearchQuery::Not {
                    of: Box::new(unset),
                }
            });
        }
        if let Some(value) = p.offline {
            of.push(SearchQuery::Offline { value });
        }
        match (p.folder_root, &p.folder) {
            (Some(root), path) => {
                let node = SearchQuery::Folder {
                    root,
                    path: path.clone().unwrap_or_default(),
                    recursive: p.subfolders.unwrap_or(false),
                };
                node.validate()
                    .map_err(|e| Error::invalid("folder", e.reason))?;
                of.push(node);
            }
            (None, Some(_)) => {
                return Err(Error::invalid("folder_root", "required with `folder`"));
            }
            (None, None) => {}
        }
        if let Some(json) = &p.query {
            of.push(parse_query_param(json)?);
        }
        if let Some(id) = p.search {
            of.push(crate::searches::get(conn, id)?.query);
        }
        if let (Some(f), Some(t)) = (p.from, p.to)
            && f > t
        {
            return Err(Error::invalid("from", "`from` is after `to`"));
        }
        if let (Some(f), Some(t)) = (p.local_from, p.local_to)
            && f > t
        {
            return Err(Error::invalid(
                "local_from",
                "`local_from` is after `local_to`",
            ));
        }
        Ok(MediaFilter {
            query: SearchQuery::All { of },
            from: p.from,
            to: p.to,
            local_from: p.local_from,
            local_to: p.local_to,
            trash: p.trash.unwrap_or(false),
            hidden,
        })
    }

    /// Appends the complete condition (without `WHERE`).
    pub fn to_sql(&self, out: &mut SqlBuf) -> Result<()> {
        // The operands of the top-level `All` (request filters, free-text terms, a saved
        // search that was validated on its own when saved) are checked one by one, so
        // wrapping a saved search at the size limits does not push it over them.
        let parts: &[SearchQuery] = match &self.query {
            SearchQuery::All { of } => of,
            other => std::slice::from_ref(other),
        };
        for part in parts {
            part.validate()
                .map_err(|e| Error::invalid("query", e.to_string()))?;
        }
        out.push(if self.trash {
            "m.trashed_at IS NOT NULL"
        } else {
            "m.trashed_at IS NULL"
        });
        match self.hidden {
            HiddenFilter::Exclude => {
                out.push(" AND m.hidden = 0");
            }
            HiddenFilter::Only => {
                out.push(" AND m.hidden = 1");
            }
            HiddenFilter::Include => {}
        }
        if let Some(from) = self.from {
            out.push(" AND m.taken_utc >= ").param(from.as_unix_ms());
        }
        if let Some(to) = self.to {
            out.push(" AND m.taken_utc < ").param(to.as_unix_ms());
        }
        // `taken_local` is `YYYY-MM-DDTHH:MM:SS`: ISO days compare as text, the same
        // prefix `buckets` groups by.
        if let Some(d) = self.local_from {
            out.push(" AND m.taken_local >= ").param(d.to_string());
        }
        if let Some(d) = self.local_to {
            out.push(" AND m.taken_local < ").param(d.to_string());
        }
        if !matches!(&self.query, SearchQuery::All { of } if of.is_empty()) {
            out.push(" AND (");
            compile(&self.query, out);
            out.push(")");
        }
        Ok(())
    }
}

/// Parses the `query=` parameter: a [`SearchQuery`] as JSON (validated with the other
/// parts in [`MediaFilter::to_sql`]).
pub fn parse_query_param(json: &str) -> Result<SearchQuery> {
    if json.len() > MAX_QUERY_JSON {
        return Err(Error::invalid(
            "query",
            format!("longer than {MAX_QUERY_JSON} bytes"),
        ));
    }
    serde_json::from_str(json)
        .map_err(|e| Error::invalid("query", format!("not a search query: {e}")))
}

/// Splits free text into terms, each matching any text field (all terms must match).
pub fn free_text(q: &str) -> Result<Vec<SearchQuery>> {
    if q.chars().count() > MAX_Q_CHARS {
        return Err(Error::invalid(
            "q",
            format!("longer than {MAX_Q_CHARS} characters"),
        ));
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    if terms.len() > MAX_Q_TERMS {
        return Err(Error::invalid(
            "q",
            format!("more than {MAX_Q_TERMS} terms"),
        ));
    }
    Ok(terms
        .into_iter()
        .map(|t| SearchQuery::Text {
            field: TextField::Any,
            mode: TextMode::Contains,
            value: t.to_owned(),
        })
        .collect())
}

/// Compiles an AST node into a boolean SQL expression over `media m`. Every leaf is
/// NULL-free or NULL only where "false" is meant; `Not` coalesces NULL to false before
/// negating.
pub fn compile(q: &SearchQuery, out: &mut SqlBuf) {
    match q {
        SearchQuery::All { of } | SearchQuery::Any { of } => {
            let (empty, joiner) = if matches!(q, SearchQuery::All { .. }) {
                ("1", " AND ")
            } else {
                ("0", " OR ")
            };
            if of.is_empty() {
                out.push(empty);
                return;
            }
            out.push("(");
            for (i, sub) in of.iter().enumerate() {
                if i > 0 {
                    out.push(joiner);
                }
                compile(sub, out);
            }
            out.push(")");
        }
        SearchQuery::Not { of } => {
            out.push("NOT coalesce((");
            compile(of, out);
            out.push("), 0)");
        }
        SearchQuery::Text { field, mode, value } => compile_text(*field, *mode, value, out),
        SearchQuery::Kind { kind } => {
            out.push(match kind {
                KindFilter::Photo => "m.kind = 'photo'",
                KindFilter::Video => "m.kind = 'video'",
                KindFilter::Raw => "(m.kind = 'photo' AND m.format = 'raw')",
            });
        }
        SearchQuery::Format { format } => {
            out.push("m.format = ").param(format.as_str().to_owned());
        }
        SearchQuery::Flagged { value } => {
            // A literal (not a parameter) lets the planner use the partial index
            // `media_flagged`.
            out.push(if *value {
                "m.flagged = 1"
            } else {
                "m.flagged = 0"
            });
        }
        SearchQuery::Offline { value } => {
            // A literal (not a parameter) lets the planner use the partial index
            // `media_offline`.
            out.push(if *value {
                "m.offline = 1"
            } else {
                "m.offline = 0"
            });
        }
        SearchQuery::Modified { value } => {
            if !value {
                out.push("NOT ");
            }
            out.push(
                "(m.edits_json IS NOT NULL OR EXISTS (SELECT 1 FROM media_files ef \
                 WHERE ef.media_id = m.id AND ef.role = 'edited'))",
            );
        }
        SearchQuery::ModifiedBy { change, value } => {
            if !value {
                out.push("NOT ");
            }
            out.push(match change {
                ModifiedChange::Edits => "(m.edits_json IS NOT NULL)",
                ModifiedChange::EditedVersion => {
                    "EXISTS (SELECT 1 FROM media_files ef \
                     WHERE ef.media_id = m.id AND ef.role = 'edited')"
                }
            });
        }
        SearchQuery::Rating { cmp, value } => {
            out.push(match cmp {
                Cmp::Eq => "m.rating = ",
                Cmp::Gte => "m.rating >= ",
                Cmp::Lte => "m.rating <= ",
            })
            .param(i64::from(value.get()));
        }
        SearchQuery::Taken { cmp, date, until } => compile_taken(*cmp, *date, *until, out),
        SearchQuery::Tag { tag, descendants } => {
            if *descendants {
                out.push(
                    "m.id IN (SELECT tm.media_id FROM media_tags tm WHERE tm.tag_id IN \
                     (WITH RECURSIVE sub(id) AS (VALUES (",
                )
                .param(tag.get())
                .push(
                    ") UNION SELECT c.id FROM tags c JOIN sub ON c.parent_id = sub.id) \
                     SELECT id FROM sub))",
                );
            } else {
                out.push("m.id IN (SELECT tm.media_id FROM media_tags tm WHERE tm.tag_id = ")
                    .param(tag.get())
                    .push(")");
            }
        }
        SearchQuery::Untagged => {
            out.push("NOT EXISTS (SELECT 1 FROM media_tags ut WHERE ut.media_id = m.id)");
        }
        SearchQuery::Event { event } => {
            out.push("m.event_id = ").param(event.get());
        }
        SearchQuery::NoEvent => {
            out.push("m.event_id IS NULL");
        }
        SearchQuery::Person { person } => {
            out.push(
                "m.id IN (SELECT pf.media_id FROM faces pf WHERE pf.state IN \
                 ('confirmed', 'manual') AND pf.person_id = ",
            )
            .param(person.get())
            .push(")");
        }
        SearchQuery::Place { place } => {
            // The place and everything beneath it (`geo_places` hierarchy).
            out.push("m.place_id IN (SELECT ")
                .param(place.get())
                .push(" UNION SELECT gp.place_id FROM geo_places gp WHERE gp.country_id = ")
                .param(place.get())
                .push(" OR gp.admin1_id = ")
                .param(place.get())
                .push(")");
        }
        SearchQuery::Within { bbox } => {
            // The R*Tree stores outward-rounded 32-bit floats: it narrows the candidates
            // by overlap, and the exact test runs on `media.lat/lon`.
            out.push("(m.id IN (SELECT g.id FROM media_geo_rtree g WHERE g.max_lat >= ")
                .param(bbox.min_lat)
                .push(" AND g.min_lat <= ")
                .param(bbox.max_lat);
            if bbox.crosses_antimeridian() {
                out.push(" AND (g.max_lon >= ")
                    .param(bbox.min_lon)
                    .push(" OR g.min_lon <= ")
                    .param(bbox.max_lon)
                    .push("))");
            } else {
                out.push(" AND g.max_lon >= ")
                    .param(bbox.min_lon)
                    .push(" AND g.min_lon <= ")
                    .param(bbox.max_lon)
                    .push(")");
            }
            out.push(" AND m.lat >= ")
                .param(bbox.min_lat)
                .push(" AND m.lat <= ")
                .param(bbox.max_lat);
            if bbox.crosses_antimeridian() {
                out.push(" AND (m.lon >= ")
                    .param(bbox.min_lon)
                    .push(" OR m.lon <= ")
                    .param(bbox.max_lon)
                    .push("))");
            } else {
                out.push(" AND m.lon >= ")
                    .param(bbox.min_lon)
                    .push(" AND m.lon <= ")
                    .param(bbox.max_lon)
                    .push(")");
            }
        }
        SearchQuery::HasLocation { value } => {
            out.push(if *value {
                "m.lat IS NOT NULL"
            } else {
                "m.lat IS NULL"
            });
        }
        SearchQuery::Roll { roll } => {
            out.push("m.import_roll_id = ").param(roll.get());
        }
        SearchQuery::Folder {
            root,
            path,
            recursive,
        } => compile_folder(*root, path, *recursive, out),
        SearchQuery::Origin { origin, device } => compile_origin(*origin, *device, out),
    }
}

/// The origin of `media m` as text, over `LEFT JOIN import_rolls ir ON ir.id =
/// m.import_roll_id`: the same classification as [`compile_origin`] (an uploader's roll
/// first, then a Shotwell roll or id, then a reconcile roll, else `other`).
pub(crate) const ORIGIN_CASE: &str = "CASE \
     WHEN ir.source IN ('device', 'web', 'cli') THEN ir.source \
     WHEN ir.source = 'shotwell' OR m.shotwell_id IS NOT NULL THEN 'shotwell' \
     WHEN ir.source = 'reconcile' THEN 'reconcile' \
     ELSE 'other' END";

/// [`SearchQuery::Origin`]: no joins, and NULL only where "false" is meant (an item
/// without a roll is in no uploader's roll).
fn compile_origin(origin: MediaOrigin, device: Option<DeviceId>, out: &mut SqlBuf) {
    match origin {
        MediaOrigin::Device | MediaOrigin::Web | MediaOrigin::Cli => {
            out.push("m.import_roll_id IN (SELECT id FROM import_rolls WHERE source = '")
                .push(origin.as_str())
                .push("'");
            if let Some(device) = device {
                out.push(" AND device_id = ").param(device.get());
            }
            out.push(")");
        }
        MediaOrigin::Shotwell => {
            out.push(
                "(EXISTS (SELECT 1 FROM import_rolls ir WHERE ir.id = m.import_roll_id \
                 AND ir.source = 'shotwell') OR (m.shotwell_id IS NOT NULL AND NOT EXISTS \
                 (SELECT 1 FROM import_rolls ir WHERE ir.id = m.import_roll_id \
                 AND ir.source IN ('device', 'web', 'cli'))))",
            );
        }
        MediaOrigin::Reconcile => {
            out.push(
                "(m.shotwell_id IS NULL AND EXISTS (SELECT 1 FROM import_rolls ir \
                 WHERE ir.id = m.import_roll_id AND ir.source = 'reconcile'))",
            );
        }
        MediaOrigin::Other => {
            out.push(
                "(m.shotwell_id IS NULL AND NOT EXISTS (SELECT 1 FROM import_rolls ir \
                 WHERE ir.id = m.import_roll_id))",
            );
        }
    }
}

/// `rel_path` compares with BINARY collation, so the subtree of `P` is the range
/// `[P + "/", P + "0")` (`'0'` follows `'/'`), served by the `(root_id, rel_path)`
/// index. Direct children have no further `/` after the prefix; `substr` counts
/// characters, not bytes.
fn compile_folder(root: RootId, path: &str, recursive: bool, out: &mut SqlBuf) {
    out.push("(m.root_id = ").param(root.get());
    if path.is_empty() {
        if !recursive {
            out.push(" AND instr(m.rel_path, '/') = 0");
        }
    } else {
        out.push(" AND m.rel_path >= ")
            .param(format!("{path}/"))
            .push(" AND m.rel_path < ")
            .param(format!("{path}0"));
        if !recursive {
            let after = i64::try_from(path.chars().count() + 2).unwrap_or(i64::MAX);
            out.push(" AND instr(substr(m.rel_path, ")
                .param(after)
                .push("), '/') = 0");
        }
    }
    out.push(")");
}

fn compile_taken(
    cmp: DateCmp,
    date: Option<gallery_types::LocalDate>,
    until: Option<gallery_types::LocalDate>,
    out: &mut SqlBuf,
) {
    // `taken_local` is `YYYY-MM-DDTHH:MM:SS`, so ISO dates compare as text: a day D
    // covers `[D, D+1)`.
    let next = |d: gallery_types::LocalDate| d.0.next_day().map(|n| n.to_string());
    match (cmp, date) {
        (DateCmp::Unset, _) => {
            out.push("m.taken_utc IS NULL");
        }
        (DateCmp::On, Some(d)) => {
            out.push("(m.taken_local >= ").param(d.to_string());
            match next(d) {
                Some(n) => out.push(" AND m.taken_local < ").param(n).push(")"),
                None => out.push(")"),
            };
        }
        (DateCmp::After, Some(d)) => match next(d) {
            Some(n) => {
                out.push("m.taken_local >= ").param(n);
            }
            None => {
                out.push("0");
            }
        },
        (DateCmp::Before, Some(d)) => {
            out.push("m.taken_local < ").param(d.to_string());
        }
        (DateCmp::Between, Some(d)) => {
            let end = until.unwrap_or(d);
            out.push("(m.taken_local >= ").param(d.to_string());
            match next(end) {
                Some(n) => out.push(" AND m.taken_local < ").param(n).push(")"),
                None => out.push(")"),
            };
        }
        // Rejected by `SearchQuery::validate`; never matches.
        (_, None) => {
            out.push("0");
        }
    }
}

/// A folded text expression and how to test it.
fn text_predicate(expr: &str, raw: &str, mode: TextMode, key: &str, out: &mut SqlBuf) {
    match mode {
        TextMode::IsSet | TextMode::IsNotSet => {
            out.push("coalesce(trim(").push(raw).push("), '') <> ''");
        }
        TextMode::Contains | TextMode::DoesNotContain => {
            if key.is_empty() {
                out.push("1");
            } else {
                out.push("instr(")
                    .push(expr)
                    .push(", ")
                    .param(key.to_owned())
                    .push(") > 0");
            }
        }
        TextMode::StartsWith => {
            if key.is_empty() {
                out.push("1");
            } else {
                out.push("instr(")
                    .push(expr)
                    .push(", ")
                    .param(key.to_owned())
                    .push(") = 1");
            }
        }
        TextMode::EndsWith => {
            if key.is_empty() {
                out.push("1");
            } else {
                out.push("substr(")
                    .push(expr)
                    .push(", -length(")
                    .param(key.to_owned())
                    .push(")) = ")
                    .param(key.to_owned());
            }
        }
        TextMode::IsExactly => {
            out.push("coalesce(")
                .push(expr)
                .push(", '') = ")
                .param(key.to_owned());
        }
    }
}

/// One text field, positive form (`does_not_contain`/`is_not_set` are negated by the
/// caller). Folding uses `gallery_fold`, which must be registered ([`sqlfn::register`]).
fn text_field(field: TextField, mode: TextMode, key: &str, out: &mut SqlBuf) {
    let direct = |col: &str, out: &mut SqlBuf| {
        let expr = format!("gallery_fold({col})");
        text_predicate(&expr, col, mode, key, out);
    };
    match field {
        TextField::Title => direct("m.title", out),
        TextField::Comment => direct("m.comment", out),
        TextField::FileName => direct("m.file_name", out),
        TextField::EventName => {
            out.push("m.event_id IN (SELECT te.id FROM events te WHERE ");
            text_predicate("gallery_fold(te.name)", "te.name", mode, key, out);
            out.push(")");
        }
        TextField::Tag => {
            // A media item carries a tag's name when it is attached to the tag or to
            // any of its descendants (ancestors are implied).
            out.push(
                "m.id IN (SELECT tt.media_id FROM media_tags tt WHERE tt.tag_id IN \
                 (WITH RECURSIVE sub(id) AS (SELECT tg.id FROM tags tg WHERE ",
            );
            text_predicate("gallery_fold(tg.name)", "tg.name", mode, key, out);
            out.push(
                " UNION SELECT c.id FROM tags c JOIN sub ON c.parent_id = sub.id) \
                 SELECT id FROM sub))",
            );
        }
        TextField::Person => {
            out.push(
                "m.id IN (SELECT tf.media_id FROM faces tf JOIN persons tp ON tp.id = \
                 tf.person_id WHERE tf.state IN ('confirmed', 'manual') AND ",
            );
            text_predicate("gallery_fold(tp.name)", "tp.name", mode, key, out);
            out.push(")");
        }
        TextField::Place => {
            // A media item carries the names (local and Russian) of its place and of
            // the place's division and country.
            out.push(
                "m.place_id IN (WITH tp(id) AS (SELECT tpl.id FROM places tpl \
                 LEFT JOIN geo_places tgp ON tgp.place_id = tpl.id WHERE ",
            );
            text_predicate("gallery_fold(tpl.name)", "tpl.name", mode, key, out);
            out.push(" OR ");
            text_predicate("gallery_fold(tgp.name_ru)", "tgp.name_ru", mode, key, out);
            out.push(
                ") SELECT id FROM tp UNION SELECT gp.place_id FROM geo_places gp \
                 WHERE gp.country_id IN tp OR gp.admin1_id IN tp)",
            );
        }
        TextField::Any => {
            out.push("(");
            for (i, f) in ANY_FIELDS.iter().enumerate() {
                if i > 0 {
                    out.push(" OR ");
                }
                out.push("coalesce(");
                text_field(*f, mode, key, out);
                out.push(", 0)");
            }
            out.push(")");
        }
    }
}

/// Fields searched by [`TextField::Any`] and free text.
const ANY_FIELDS: [TextField; 7] = [
    TextField::Title,
    TextField::Comment,
    TextField::FileName,
    TextField::Tag,
    TextField::EventName,
    TextField::Person,
    TextField::Place,
];

fn compile_text(field: TextField, mode: TextMode, value: &str, out: &mut SqlBuf) {
    let key = name_key(value.trim());
    let negated = matches!(mode, TextMode::DoesNotContain | TextMode::IsNotSet);
    if negated {
        out.push("NOT coalesce((");
    }
    text_field(field, mode, &key, out);
    if negated {
        out.push("), 0)");
    }
}

/// Keyset position of `/media` pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MediaPosition {
    /// Sort the cursor was issued for.
    s: MediaSort,
    /// Direction the cursor was issued for.
    o: SortOrder,
    /// Sort key of the last row (`null` = in the "no key" phase).
    k: serde_json::Value,
    /// Id of the last row.
    id: i64,
}

fn key_to_sql(k: &serde_json::Value, sort: MediaSort) -> Result<Option<Value>> {
    match (k, sort) {
        (serde_json::Value::Null, MediaSort::Taken) => Ok(None),
        (
            serde_json::Value::Number(n),
            MediaSort::Taken | MediaSort::Imported | MediaSort::Rating,
        ) => n
            .as_i64()
            .map(|v| Some(Value::Integer(v)))
            .ok_or(Error::InvalidCursor),
        (serde_json::Value::String(s), MediaSort::Title | MediaSort::FileName) => {
            Ok(Some(Value::Text(s.clone())))
        }
        _ => Err(Error::InvalidCursor),
    }
}

fn key_to_json(v: Value) -> serde_json::Value {
    match v {
        Value::Integer(i) => serde_json::Value::from(i),
        Value::Text(s) => serde_json::Value::from(s),
        Value::Real(f) => serde_json::Value::from(f),
        Value::Null | Value::Blob(_) => serde_json::Value::Null,
    }
}

/// Sort-key expression and whether it can be NULL.
fn sort_key(sort: MediaSort) -> (&'static str, bool) {
    match sort {
        MediaSort::Taken => ("m.taken_utc", true),
        MediaSort::Imported => ("m.imported_at", false),
        MediaSort::Title => (
            "gallery_fold(coalesce(nullif(m.title, ''), m.file_name))",
            false,
        ),
        MediaSort::Rating => ("m.rating", false),
        MediaSort::FileName => ("gallery_fold(m.file_name)", false),
    }
}

/// Default direction: newest first for time sorts, ascending otherwise.
pub fn default_order(sort: MediaSort) -> SortOrder {
    match sort {
        MediaSort::Taken | MediaSort::Imported => SortOrder::Desc,
        MediaSort::Title | MediaSort::Rating | MediaSort::FileName => SortOrder::Asc,
    }
}

/// Builds the SQL of one keyset phase. `with_key`: rows whose key is non-NULL (ordered
/// by key, id), else rows whose key is NULL (ordered by id).
fn phase_sql(
    filter: &MediaFilter,
    sort: MediaSort,
    order: SortOrder,
    with_key: bool,
    after: Option<(Option<Value>, i64)>,
    limit: usize,
) -> Result<SqlBuf> {
    let (key, nullable) = sort_key(sort);
    let (cmp, dir) = match order {
        SortOrder::Asc => (">", "ASC"),
        SortOrder::Desc => ("<", "DESC"),
    };
    let mut q = SqlBuf::default();
    q.push("SELECT ")
        .push(if with_key { key } else { "NULL" })
        .push(", ")
        .push(SUMMARY_COLS)
        .push(" FROM media m WHERE ");
    filter.to_sql(&mut q)?;
    if nullable {
        q.push(" AND ")
            .push(key)
            .push(if with_key { " IS NOT NULL" } else { " IS NULL" });
    }
    match after {
        Some((Some(k), id)) if with_key => {
            q.push(" AND (")
                .push(key)
                .push(", m.id) ")
                .push(cmp)
                .push(" (")
                .param(k)
                .push(", ")
                .param(id)
                .push(")");
        }
        Some((None, id)) if !with_key => {
            q.push(" AND m.id ").push(cmp).push(" ").param(id);
        }
        _ => {}
    }
    if with_key {
        q.push(" ORDER BY ")
            .push(key)
            .push(" ")
            .push(dir)
            .push(", m.id ")
            .push(dir);
    } else {
        q.push(" ORDER BY m.id ").push(dir);
    }
    q.push(" LIMIT ")
        .param(i64::try_from(limit).unwrap_or(i64::MAX));
    Ok(q)
}

fn run_phase(conn: &Connection, q: &SqlBuf, out: &mut Vec<(Value, MediaSummary)>) -> Result<()> {
    let mut stmt = conn.prepare(&q.sql)?;
    let rows = stmt.query_map(params_from_iter(q.params.iter()), |r| {
        Ok((r.get::<_, Value>(0)?, summary_from_row(r, 1)?))
    })?;
    for row in rows {
        out.push(row?);
    }
    Ok(())
}

/// A page of media matching `filter`, sorted and paged by keyset.
pub fn list(
    conn: &Connection,
    filter: &MediaFilter,
    sort: MediaSort,
    order: SortOrder,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<MediaSummary>> {
    sqlfn::register(conn)?;
    let limit = limit as usize;
    let after = match cursor {
        Some(c) => {
            let pos: MediaPosition = c.decode().map_err(|_| Error::InvalidCursor)?;
            if pos.s != sort || pos.o != order || pos.id < 1 {
                return Err(Error::InvalidCursor);
            }
            Some((key_to_sql(&pos.k, sort)?, pos.id))
        }
        None => None,
    };
    let (_, nullable) = sort_key(sort);
    let mut rows: Vec<(Value, MediaSummary)> = Vec::with_capacity(limit + 1);
    let in_null_phase = matches!(after, Some((None, _)));
    if !in_null_phase {
        let q = phase_sql(filter, sort, order, true, after.clone(), limit + 1)?;
        run_phase(conn, &q, &mut rows)?;
    }
    if nullable && rows.len() <= limit {
        let after_null = if in_null_phase { after } else { None };
        let q = phase_sql(
            filter,
            sort,
            order,
            false,
            after_null,
            limit + 1 - rows.len(),
        )?;
        run_phase(conn, &q, &mut rows)?;
    }
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|(k, s)| {
            Cursor::encode(&MediaPosition {
                s: sort,
                o: order,
                k: key_to_json(k.clone()),
                id: s.id.get(),
            })
        })
    } else {
        None
    };
    Ok(Page {
        items: rows.into_iter().map(|(_, s)| s).collect(),
        next,
    })
}

/// `GET /media`: resolves the parameters and lists one page.
pub fn list_media(
    conn: &Connection,
    q: &MediaListQuery,
    vis: Visibility,
) -> Result<Page<MediaSummary>> {
    let filter = MediaFilter::resolve(conn, &FilterParams::from(q), vis)?;
    let sort = q.sort.unwrap_or(MediaSort::Taken);
    let order = q.order.unwrap_or_else(|| default_order(sort));
    list(
        conn,
        &filter,
        sort,
        order,
        effective_limit(q.limit),
        q.cursor.as_ref(),
    )
}

/// `GET /media/buckets`: item counts per capture month or day, newest first; items
/// without capture time form the last bucket (`key: null`).
pub fn buckets(conn: &Connection, q: &BucketsQuery, vis: Visibility) -> Result<BucketsResponse> {
    sqlfn::register(conn)?;
    let filter = MediaFilter::resolve(conn, &FilterParams::from(q), vis)?;
    let by = q.by.unwrap_or(BucketBy::Month);
    let len = match by {
        BucketBy::Month => 7,
        BucketBy::Day => 10,
    };
    let mut sql = SqlBuf::default();
    sql.push(&format!(
        "SELECT substr(m.taken_local, 1, {len}) AS k, count(*) FROM media m WHERE "
    ));
    filter.to_sql(&mut sql)?;
    sql.push(" GROUP BY k ORDER BY k DESC");
    let mut stmt = conn.prepare(&sql.sql)?;
    let buckets = stmt
        .query_map(params_from_iter(sql.params.iter()), |r| {
            Ok(Bucket {
                key: r.get(0)?,
                count: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(BucketsResponse { by, buckets })
}

/// `GET /media/folders`: the directories holding media that match the filters, with
/// direct and subtree counts, their ancestors and one `""` entry per root, in tree
/// pre-order.
pub fn folders(conn: &Connection, q: &FoldersQuery, vis: Visibility) -> Result<FoldersResponse> {
    sqlfn::register(conn)?;
    let filter = MediaFilter::resolve(conn, &FilterParams::from(q), vis)?;
    let mut sql = SqlBuf::default();
    // `rtrim` with every non-`/` character of the path strips the file name.
    sql.push(
        "SELECT m.root_id, rtrim(m.rel_path, replace(m.rel_path, '/', '')) AS dir, count(*) \
         FROM media m WHERE ",
    );
    filter.to_sql(&mut sql)?;
    sql.push(" GROUP BY m.root_id, dir");
    let mut stmt = conn.prepare(&sql.sql)?;
    let rows = stmt.query_map(params_from_iter(sql.params.iter()), |r| {
        Ok((
            r.get::<_, RootId>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    // Keyed by path segments, so a directory sorts right before its subdirectories.
    let mut tree: BTreeMap<(RootId, Vec<String>), (u64, u64)> = BTreeMap::new();
    for row in rows {
        let (root, dir, n) = row?;
        let n = u64::try_from(n).unwrap_or(0);
        let dir = dir.strip_suffix('/').unwrap_or(&dir);
        let segments: Vec<String> = if dir.is_empty() {
            Vec::new()
        } else {
            dir.split('/').map(str::to_owned).collect()
        };
        for depth in 0..=segments.len() {
            let entry = tree.entry((root, segments[..depth].to_vec())).or_default();
            entry.1 += n;
            if depth == segments.len() {
                entry.0 += n;
            }
        }
    }
    let folders = tree
        .into_iter()
        .map(|((root, segments), (count, total))| FolderEntry {
            root,
            path: segments.join("/"),
            count,
            total,
        })
        .collect();
    Ok(FoldersResponse { folders })
}

/// `GET /media/origins`: matching media per origin, phone uploads per device. Only
/// origins with a matching item are listed, so a device's name reaches only callers who
/// see something it uploaded.
pub fn origins(conn: &Connection, q: &OriginsQuery, vis: Visibility) -> Result<OriginsResponse> {
    sqlfn::register(conn)?;
    let filter = MediaFilter::resolve(conn, &FilterParams::from(q), vis)?;
    let mut sql = SqlBuf::default();
    sql.push("SELECT ").push(ORIGIN_CASE).push(
        " AS origin, CASE WHEN ir.source = 'device' THEN ir.device_id END AS device, \
             d.name, d.revoked_at IS NOT NULL, count(*) \
             FROM media m LEFT JOIN import_rolls ir ON ir.id = m.import_roll_id \
             LEFT JOIN devices d ON d.id = ir.device_id AND ir.source = 'device' WHERE ",
    );
    filter.to_sql(&mut sql)?;
    sql.push(" GROUP BY origin, device");
    let mut stmt = conn.prepare(&sql.sql)?;
    let rows = stmt.query_map(params_from_iter(sql.params.iter()), |r| {
        let device = match (
            r.get::<_, Option<DeviceId>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ) {
            (Some(id), Some(name)) => Some(DeviceRef {
                id,
                name,
                revoked: r.get(3)?,
            }),
            _ => None,
        };
        Ok(OriginCount {
            origin: r.get(0)?,
            device,
            count: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
        })
    })?;
    let mut origins = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    origins.sort_by_key(|o| (o.origin, o.device.as_ref().map(|d| d.id)));
    Ok(OriginsResponse { origins })
}

/// Ids of every media item matching `filter` (bulk actions over a search result),
/// capped at `max`.
pub fn matching_ids(
    conn: &Connection,
    filter: &MediaFilter,
    max: usize,
) -> Result<Vec<gallery_types::MediaId>> {
    sqlfn::register(conn)?;
    let mut sql = SqlBuf::default();
    sql.push("SELECT m.id FROM media m WHERE ");
    filter.to_sql(&mut sql)?;
    sql.push(" ORDER BY m.id LIMIT ")
        .param(i64::try_from(max).unwrap_or(i64::MAX));
    let mut stmt = conn.prepare(&sql.sql)?;
    let ids = stmt
        .query_map(params_from_iter(sql.params.iter()), |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// `EXPLAIN QUERY PLAN` of the first-page query of `filter` (diagnostics and index
/// tests): one line per plan row.
pub fn explain_list(
    conn: &Connection,
    filter: &MediaFilter,
    sort: MediaSort,
    order: SortOrder,
) -> Result<Vec<String>> {
    sqlfn::register(conn)?;
    let q = phase_sql(filter, sort, order, true, None, 101)?;
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", q.sql))?;
    let lines = stmt
        .query_map(params_from_iter(q.params.iter()), |r| r.get::<_, String>(3))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(lines)
}

/// Whether a media row exists and `vis` may see it (a hidden item does not exist for
/// [`Visibility::NotHidden`]).
pub(crate) fn media_exists(
    conn: &Connection,
    id: gallery_types::MediaId,
    vis: Visibility,
) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media WHERE id = ?1 AND (?2 OR hidden = 0)",
            rusqlite::params![id, vis.sees_hidden()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}
