//! Saved searches (`saved_searches`): a name and a [`SearchQuery`] AST evaluated by
//! [`crate::query`].

use rusqlite::{Connection, OptionalExtension, Row, params};

use gallery_types::api::searches::{CreateSearchRequest, SavedSearch, UpdateSearchRequest};
use gallery_types::tags::name_key;
use gallery_types::{ChangeEntity, ChangeOp, SavedSearchId, SearchQuery, Timestamp};

use crate::error::{Error, Result};

/// Longest accepted saved-search name, in characters.
pub const MAX_NAME_CHARS: usize = 200;

const COLS: &str = "id, name, query_json, created_at, updated_at";

fn from_row(r: &Row<'_>) -> rusqlite::Result<SavedSearch> {
    let json: String = r.get(2)?;
    let query = serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(SavedSearch {
        id: r.get(0)?,
        name: r.get(1)?,
        query,
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
    })
}

fn normalize_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(Error::invalid("name", "empty"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(Error::invalid("name", "too long"));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::invalid("name", "contains control characters"));
    }
    Ok(name.to_owned())
}

fn validate_query(q: &SearchQuery) -> Result<String> {
    q.validate()
        .map_err(|e| Error::invalid("query", e.to_string()))?;
    Ok(serde_json::to_string(q)?)
}

fn check_name_free(conn: &Connection, key: &str, except: Option<SavedSearchId>) -> Result<()> {
    let taken: Option<SavedSearchId> = conn
        .query_row(
            "SELECT id FROM saved_searches WHERE name_key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    match taken {
        Some(id) if Some(id) != except => Err(Error::AlreadyExists(
            "a saved search with this name exists".into(),
        )),
        _ => Ok(()),
    }
}

/// All saved searches, by name.
pub fn list(conn: &Connection) -> Result<Vec<SavedSearch>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM saved_searches ORDER BY name_key, id"
    ))?;
    let rows = stmt
        .query_map([], from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// One saved search.
pub fn get(conn: &Connection, id: SavedSearchId) -> Result<SavedSearch> {
    conn.query_row(
        &format!("SELECT {COLS} FROM saved_searches WHERE id = ?1"),
        [id],
        from_row,
    )
    .optional()?
    .ok_or(Error::NotFound("saved search"))
}

/// Creates a saved search.
pub fn create(conn: &Connection, r: &CreateSearchRequest, now: Timestamp) -> Result<SavedSearch> {
    let name = normalize_name(&r.name)?;
    let key = name_key(&name);
    let json = validate_query(&r.query)?;
    check_name_free(conn, &key, None)?;
    conn.execute(
        "INSERT INTO saved_searches (name, name_key, query_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![name, key, json, now],
    )?;
    let id = SavedSearchId(conn.last_insert_rowid());
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::SavedSearch,
        id.0,
        ChangeOp::Insert,
        gallery_db::changelog::ChangeScope::Public,
        now,
    )?;
    get(conn, id)
}

/// Renames and/or replaces the query of a saved search.
pub fn update(
    conn: &Connection,
    id: SavedSearchId,
    r: &UpdateSearchRequest,
    now: Timestamp,
) -> Result<SavedSearch> {
    let current = get(conn, id)?;
    let name = match &r.name {
        Some(n) => normalize_name(n)?,
        None => current.name,
    };
    let key = name_key(&name);
    check_name_free(conn, &key, Some(id))?;
    let json = validate_query(r.query.as_ref().unwrap_or(&current.query))?;
    conn.execute(
        "UPDATE saved_searches SET name = ?2, name_key = ?3, query_json = ?4, updated_at = ?5 \
         WHERE id = ?1",
        params![id, name, key, json, now],
    )?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::SavedSearch,
        id.0,
        ChangeOp::Update,
        gallery_db::changelog::ChangeScope::Public,
        now,
    )?;
    get(conn, id)
}

/// Deletes a saved search.
pub fn delete(conn: &Connection, id: SavedSearchId, now: Timestamp) -> Result<()> {
    if conn.execute("DELETE FROM saved_searches WHERE id = ?1", [id])? == 0 {
        return Err(Error::NotFound("saved search"));
    }
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::SavedSearch,
        id.0,
        ChangeOp::Delete,
        gallery_db::changelog::ChangeScope::Public,
        now,
    )?;
    Ok(())
}
