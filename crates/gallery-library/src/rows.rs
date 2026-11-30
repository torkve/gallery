//! Row ↔ DTO mapping shared by the query and mutation modules.

use rusqlite::types::Type;
use rusqlite::{Connection, Row, params_from_iter};

use gallery_types::api::media::MediaSummary;
use gallery_types::{
    Edits, EventId, LocalDateTime, MediaFormat, MediaId, MediaKind, Orientation, Rating, TakenAt,
    Timestamp,
};

/// Columns of [`summary_from_row`], selected from `media m`.
pub(crate) const SUMMARY_COLS: &str = "m.id, m.kind, m.format, m.taken_utc, m.taken_offset_min, \
     m.taken_local, m.width, m.height, m.orientation, m.edits_json, m.rating, m.flagged, \
     m.hidden, m.trashed_at, m.offline, m.title, m.event_id, m.duration_ms, m.edits_rev, \
     EXISTS (SELECT 1 FROM media_files lf WHERE lf.media_id = m.id AND lf.role = 'live_movie')";

fn conversion(idx: usize, e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e))
}

/// Parses a stored edits document.
pub(crate) fn parse_edits(idx: usize, json: Option<String>) -> rusqlite::Result<Option<Edits>> {
    json.map(|j| serde_json::from_str::<Edits>(&j).map_err(|e| conversion(idx, e)))
        .transpose()
}

/// Displayed dimensions: crop applied, then width and height swapped when the
/// effective orientation turns the image sideways.
pub(crate) fn display_dims(
    width: Option<u32>,
    height: Option<u32>,
    orientation: Orientation,
    edits: Option<&Edits>,
) -> (Option<u32>, Option<u32>) {
    let (mut w, mut h) = (width, height);
    if let Some(c) = edits.and_then(|e| e.crop) {
        w = Some(c.right.saturating_sub(c.left).saturating_add(1));
        h = Some(c.bottom.saturating_sub(c.top).saturating_add(1));
    }
    let effective = edits.and_then(|e| e.orientation).unwrap_or(orientation);
    if effective.swaps_dimensions() {
        (h, w)
    } else {
        (w, h)
    }
}

/// Reads a [`TakenAt`] from `(taken_utc, taken_offset_min, taken_local)` at `idx`.
pub(crate) fn taken_from_row(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<TakenAt>> {
    let utc: Option<Timestamp> = row.get(idx)?;
    let offset: Option<i64> = row.get(idx + 1)?;
    let local: Option<LocalDateTime> = row.get(idx + 2)?;
    Ok(match (utc, local) {
        (Some(utc), Some(local)) => Some(TakenAt {
            utc,
            offset_min: offset.and_then(|o| i16::try_from(o).ok()),
            local,
        }),
        _ => None,
    })
}

fn opt_u32(v: Option<i64>) -> Option<u32> {
    v.and_then(|v| u32::try_from(v).ok())
}

/// Maps [`SUMMARY_COLS`] starting at column `base`.
pub(crate) fn summary_from_row(row: &Row<'_>, base: usize) -> rusqlite::Result<MediaSummary> {
    let edits = parse_edits(base + 9, row.get(base + 9)?)?;
    let orientation: Orientation = row.get(base + 8)?;
    let (width, height) = display_dims(
        opt_u32(row.get(base + 6)?),
        opt_u32(row.get(base + 7)?),
        orientation,
        edits.as_ref(),
    );
    let edits_rev: i64 = row.get(base + 18)?;
    Ok(MediaSummary {
        id: row.get(base)?,
        kind: row.get::<_, MediaKind>(base + 1)?,
        format: row.get::<_, MediaFormat>(base + 2)?,
        taken_at: taken_from_row(row, base + 3)?,
        width,
        height,
        rating: row.get::<_, Rating>(base + 10)?,
        flagged: row.get(base + 11)?,
        hidden: row.get(base + 12)?,
        trashed_at: row.get(base + 13)?,
        offline: row.get(base + 14)?,
        title: row.get(base + 15)?,
        event_id: row.get::<_, Option<EventId>>(base + 16)?,
        duration_ms: row
            .get::<_, Option<i64>>(base + 17)?
            .and_then(|d| u64::try_from(d).ok()),
        edits_rev: u32::try_from(edits_rev).unwrap_or(u32::MAX),
        live: row.get(base + 19)?,
    })
}

/// Loads summaries for `ids`, preserving the order of `ids`; missing ids are omitted.
pub(crate) fn summaries_by_ids(
    conn: &Connection,
    ids: &[MediaId],
) -> rusqlite::Result<Vec<MediaSummary>> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(500) {
        let sql = format!(
            "SELECT {SUMMARY_COLS} FROM media m WHERE m.id IN ({})",
            placeholders(chunk.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter()), |r| summary_from_row(r, 0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut by_id: std::collections::HashMap<MediaId, MediaSummary> =
            rows.into_iter().map(|s| (s.id, s)).collect();
        out.extend(chunk.iter().filter_map(|id| by_id.remove(id)));
    }
    Ok(out)
}

/// `?, ?, …` with `n` placeholders (`n ≥ 1`).
pub(crate) fn placeholders(n: usize) -> String {
    let mut s = String::with_capacity(n * 3);
    for i in 0..n.max(1) {
        if i > 0 {
            s.push_str(", ");
        }
        s.push('?');
    }
    s
}

/// Sorts and de-duplicates a selection.
pub(crate) fn dedup_ids<T: Ord + Copy>(ids: &[T]) -> Vec<T> {
    let mut v = ids.to_vec();
    v.sort_unstable();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use gallery_types::CropBox;

    #[test]
    fn dims_follow_crop_and_orientation() {
        assert_eq!(
            display_dims(Some(6000), Some(4000), Orientation::RightTop, None),
            (Some(4000), Some(6000))
        );
        let edits = Edits {
            crop: Some(CropBox {
                left: 10,
                top: 0,
                right: 109,
                bottom: 49,
            }),
            orientation: Some(Orientation::TopLeft),
            ..Edits::default()
        };
        assert_eq!(
            display_dims(Some(6000), Some(4000), Orientation::RightTop, Some(&edits)),
            (Some(100), Some(50))
        );
    }
}
