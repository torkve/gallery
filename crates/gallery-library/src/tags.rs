//! The tag tree (DESIGN.md §4.2 "Tags").
//!
//! * Names are unique per parent by `name_key` (NFC + Unicode lowercase,
//!   [`gallery_types::tags::name_key`]).
//! * Only explicit attachments are stored in `media_tags`; membership of ancestors is
//!   derived through the tree (recursive CTEs), never stored.
//! * Rename and re-parent are one-row updates; re-parenting under the tag itself or a
//!   descendant is refused (no cycles).
//! * Deleting a tag deletes its subtree (`ON DELETE CASCADE`) and detaches its media.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use gallery_types::api::tags::{CreateTagRequest, TagInfo, UpdateTagRequest};
use gallery_types::tags::{PATH_SEPARATOR, name_key, normalize_name, split_path};
use gallery_types::{ChangeEntity, ChangeOp, MediaId, TagId, Timestamp, Visibility};

use gallery_db::changelog::ChangeScope;

use crate::error::{Error, Result};
use crate::rows::{dedup_ids, placeholders};

/// Deepest accepted tag tree.
pub const MAX_DEPTH: usize = 64;

/// One tag as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagNode {
    /// Id.
    pub id: TagId,
    /// Parent.
    pub parent: Option<TagId>,
    /// Name.
    pub name: String,
    /// Uniqueness key of the name.
    pub key: String,
    /// Creation time.
    pub created_at: Timestamp,
}

/// The whole tree in memory (hundreds of rows; loaded per request).
#[derive(Debug, Clone, Default)]
pub struct TagTree {
    nodes: HashMap<TagId, TagNode>,
}

