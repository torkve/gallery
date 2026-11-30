//! Tags: `TagTable` rows, their `photo_id_list`, and the hierarchy built from path names
//! (`Tag.vala`, `tags/HierarchicalTagUtilities.vala`, `db/TagTable.vala`).
//!
//! A name starting with `/` is a hierarchical path (`/Places/Moscow`); any other name is a
//! flat top-level tag. Shotwell treats `A` and `/A` as the same top-level tag. When media
//! is attached to `/A/B` Shotwell also lists it under `/A`; the tree here keeps only the
//! deepest attachments per media (ancestors are implied), while [`TagRow::members`] keeps
//! every row's full list.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use unicode_normalization::UnicodeNormalization;

use crate::cnum::ascii_strtoll;
use crate::ids::{MediaRef, PhotoId, TagId, parse_source_id};
use crate::model::ShotwellTime;

/// Index of a node in [`TagTree::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TagNodeId(pub usize);

/// A `TagTable` row.
#[derive(Debug, Clone, PartialEq)]
pub struct TagRow {
    /// `id`.
    pub id: TagId,
    /// `name` exactly as stored.
    pub name_raw: String,
    /// `name` after Shotwell's `prep_tag_name` (strip, CR/LF → space, ≤ 1024 bytes);
    /// `None` when Shotwell would delete the tag (empty name).
    pub name: Option<String>,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// Decoded `photo_id_list`: existing media only, deduplicated, sorted.
    pub members: Vec<MediaRef>,
    /// `photo_id_list` as stored.
    pub photo_id_list_raw: Option<String>,
    /// The tree node this row became part of.
    pub node: Option<TagNodeId>,
}

/// A node of the tag hierarchy.
#[derive(Debug, Clone, PartialEq)]
pub struct TagNode {
    /// This node's index.
    pub id: TagNodeId,
    /// The last path component (what Shotwell shows).
    pub name: String,
    /// Parent node.
    pub parent: Option<TagNodeId>,
    /// Child nodes in creation order.
    pub children: Vec<TagNodeId>,
    /// Canonical hierarchical path, e.g. `/Places/Moscow`.
    pub path: String,
    /// `TagTable` rows that map to this node: usually one; none for a synthesised parent;
    /// several when e.g. both `A` and `/A` exist.
    pub rows: Vec<TagId>,
    /// Earliest `time_created` of the rows.
    pub time_created: Option<ShotwellTime>,
}

impl TagNode {
    /// True when no `TagTable` row exists for this path (its children's rows implied it).
    pub fn is_synthesized(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Where an attachment came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachmentSource {
    /// The tag's `photo_id_list`.
    TagList,
    /// The media's `backlinks` (a trashed or offline item Shotwell detached from the tag).
    Backlink,
}

/// An explicit (deepest) attachment of a tag to a media item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TagAttachment {
    /// The media.
    pub media: MediaRef,
    /// The tag node.
    pub node: TagNodeId,
    /// Origin of the attachment.
    pub source: AttachmentSource,
}

/// The tag hierarchy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TagTree {
    /// All nodes; `nodes[i].id == TagNodeId(i)`.
    pub nodes: Vec<TagNode>,
    /// Top-level nodes.
    pub roots: Vec<TagNodeId>,
    /// Deepest attachments, sorted by media then node.
    pub attachments: Vec<TagAttachment>,
}

impl TagTree {
    /// A node by id.
    pub fn node(&self, id: TagNodeId) -> Option<&TagNode> {
        self.nodes.get(id.0)
    }

    /// The node with this canonical path (`/A/B`).
    pub fn find_path(&self, path: &str) -> Option<&TagNode> {
        self.nodes.iter().find(|n| n.path == path)
    }

    /// Deepest attachments of one media item.
    pub fn attachments_of(&self, media: MediaRef) -> impl Iterator<Item = &TagAttachment> {
        self.attachments.iter().filter(move |a| a.media == media)
    }
}

/// Shotwell's `prep_tag_name` / `prepare_input_text(DEFAULT)` (`util/string.vala`), in
/// Shotwell's order: Unicode NFC normalisation, strip ASCII whitespace (`g_strstrip`, no
/// `\v`), replace CR/LF with spaces, empty → `None`, truncate to 1024 bytes (at a
/// character boundary). Canonically equivalent names (composed and decomposed `Ё`)
/// therefore become the same tag, as in Shotwell.
pub fn prep_tag_name(name: &str) -> Option<String> {
    let normalized: String = name.nfc().collect();
    let stripped = normalized.trim_matches(|c: char| crate::cnum::is_glib_space_char(c));
    let delimited: String = stripped
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if delimited.is_empty() {
        return None;
    }
    let mut end = delimited.len().min(1024);
    while !delimited.is_char_boundary(end) {
        end -= 1;
    }
    delimited.get(..end).map(str::to_owned)
}

