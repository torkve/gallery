//! Groups of non-trashed media with identical content: same SHA-256, and — for legacy
//! rows whose SHA-256 is not computed yet — same MD5.
//!
//! Every item is in at most one group. A SHA-256 group takes the rows sharing that
//! hash; an MD5 group is formed only from rows that are in no SHA-256 group (no
//! SHA-256 yet, or a SHA-256 no other row shares) and needs at least one row without
//! a SHA-256 (two hashed rows with different SHA-256 are different content, whatever
//! their MD5). A not yet hashed copy of an item that is already in a SHA-256 group
//! therefore joins that group once the backfill has hashed it.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use gallery_types::api::Page;
use gallery_types::api::common::Cursor;
use gallery_types::api::media::DuplicateGroup;
use gallery_types::{Md5Digest, MediaId, Sha256Digest};

use crate::error::{Error, Result};
use crate::rows::summaries_by_ids;

/// Most members listed per group.
pub const MAX_GROUP: usize = 100;

/// Keyset position: phase (`0` = SHA-256 groups, `1` = MD5 groups) and the last hash.
#[derive(Debug, Serialize, Deserialize)]
struct DupPosition {
    p: u8,
    h: Vec<u8>,
}

/// Rows that may form MD5 groups: not trashed, with an MD5, and in no SHA-256 group.
const MD5_ELIGIBLE: &str = "trashed_at IS NULL AND md5 IS NOT NULL AND (sha256 IS NULL \
     OR sha256 NOT IN (SELECT sha256 FROM media WHERE sha256 IS NOT NULL \
         AND trashed_at IS NULL GROUP BY sha256 HAVING count(*) > 1))";

fn members(conn: &Connection, phase: u8, hash: &[u8]) -> Result<Vec<MediaId>> {
    let sql = if phase == 0 {
        "SELECT id FROM media WHERE sha256 = ?1 AND trashed_at IS NULL ORDER BY id LIMIT ?2"
            .to_owned()
    } else {
        format!("SELECT id FROM media WHERE md5 = ?1 AND {MD5_ELIGIBLE} ORDER BY id LIMIT ?2")
    };
    let mut stmt = conn.prepare_cached(&sql)?;
    let ids = stmt
        .query_map(params![hash, MAX_GROUP as i64], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn hex(bytes: &[u8]) -> String {
    match bytes.len() {
        32 => Sha256Digest::from_slice(bytes)
            .map(|d| d.to_string())
            .unwrap_or_default(),
        16 => Md5Digest::from_slice(bytes)
            .map(|d| d.to_string())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// `GET /duplicates`.
pub fn list(
    conn: &Connection,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<DuplicateGroup>> {
    let pos = cursor
        .map(|c| c.decode::<DupPosition>().map_err(|_| Error::InvalidCursor))
        .transpose()?;
    if pos.as_ref().is_some_and(|p| p.p > 1) {
        return Err(Error::InvalidCursor);
    }
    let limit = limit as usize;
    let mut groups: Vec<(u8, Vec<u8>)> = Vec::new();
    let phases: [(u8, String); 2] = [
        (
            0,
            "SELECT sha256 FROM media WHERE sha256 IS NOT NULL AND trashed_at IS NULL \
             AND sha256 > ?1 GROUP BY sha256 HAVING count(*) > 1 ORDER BY sha256 LIMIT ?2"
                .to_owned(),
        ),
        (
            1,
            format!(
                "SELECT md5 FROM media WHERE {MD5_ELIGIBLE} AND md5 > ?1 GROUP BY md5 \
                 HAVING count(*) > 1 AND sum(sha256 IS NULL) > 0 ORDER BY md5 LIMIT ?2"
            ),
        ),
    ];
    for (phase, sql) in phases {
        let after: Vec<u8> = match &pos {
            Some(p) if p.p == phase => p.h.clone(),
            Some(p) if p.p > phase => continue,
            _ => Vec::new(),
        };
        let want = limit + 1 - groups.len();
        let mut stmt = conn.prepare_cached(&sql)?;
        let hashes = stmt
            .query_map(params![after, want as i64], |r| r.get::<_, Vec<u8>>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        groups.extend(hashes.into_iter().map(|h| (phase, h)));
        if groups.len() > limit {
            break;
        }
    }
    let next = if groups.len() > limit {
        groups.truncate(limit);
        groups.last().map(|(p, h)| {
            Cursor::encode(&DupPosition {
                p: *p,
                h: h.clone(),
            })
        })
    } else {
        None
    };
    let mut items = Vec::with_capacity(groups.len());
    for (phase, h) in groups {
        let ids = members(conn, phase, &h)?;
        items.push(DuplicateGroup {
            hash: hex(&h),
            media: summaries_by_ids(conn, &ids)?,
        });
    }
    Ok(Page { items, next })
}