impl TagTree {
    /// Loads every tag.
    pub fn load(conn: &Connection) -> Result<TagTree> {
        let mut stmt =
            conn.prepare_cached("SELECT id, parent_id, name, name_key, created_at FROM tags")?;
        let nodes = stmt
            .query_map([], |r| {
                Ok(TagNode {
                    id: r.get(0)?,
                    parent: r.get(1)?,
                    name: r.get(2)?,
                    key: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?
            .map(|n| n.map(|n| (n.id, n)))
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(TagTree { nodes })
    }

    /// A tag.
    pub fn get(&self, id: TagId) -> Option<&TagNode> {
        self.nodes.get(&id)
    }

    /// Number of tags.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether there are no tags.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Ids from the root down to `id` (inclusive); `None` for unknown ids or a broken
    /// chain.
    pub fn lineage(&self, id: TagId) -> Option<Vec<TagId>> {
        let mut chain = Vec::new();
        let mut cur = Some(id);
        while let Some(c) = cur {
            if chain.len() > MAX_DEPTH {
                return None;
            }
            let node = self.nodes.get(&c)?;
            chain.push(c);
            cur = node.parent;
        }
        chain.reverse();
        Some(chain)
    }

    /// `/`-separated full path.
    pub fn path(&self, id: TagId) -> Option<String> {
        let names: Vec<&str> = self
            .lineage(id)?
            .into_iter()
            .filter_map(|i| self.nodes.get(&i).map(|n| n.name.as_str()))
            .collect();
        Some(names.join(&PATH_SEPARATOR.to_string()))
    }

    /// Whether `id` is `ancestor` or lies below it.
    pub fn is_within(&self, id: TagId, ancestor: TagId) -> bool {
        self.lineage(id).is_some_and(|l| l.contains(&ancestor))
    }

    /// Direct children of `parent` (`None` = roots).
    pub fn children(&self, parent: Option<TagId>) -> Vec<&TagNode> {
        let mut v: Vec<&TagNode> = self.nodes.values().filter(|n| n.parent == parent).collect();
        v.sort_by(|a, b| (&a.key, a.id).cmp(&(&b.key, b.id)));
        v
    }

    /// `id` and every descendant.
    pub fn subtree(&self, id: TagId) -> Vec<TagId> {
        let mut out = vec![id];
        let mut i = 0;
        while i < out.len() {
            let cur = out[i];
            out.extend(
                self.nodes
                    .values()
                    .filter(|n| n.parent == Some(cur))
                    .map(|n| n.id),
            );
            i += 1;
        }
        out
    }

    /// Levels of the subtree rooted at `id` (1 for a leaf).
    pub fn height(&self, id: TagId) -> usize {
        let base = self.lineage(id).map_or(1, |l| l.len());
        self.subtree(id)
            .iter()
            .filter_map(|d| self.lineage(*d).map(|l| l.len()))
            .max()
            .unwrap_or(base)
            .saturating_sub(base)
            + 1
    }

    /// Sort key giving depth-first order (parents before children, siblings by name).
    fn order_key(&self, id: TagId) -> Vec<(String, i64)> {
        self.lineage(id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| self.nodes.get(&i).map(|n| (n.key.clone(), n.id.get())))
            .collect()
    }
}

fn counts(conn: &Connection) -> Result<(HashMap<TagId, u64>, HashMap<TagId, u64>)> {
    let mut own = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT mt.tag_id, count(*) FROM media_tags mt JOIN media m ON m.id = mt.media_id \
         WHERE m.trashed_at IS NULL AND m.hidden = 0 GROUP BY mt.tag_id",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, TagId>(0)?, r.get::<_, i64>(1)?)))? {
        let (id, n) = row?;
        own.insert(id, u64::try_from(n).unwrap_or(0));
    }
    let mut total = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE closure(anc, des) AS ( \
             SELECT id, id FROM tags \
             UNION ALL SELECT c.anc, t.id FROM closure c JOIN tags t ON t.parent_id = c.des) \
         SELECT c.anc, count(DISTINCT mt.media_id) FROM closure c \
         JOIN media_tags mt ON mt.tag_id = c.des \
         JOIN media m ON m.id = mt.media_id AND m.trashed_at IS NULL AND m.hidden = 0 \
         GROUP BY c.anc",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, TagId>(0)?, r.get::<_, i64>(1)?)))? {
        let (id, n) = row?;
        total.insert(id, u64::try_from(n).unwrap_or(0));
    }
    Ok((own, total))
}

fn info(tree: &TagTree, id: TagId, own: u64, total: u64) -> Option<TagInfo> {
    let n = tree.get(id)?;
    Some(TagInfo {
        id,
        parent_id: n.parent,
        name: n.name.clone(),
        path: tree.path(id)?,
        media_count: own,
        total_count: total,
        created_at: n.created_at,
    })
}

/// Every tag, parents before children, siblings by name; counts cover media neither
/// trashed nor hidden (`total_count` = attached to the tag or any descendant, each item
/// once).
pub fn list(conn: &Connection) -> Result<Vec<TagInfo>> {
    let tree = TagTree::load(conn)?;
    let (own, total) = counts(conn)?;
    let mut ids: Vec<TagId> = tree.nodes.keys().copied().collect();
    ids.sort_by_cached_key(|id| tree.order_key(*id));
    Ok(ids
        .into_iter()
        .filter_map(|id| {
            info(
                &tree,
                id,
                own.get(&id).copied().unwrap_or(0),
                total.get(&id).copied().unwrap_or(0),
            )
        })
        .collect())
}

/// One tag with counts.
pub fn get(conn: &Connection, id: TagId) -> Result<TagInfo> {
    let tree = TagTree::load(conn)?;
    if tree.get(id).is_none() {
        return Err(Error::NotFound("tag"));
    }
    let own: i64 = conn.query_row(
        "SELECT count(*) FROM media_tags mt JOIN media m ON m.id = mt.media_id \
         WHERE mt.tag_id = ?1 AND m.trashed_at IS NULL AND m.hidden = 0",
        [id],
        |r| r.get(0),
    )?;
    let sub = tree.subtree(id);
    let total: i64 = conn.query_row(
        &format!(
            "SELECT count(DISTINCT mt.media_id) FROM media_tags mt JOIN media m ON m.id = \
             mt.media_id WHERE m.trashed_at IS NULL AND m.hidden = 0 AND mt.tag_id IN ({})",
            placeholders(sub.len())
        ),
        params_from_iter(sub.iter()),
        |r| r.get(0),
    )?;
    info(
        &tree,
        id,
        u64::try_from(own).unwrap_or(0),
        u64::try_from(total).unwrap_or(0),
    )
    .ok_or(Error::NotFound("tag"))
}

fn find_child(conn: &Connection, parent: Option<TagId>, key: &str) -> Result<Option<TagId>> {
    Ok(conn
        .query_row(
            "SELECT id FROM tags WHERE ifnull(parent_id, 0) = ifnull(?1, 0) AND name_key = ?2",
            params![parent, key],
            |r| r.get(0),
        )
        .optional()?)
}

fn insert(conn: &Connection, parent: Option<TagId>, name: &str, now: Timestamp) -> Result<TagId> {
    conn.execute(
        "INSERT INTO tags (parent_id, name, name_key, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![parent, name, name_key(name), now],
    )?;
    let id = TagId(conn.last_insert_rowid());
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Tag,
        id.0,
        ChangeOp::Insert,
        ChangeScope::Public,
        now,
    )?;
    Ok(id)
}

fn depth_of(conn: &Connection, id: Option<TagId>) -> Result<usize> {
    match id {
        None => Ok(0),
        Some(id) => TagTree::load(conn)?
            .lineage(id)
            .map(|l| l.len())
            .ok_or(Error::NotFound("tag")),
    }
}

/// Finds or creates the tag at `path` (normalised segments), creating missing
/// ancestors. Returns the tag and whether the last segment was created. Used by
/// `POST /tags` and by album → tag mapping.
pub fn ensure_path(conn: &Connection, path: &str, now: Timestamp) -> Result<(TagId, bool)> {
    let segments = split_path(path).map_err(|e| Error::invalid("path", e.reason))?;
    if segments.len() > MAX_DEPTH {
        return Err(Error::invalid("path", "too deep"));
    }
    let mut parent: Option<TagId> = None;
    let mut created = false;
    for seg in &segments {
        let key = name_key(seg);
        match find_child(conn, parent, &key)? {
            Some(id) => {
                parent = Some(id);
                created = false;
            }
            None => {
                parent = Some(insert(conn, parent, seg, now)?);
                created = true;
            }
        }
    }
    parent
        .map(|id| (id, created))
        .ok_or_else(|| Error::invalid("path", "empty"))
}

/// `POST /tags`: by `path`, or by `name` + optional `parent_id`. Returns the tag and
/// whether it was created (`false` = it already existed).
pub fn create(conn: &Connection, r: &CreateTagRequest, now: Timestamp) -> Result<(TagInfo, bool)> {
    let (id, created) = match (&r.path, &r.name) {
        (Some(path), None) if r.parent_id.is_none() => ensure_path(conn, path, now)?,
        (None, Some(name)) => {
            let name = normalize_name(name).map_err(|e| Error::invalid("name", e.reason))?;
            if let Some(p) = r.parent_id {
                match depth_of(conn, Some(p)) {
                    Err(Error::NotFound(_)) => {
                        return Err(Error::invalid("parent_id", "no such tag"));
                    }
                    Err(e) => return Err(e),
                    Ok(d) if d >= MAX_DEPTH => {
                        return Err(Error::invalid("parent_id", "too deep"));
                    }
                    Ok(_) => {}
                }
            }
            match find_child(conn, r.parent_id, &name_key(&name))? {
                Some(id) => (id, false),
                None => (insert(conn, r.parent_id, &name, now)?, true),
            }
        }
        _ => {
            return Err(Error::invalid(
                "path",
                "give either `path`, or `name` with an optional `parent_id`",
            ));
        }
    };
    Ok((get(conn, id)?, created))
}

/// `PATCH /tags/{id}`: rename and/or re-parent.
pub fn update(
    conn: &Connection,
    id: TagId,
    r: &UpdateTagRequest,
    now: Timestamp,
) -> Result<TagInfo> {
    let tree = TagTree::load(conn)?;
    let node = tree.get(id).ok_or(Error::NotFound("tag"))?.clone();
    let name = match &r.name {
        Some(n) => normalize_name(n).map_err(|e| Error::invalid("name", e.reason))?,
        None => node.name.clone(),
    };
    let parent = match r.parent_id {
        Some(p) => p,
        None => node.parent,
    };
    if let Some(p) = parent {
        if tree.get(p).is_none() {
            return Err(Error::invalid("parent_id", "no such tag"));
        }
        if tree.is_within(p, id) {
            return Err(Error::invalid(
                "parent_id",
                "a tag cannot be moved below itself or its descendants",
            ));
        }
        let height = tree.height(id);
        if tree.lineage(p).map_or(MAX_DEPTH, |l| l.len()) + height > MAX_DEPTH {
            return Err(Error::invalid("parent_id", "too deep"));
        }
    }
    let key = name_key(&name);
    if let Some(other) = find_child(conn, parent, &key)?
        && other != id
    {
        return Err(Error::AlreadyExists(
            "a tag with this name exists under that parent".into(),
        ));
    }
    if name != node.name || parent != node.parent {
        conn.execute(
            "UPDATE tags SET name = ?2, name_key = ?3, parent_id = ?4 WHERE id = ?1",
            params![id, name, key, parent],
        )?;
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Tag,
            id.0,
            ChangeOp::Update,
            ChangeScope::Public,
            now,
        )?;
    }
    get(conn, id)
}