/// Splits a prepared tag name into path components: a hierarchical name loses empty
/// components (`/A//B` is `[A, B]`), a flat name is one component. `None` for a path
/// without components (`/`), which Shotwell asserts on.
pub fn tag_path_components(name: &str) -> Option<Vec<String>> {
    let components: Vec<String> = if name.starts_with('/') {
        name.split('/')
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![name.to_owned()]
    };
    (!components.is_empty()).then_some(components)
}

/// A problem with one `photo_id_list` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BadToken {
    pub token: String,
    pub reason: String,
}

/// `TagTable.unserialize_source_ids`: comma-separated, trailing comma, NULL allowed;
/// legacy all-digit tokens are decimal photo ids; tokens not starting with a letter or a
/// digit are ignored by Shotwell (reported here).
pub(crate) fn decode_id_list(text: &str) -> (Vec<MediaRef>, Vec<BadToken>) {
    let mut refs = BTreeSet::new();
    let mut bad = Vec::new();
    for token in text.split(',') {
        let Some(first) = token.bytes().next() else {
            continue;
        };
        if first.is_ascii_digit() {
            let parsed = ascii_strtoll(token);
            if !parsed.is_complete(token) {
                bad.push(BadToken {
                    token: token.to_owned(),
                    reason: "legacy numeric id with trailing characters; Shotwell uses the \
                             numeric prefix"
                        .to_owned(),
                });
            }
            refs.insert(MediaRef::Photo(PhotoId(parsed.value)));
        } else if first.is_ascii_alphabetic() {
            match parse_source_id(token) {
                Ok(r) => {
                    refs.insert(r);
                }
                Err(err) => bad.push(BadToken {
                    token: token.to_owned(),
                    reason: err.to_string(),
                }),
            }
        } else {
            bad.push(BadToken {
                token: token.to_owned(),
                reason: "token is neither a source id nor a legacy photo id; Shotwell ignores it"
                    .to_owned(),
            });
        }
    }
    (refs.into_iter().collect(), bad)
}

/// Findings of tree construction, turned into report issues by the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TreeNote {
    InvalidName { tag: TagId },
    NoComponents { tag: TagId },
    Normalized { tag: TagId, prepped: String },
    FlatWithSeparator { tag: TagId },
    SynthesizedParent { path: String, child: TagId },
    Merged { path: String, tags: Vec<TagId> },
    ChildHasMore { path: String, extra: usize },
}

