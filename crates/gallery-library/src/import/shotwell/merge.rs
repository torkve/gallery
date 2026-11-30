//! `shotwell_map` access and the three-way field merge.
//!
//! An imported entity's fingerprint is a JSON object of its fields *as last imported*
//! from Shotwell. On a re-run, a field is set to the new Shotwell value only when the
//! Shotwell value changed since the last run **and** the server value still equals the
//! last imported one; otherwise the server value is kept. The fingerprint then records
//! the new Shotwell value, so a server-side change keeps winning on later runs.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use gallery_types::Timestamp;

/// Field name → JSON value.
pub(crate) type Fields = Map<String, Value>;

/// One `shotwell_map` row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MapRow {
    /// `shotwell_key`.
    pub key: String,
    /// `entity_id`.
    pub entity_id: i64,
    /// `imported_fingerprint`.
    pub fingerprint: Fields,
}

/// Every map row of one Shotwell row id (normally one; more after id reuse).
pub(crate) fn lookup(conn: &Connection, table: &str, id: i64) -> rusqlite::Result<Vec<MapRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT shotwell_key, entity_id, imported_fingerprint FROM shotwell_map \
         WHERE source_table = ?1 AND shotwell_id = ?2",
    )?;
    let rows = stmt.query_map(params![table, id], |r| {
        let text: String = r.get(2)?;
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, text))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (key, entity_id, text) = row?;
        let fingerprint = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        out.push(MapRow {
            key,
            entity_id,
            fingerprint,
        });
    }
    Ok(out)
}

/// Whether some map row of `table` already points at `entity_id`.
pub(crate) fn entity_mapped(
    conn: &Connection,
    table: &str,
    entity_id: i64,
) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM shotwell_map WHERE source_table = ?1 AND entity_id = ?2 LIMIT 1",
        )?
        .query_row(params![table, entity_id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Inserts or replaces a map row.
pub(crate) fn store(
    conn: &Connection,
    table: &str,
    id: i64,
    key: &str,
    entity_id: i64,
    fingerprint: &Fields,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let text = Value::Object(fingerprint.clone()).to_string();
    conn.prepare_cached(
        "INSERT INTO shotwell_map (source_table, shotwell_id, shotwell_key, entity_id, \
             imported_fingerprint, first_imported_at, last_imported_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) \
         ON CONFLICT (source_table, shotwell_id, shotwell_key) DO UPDATE SET \
             entity_id = excluded.entity_id, \
             imported_fingerprint = excluded.imported_fingerprint, \
             last_imported_at = CASE WHEN imported_fingerprint = excluded.imported_fingerprint \
                 AND entity_id = excluded.entity_id \
                 THEN last_imported_at ELSE excluded.last_imported_at END",
    )?
    .execute(params![table, id, key, entity_id, text, now])?;
    Ok(())
}

/// Result of [`three_way`].
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Merge {
    /// Fields to set to their new value.
    pub apply: Vec<String>,
    /// Fields whose Shotwell value changed but whose server value had changed too
    /// (server value kept).
    pub kept: Vec<String>,
    /// The fingerprint to store: `last` with every key of `new` replaced.
    pub fingerprint: Fields,
}

/// Three-way merge of the keys present in `new`. A key missing from `cur` is treated
/// as "server value unknown" and never applied; a key missing from `last` (an entity
/// imported before the field existed) is applied only when `cur` is null.
///
/// `new` and `cur` are compared in their stored-text form (serialised and parsed again,
/// as the fingerprint was), so floating-point values compare equal to their
/// fingerprint even where JSON parsing does not reproduce every bit.
pub(crate) fn three_way(new: &Fields, last: &Fields, cur: &Fields) -> Merge {
    let mut m = Merge {
        fingerprint: last.clone(),
        ..Merge::default()
    };
    let new = normalized(new);
    let cur = normalized(cur);
    for (k, n) in &new {
        let c = cur.get(k);
        match last.get(k) {
            Some(l) if l == n => {}
            Some(l) => {
                if c == Some(l) {
                    if c != Some(n) {
                        m.apply.push(k.clone());
                    }
                } else if c != Some(n) {
                    m.kept.push(k.clone());
                }
            }
            None => {
                if c == Some(&Value::Null) && !n.is_null() {
                    m.apply.push(k.clone());
                }
            }
        }
        m.fingerprint.insert(k.clone(), n.clone());
    }
    m
}

/// The fields as they read back from their JSON text.
fn normalized(f: &Fields) -> Fields {
    match serde_json::from_str::<Value>(&Value::Object(f.clone()).to_string()) {
        Ok(Value::Object(m)) => m,
        _ => f.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(v: Value) -> Fields {
        match v {
            Value::Object(m) => m,
            _ => panic!("object"),
        }
    }

    #[test]
    fn three_way_rules() {
        let last = f(json!({"a": 1, "b": 1, "c": 1, "d": 1}));
        let cur = f(json!({"a": 1, "b": 2, "c": 1, "d": 5, "e": null}));
        let new = f(json!({"a": 1, "b": 3, "c": 4, "d": 5, "e": 7}));
        let m = three_way(&new, &last, &cur);
        // a: unchanged; b: both changed → kept; c: Shotwell changed → apply;
        // d: both changed to the same value → nothing; e: new field, server null → apply.
        assert_eq!(m.apply, vec!["c".to_owned(), "e".to_owned()]);
        assert_eq!(m.kept, vec!["b".to_owned()]);
        assert_eq!(
            m.fingerprint,
            f(json!({"a": 1, "b": 3, "c": 4, "d": 5, "e": 7}))
        );
    }

    #[test]
    fn floats_compare_in_stored_form() {
        // A computed face coordinate as stored in the fingerprint text, then read back.
        let x = 1.0 - 0.3 - 0.06 - 0.1 * 3.0;
        let stored = f(serde_json::from_str(&json!({"box": [x]}).to_string()).unwrap());
        let cur = f(json!({"box": [x]}));
        let moved = f(json!({"box": [0.25]}));
        let m = three_way(&moved, &stored, &cur);
        assert_eq!(m.apply, vec!["box".to_owned()]);
        assert!(m.kept.is_empty());
        let m = three_way(&cur, &stored, &cur);
        assert!(m.apply.is_empty() && m.kept.is_empty());
    }

    #[test]
    fn subset_merge_keeps_other_keys() {
        let last = f(json!({"name": "x", "primary": null}));
        let cur = f(json!({"primary": null}));
        let new = f(json!({"primary": 5}));
        let m = three_way(&new, &last, &cur);
        assert_eq!(m.apply, vec!["primary".to_owned()]);
        assert_eq!(m.fingerprint, f(json!({"name": "x", "primary": 5})));
    }
}