fn media_of(conn: &Connection, tags: &[TagId]) -> Result<Vec<MediaId>> {
    let mut out = BTreeSet::new();
    for chunk in tags.chunks(500) {
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT media_id FROM media_tags WHERE tag_id IN ({})",
            placeholders(chunk.len())
        ))?;
        for id in stmt.query_map(params_from_iter(chunk.iter()), |r| r.get::<_, MediaId>(0))? {
            out.insert(id?);
        }
    }
    Ok(out.into_iter().collect())
}

/// `DELETE /tags/{id}`: deletes the tag and its subtree; media are detached.
pub fn delete(conn: &Connection, id: TagId, now: Timestamp) -> Result<()> {
    let tree = TagTree::load(conn)?;
    if tree.get(id).is_none() {
        return Err(Error::NotFound("tag"));
    }
    let sub = tree.subtree(id);
    let media = media_of(conn, &sub)?;
    conn.execute("DELETE FROM tags WHERE id = ?1", [id])?;
    gallery_db::changelog::record_changes(
        conn,
        ChangeEntity::Tag,
        sub.iter().map(|t| t.0),
        ChangeOp::Delete,
        ChangeScope::Public,
        now,
    )?;
    gallery_db::changelog::record_media_changes(
        conn,
        media.iter().map(|m| m.0),
        ChangeOp::Update,
        now,
    )?;
    Ok(())
}