/// Builds the hierarchy from the rows (sets `TagRow::name` and `TagRow::node`) and the
/// deepest attachments from the rows' members plus backlink attachments.
pub(crate) fn build_tree(
    rows: &mut [TagRow],
    backlink_attachments: &[(MediaRef, TagId)],
) -> (TagTree, Vec<TreeNote>) {
    let mut notes = Vec::new();
    let mut tree = TagTree::default();
    let mut by_components: HashMap<Vec<String>, TagNodeId> = HashMap::new();

    for row in rows.iter_mut() {
        let Some(prepped) = prep_tag_name(&row.name_raw) else {
            notes.push(TreeNote::InvalidName { tag: row.id });
            continue;
        };
        if prepped != row.name_raw {
            notes.push(TreeNote::Normalized {
                tag: row.id,
                prepped: prepped.clone(),
            });
        }
        row.name = Some(prepped.clone());
        let Some(components) = tag_path_components(&prepped) else {
            notes.push(TreeNote::NoComponents { tag: row.id });
            continue;
        };
        if !prepped.starts_with('/') && prepped.contains('/') {
            notes.push(TreeNote::FlatWithSeparator { tag: row.id });
        }
        let mut parent: Option<TagNodeId> = None;
        for depth in 1..=components.len() {
            let key = components
                .get(..depth)
                .map(<[String]>::to_vec)
                .unwrap_or_default();
            let node_id = match by_components.get(&key) {
                Some(&id) => id,
                None => {
                    let id = TagNodeId(tree.nodes.len());
                    let name = key.last().cloned().unwrap_or_default();
                    let path = format!("/{}", key.join("/"));
                    tree.nodes.push(TagNode {
                        id,
                        name,
                        parent,
                        children: Vec::new(),
                        path,
                        rows: Vec::new(),
                        time_created: None,
                    });
                    match parent.and_then(|p| tree.nodes.get_mut(p.0)) {
                        Some(p) => p.children.push(id),
                        None => tree.roots.push(id),
                    }
                    by_components.insert(key, id);
                    id
                }
            };
            parent = Some(node_id);
        }
        if let Some(node) = parent.and_then(|id| tree.nodes.get_mut(id.0)) {
            node.rows.push(row.id);
            node.time_created = match (node.time_created, row.time_created) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            row.node = Some(node.id);
        }
    }

    for node in &tree.nodes {
        if node.rows.len() > 1 {
            notes.push(TreeNote::Merged {
                path: node.path.clone(),
                tags: node.rows.clone(),
            });
        }
        if node.is_synthesized() {
            let child = first_row_below(&tree, node.id);
            notes.push(TreeNote::SynthesizedParent {
                path: node.path.clone(),
                child: child.unwrap_or(TagId(-1)),
            });
        }
    }

    // Members per node from the tag lists.
    let row_by_id: HashMap<TagId, &TagRow> = rows.iter().map(|r| (r.id, r)).collect();
    let mut node_members: Vec<BTreeSet<MediaRef>> = vec![BTreeSet::new(); tree.nodes.len()];
    for node in &tree.nodes {
        if let Some(set) = node_members.get_mut(node.id.0) {
            for tag in &node.rows {
                if let Some(row) = row_by_id.get(tag) {
                    set.extend(row.members.iter().copied());
                }
            }
        }
    }
    for node in &tree.nodes {
        let Some(parent) = node.parent else { continue };
        let (Some(mine), Some(theirs)) = (node_members.get(node.id.0), node_members.get(parent.0))
        else {
            continue;
        };
        let extra = mine.difference(theirs).count();
        if extra > 0 {
            notes.push(TreeNote::ChildHasMore {
                path: node.path.clone(),
                extra,
            });
        }
    }

    // Per media: every node it is attached to, then keep the deepest ones.
    let mut per_media: BTreeMap<MediaRef, BTreeMap<TagNodeId, AttachmentSource>> = BTreeMap::new();
    for (idx, members) in node_members.iter().enumerate() {
        for &m in members {
            per_media
                .entry(m)
                .or_default()
                .insert(TagNodeId(idx), AttachmentSource::TagList);
        }
    }
    for &(media, tag) in backlink_attachments {
        if let Some(node) = row_by_id.get(&tag).and_then(|r| r.node) {
            per_media
                .entry(media)
                .or_default()
                .entry(node)
                .or_insert(AttachmentSource::Backlink);
        }
    }
    for (media, nodes) in per_media {
        let mut implied: BTreeSet<TagNodeId> = BTreeSet::new();
        for &node in nodes.keys() {
            let mut cur = tree.node(node).and_then(|n| n.parent);
            while let Some(p) = cur {
                if !implied.insert(p) {
                    break;
                }
                cur = tree.node(p).and_then(|n| n.parent);
            }
        }
        for (node, source) in nodes {
            if !implied.contains(&node) {
                tree.attachments.push(TagAttachment {
                    media,
                    node,
                    source,
                });
            }
        }
    }
    (tree, notes)
}

