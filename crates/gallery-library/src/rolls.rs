//! Import rolls ("last import").

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use gallery_types::api::Page;
use gallery_types::api::common::Cursor;
use gallery_types::api::rolls::ImportRoll;

use crate::error::{Error, Result};

#[derive(Debug, Serialize, Deserialize)]
struct RollPosition {
    k: i64,
    id: i64,
}

/// Import rolls, newest first, with their media counts (hidden media never count).
pub fn list(conn: &Connection, limit: u32, cursor: Option<&Cursor>) -> Result<Page<ImportRoll>> {
    let after = cursor
        .map(|c| c.decode::<RollPosition>().map_err(|_| Error::InvalidCursor))
        .transpose()?;
    let (k, id) = after.map_or((i64::MAX, i64::MAX), |p| (p.k, p.id));
    let mut stmt = conn.prepare(
        "SELECT r.id, r.started_at, r.source, r.user_id, r.device_id, \
                (SELECT count(*) FROM media m WHERE m.import_roll_id = r.id AND m.hidden = 0) \
         FROM import_rolls r WHERE (r.started_at, r.id) < (?1, ?2) \
         ORDER BY r.started_at DESC, r.id DESC LIMIT ?3",
    )?;
    let mut items = stmt
        .query_map(params![k, id, i64::from(limit) + 1], |r| {
            Ok(ImportRoll {
                id: r.get(0)?,
                started_at: r.get(1)?,
                source: r.get(2)?,
                user_id: r.get(3)?,
                device_id: r.get(4)?,
                media_count: u64::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items.last().map(|r| {
            Cursor::encode(&RollPosition {
                k: r.started_at.as_unix_ms(),
                id: r.id.get(),
            })
        })
    } else {
        None
    };
    Ok(Page { items, next })
}