/// Merges `src` into `dst`: media re-attached, children moved (merging recursively on
/// name collisions), `src` deleted.
fn merge_into(conn: &Connection, src: TagId, dst: TagId, now: Timestamp) -> Result<()> {
    let media = media_of(conn, &[src])?;
    conn.execute(
        "INSERT OR IGNORE INTO media_tags (media_id, tag_id) \
         SELECT media_id, ?2 FROM media_tags WHERE tag_id = ?1",
        params![src, dst],
    )?;
    conn.execute("DELETE FROM media_tags WHERE tag_id = ?1", [src])?;
    gallery_db::changelog::record_media_changes(
        conn,
        media.iter().map(|m| m.0),
        ChangeOp::Update,
        now,
    )?;
    // `src` is deleted below; until then its key must not shadow a child of the same
    // name moving up beside it (`Trips/Italy/Italy` merged into `Trips`). The temporary
    // key cannot collide: real keys never contain U+0000.
    conn.execute(
        "UPDATE tags SET name_key = char(0) || 'merging-' || id WHERE id = ?1",
        [src],
    )?;
    let tree = TagTree::load(conn)?;
    let children: Vec<TagNode> = tree.children(Some(src)).into_iter().cloned().collect();
    for child in children {
        match find_child(conn, Some(dst), &child.key)?.filter(|t| *t != src) {
            Some(twin) => merge_into(conn, child.id, twin, now)?,
            None => {
                conn.execute(
                    "UPDATE tags SET parent_id = ?2 WHERE id = ?1",
                    params![child.id, dst],
                )?;
                gallery_db::changelog::record_change(
                    conn,
                    ChangeEntity::Tag,
                    child.id.0,
                    ChangeOp::Update,
                    ChangeScope::Public,
                    now,
                )?;
            }
        }
    }
    conn.execute("DELETE FROM tags WHERE id = ?1", [src])?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Tag,
        src.0,
        ChangeOp::Delete,
        ChangeScope::Public,
        now,
    )?;
    Ok(())
}

/// `POST /tags/merge`.
pub fn merge(conn: &Connection, tags: &[TagId], into: TagId, now: Timestamp) -> Result<TagInfo> {
    let tree = TagTree::load(conn)?;
    if tree.get(into).is_none() {
        return Err(Error::NotFound("tag"));
    }
    let tags = dedup_ids(tags);
    if let Some(missing) = tags.iter().find(|t| tree.get(**t).is_none()) {
        return Err(Error::invalid("tags", format!("no tag {missing}")));
    }
    if let Some(anc) = tags
        .iter()
        .find(|t| **t != into && tree.is_within(into, **t))
    {
        return Err(Error::invalid(
            "into",
            format!("tag {anc} is an ancestor of the target"),
        ));
    }
    for t in tags.into_iter().filter(|t| *t != into) {
        // Earlier merges may have consumed `t` (a name twin below another source).
        let tree = TagTree::load(conn)?;
        if tree.get(t).is_none() {
            continue;
        }
        if tree.is_within(into, t) {
            return Err(Error::invalid(
                "into",
                format!("tag {t} is an ancestor of the target"),
            ));
        }
        // The children of `t` move below `into` (name twins merge, which never deepens).
        let depth = tree.lineage(into).map_or(MAX_DEPTH, |l| l.len());
        if depth + tree.height(t) - 1 > MAX_DEPTH {
            return Err(Error::invalid("into", "the merged tree would be too deep"));
        }
        merge_into(conn, t, into, now)?;
    }
    get(conn, into)
}