fn first_row_below(tree: &TagTree, id: TagNodeId) -> Option<TagId> {
    let node = tree.node(id)?;
    node.children.iter().find_map(|&c| {
        tree.node(c)
            .and_then(|n| n.rows.first().copied())
            .or_else(|| first_row_below(tree, c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::VideoId;

    fn row(id: i64, name: &str, members: Vec<MediaRef>) -> TagRow {
        TagRow {
            id: TagId(id),
            name_raw: name.to_owned(),
            name: None,
            time_created: None,
            members,
            photo_id_list_raw: None,
            node: None,
        }
    }

    const P1: MediaRef = MediaRef::Photo(PhotoId(1));
    const P2: MediaRef = MediaRef::Photo(PhotoId(2));
    const V1: MediaRef = MediaRef::Video(VideoId(1));

    #[test]
    fn id_list_decoding() {
        let (refs, bad) = decode_id_list(
            "thumb0000000000000002,video-0000000000000001,17,,thumb0000000000000002,",
        );
        assert_eq!(refs, vec![P2, MediaRef::Photo(PhotoId(17)), V1]);
        assert!(bad.is_empty());
        let (refs, bad) = decode_id_list(" thumb1,thumbzz,12x,event-0000000000000001,");
        assert_eq!(refs, vec![MediaRef::Photo(PhotoId(12))]);
        assert_eq!(bad.len(), 4);
    }

    #[test]
    fn prep_names() {
        assert_eq!(prep_tag_name("  Москва \n"), Some("Москва".to_owned()));
        assert_eq!(prep_tag_name("a\r\nb"), Some("a  b".to_owned()));
        assert_eq!(prep_tag_name(" \t\n"), None);
        assert_eq!(prep_tag_name("\u{0b}A "), Some("\u{0b}A".to_owned()));
        let long = "я".repeat(600);
        assert_eq!(prep_tag_name(&long).map(|s| s.len()), Some(1024));
        assert_eq!(
            tag_path_components("/A//B/"),
            Some(vec!["A".into(), "B".into()])
        );
        assert_eq!(tag_path_components("Flat"), Some(vec!["Flat".into()]));
        assert_eq!(tag_path_components("/"), None);
        // NFC first (Shotwell's NORMALIZE option): decomposed Ё (Е + U+0308) composes.
        assert_eq!(
            prep_tag_name(" \u{415}\u{308}лка "),
            Some("\u{401}лка".to_owned())
        );
    }

    #[test]
    fn canonically_equivalent_names_merge() {
        let composed = "/Места/\u{401}лка";
        let decomposed = "/Места/\u{415}\u{308}лка";
        assert_ne!(composed, decomposed);
        let mut rows = vec![row(1, composed, vec![P1]), row(2, decomposed, vec![P2])];
        let (tree, notes) = build_tree(&mut rows, &[]);
        let node = tree.find_path(composed).expect("merged node");
        assert_eq!(node.rows, vec![TagId(1), TagId(2)]);
        assert_eq!(node.name, "\u{401}лка");
        assert!(tree.find_path(decomposed).is_none());
        // Parent plus one merged child.
        assert_eq!(tree.nodes.len(), 2);
        assert!(notes.iter().any(|n| matches!(n, TreeNote::Merged { .. })));
        assert!(notes.contains(&TreeNote::Normalized {
            tag: TagId(2),
            prepped: composed.to_owned()
        }));
        assert_eq!(rows[1].name.as_deref(), Some(composed));
    }

    #[test]
    fn hierarchy_and_deepest_attachments() {
        let mut rows = vec![
            row(1, "/Места", vec![P1, P2]),
            row(2, "/Места/Москва", vec![P1]),
            row(3, "Flat", vec![P1, V1]),
            row(4, "/Flat", vec![P2]),
            row(5, "/Orphan/Child", vec![V1]),
        ];
        let (tree, notes) = build_tree(&mut rows, &[(P2, TagId(2))]);
        assert_eq!(tree.nodes.len(), 5);
        let moscow = tree.find_path("/Места/Москва").map(|n| n.id);
        let places = tree.find_path("/Места").map(|n| n.id);
        let flat = tree.find_path("/Flat");
        assert_eq!(flat.map(|n| n.rows.clone()), Some(vec![TagId(3), TagId(4)]));
        assert!(
            tree.find_path("/Orphan")
                .is_some_and(TagNode::is_synthesized)
        );
        let p1: Vec<_> = tree.attachments_of(P1).map(|a| Some(a.node)).collect();
        assert!(p1.contains(&moscow) && !p1.contains(&places));
        let p2: Vec<_> = tree
            .attachments_of(P2)
            .map(|a| (Some(a.node), a.source))
            .collect();
        assert!(p2.contains(&(moscow, AttachmentSource::Backlink)));
        assert!(!p2.iter().any(|(n, _)| *n == places));
        assert!(notes.iter().any(|n| matches!(n, TreeNote::Merged { .. })));
        assert!(notes.iter().any(|n| matches!(
            n,
            TreeNote::SynthesizedParent {
                child: TagId(5),
                ..
            }
        )));
        assert!(
            notes
                .iter()
                .any(|n| matches!(n, TreeNote::ChildHasMore { extra: 1, .. }))
        );
        assert_eq!(rows.iter().filter(|r| r.node.is_some()).count(), 5);
    }
}