/// Existing ids of `media` (sorted, unique) and the missing ones. A hidden item is
/// missing unless `vis` sees hidden items.
pub(crate) fn split_existing(
    conn: &Connection,
    media: &[MediaId],
    vis: Visibility,
) -> Result<(Vec<MediaId>, Vec<MediaId>)> {
    let ids = dedup_ids(media);
    let mut found = BTreeSet::new();
    let visible = if vis.sees_hidden() {
        ""
    } else {
        " AND hidden = 0"
    };
    for chunk in ids.chunks(500) {
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM media WHERE id IN ({}){visible}",
            placeholders(chunk.len())
        ))?;
        for id in stmt.query_map(params_from_iter(chunk.iter()), |r| r.get::<_, MediaId>(0))? {
            found.insert(id?);
        }
    }
    let (present, missing): (Vec<MediaId>, Vec<MediaId>) =
        ids.into_iter().partition(|id| found.contains(id));
    Ok((present, missing))
}

/// Attaches or detaches `tags` on `media`. Returns `(changed media, missing media)`;
/// hidden items count as missing unless `vis` sees them.
pub fn set_attached(
    conn: &Connection,
    tags: &[TagId],
    media: &[MediaId],
    attach: bool,
    vis: Visibility,
    now: Timestamp,
) -> Result<(Vec<MediaId>, Vec<MediaId>)> {
    let tags = dedup_ids(tags);
    for t in &tags {
        let exists = conn
            .query_row("SELECT 1 FROM tags WHERE id = ?1", [t], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Err(Error::invalid("tags", format!("no tag {t}")));
        }
    }
    let (present, missing) = split_existing(conn, media, vis)?;
    let mut changed = Vec::new();
    {
        let mut ins = conn.prepare_cached(
            "INSERT OR IGNORE INTO media_tags (media_id, tag_id) VALUES (?1, ?2)",
        )?;
        let mut del =
            conn.prepare_cached("DELETE FROM media_tags WHERE media_id = ?1 AND tag_id = ?2")?;
        for m in &present {
            let mut n = 0;
            for t in &tags {
                n += if attach {
                    ins.execute(params![m, t])?
                } else {
                    del.execute(params![m, t])?
                };
            }
            if n > 0 {
                changed.push(*m);
            }
        }
    }
    gallery_db::changelog::record_media_changes(
        conn,
        changed.iter().map(|m| m.0),
        ChangeOp::Update,
        now,
    )?;
    Ok((changed, missing))
}

/// `POST /tags/{id}/attach|detach`: like [`set_attached`] for one tag, but an unknown
/// tag is `NotFound`.
pub fn attach_one(
    conn: &Connection,
    tag: TagId,
    media: &[MediaId],
    attach: bool,
    vis: Visibility,
    now: Timestamp,
) -> Result<(Vec<MediaId>, Vec<MediaId>)> {
    let exists = conn
        .query_row("SELECT 1 FROM tags WHERE id = ?1", [tag], |_| Ok(()))
        .optional()?
        .is_some();
    if !exists {
        return Err(Error::NotFound("tag"));
    }
    set_attached(conn, &[tag], media, attach, vis, now)
}

/// Explicitly attached tags of a media item with their paths, by path.
pub fn tags_of(
    conn: &Connection,
    tree: &TagTree,
    media: MediaId,
) -> Result<Vec<gallery_types::api::media::TagRef>> {
    let mut stmt = conn.prepare_cached("SELECT tag_id FROM media_tags WHERE media_id = ?1")?;
    let ids = stmt
        .query_map([media], |r| r.get::<_, TagId>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut refs: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            Some(gallery_types::api::media::TagRef {
                id,
                name: tree.get(id)?.name.clone(),
                path: tree.path(id)?,
            })
        })
        .collect();
    refs.sort_by_cached_key(|r| tree.order_key(r.id));
    Ok(refs)
}
