//! `/tags*` (DESIGN.md §9.2). Tags are a tree; only explicit attachments are stored
//! and membership of ancestors is implied.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::double_option;
use crate::example::{Example, example_time};
use crate::ids::TagId;
use crate::time::Timestamp;

/// A tag. `GET /tags` returns all tags as one page, parents before children.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TagInfo {
    /// Id.
    pub id: TagId,
    /// Parent, `null` for a root tag.
    pub parent_id: Option<TagId>,
    /// Name (no `/`).
    pub name: String,
    /// Full path, `/`-separated.
    pub path: String,
    /// Media explicitly attached to this tag.
    pub media_count: u64,
    /// Media attached to this tag or any descendant.
    pub total_count: u64,
    /// Creation time.
    pub created_at: Timestamp,
}

impl Example for TagInfo {
    fn example() -> Self {
        Self {
            id: TagId(12),
            parent_id: Some(TagId(3)),
            name: "Дача".into(),
            path: "Albums/Дача".into(),
            media_count: 240,
            total_count: 260,
            created_at: example_time(-86_400 * 300),
        }
    }
}

/// `POST /tags`: either `name` (+ optional `parent_id`), or `path` creating missing
/// ancestors. Returns the existing tag (200) when it already exists, else 201.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateTagRequest {
    /// Name of the new tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Parent of the new tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TagId>,
    /// Full path, e.g. `Albums/Дача` (alternative to `name`/`parent_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Example for CreateTagRequest {
    fn example() -> Self {
        Self {
            path: Some("Albums/Дача".into()),
            ..Self::default()
        }
    }
}

/// `PATCH /tags/{id}`: rename and/or re-parent (`parent_id: null` makes it a root).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateTagRequest {
    /// New name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New parent (`null` = root). Must not be the tag itself or a descendant.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_id: Option<Option<TagId>>,
}

impl Example for UpdateTagRequest {
    fn example() -> Self {
        Self {
            name: Some("Дача в Репино".into()),
            parent_id: None,
        }
    }
}

/// `POST /tags/merge`: re-attaches media and moves children of `tags` to `into`,
/// then deletes the merged tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeTagsRequest {
    /// Tags to merge.
    pub tags: Vec<TagId>,
    /// Surviving tag.
    pub into: TagId,
}

impl Example for MergeTagsRequest {
    fn example() -> Self {
        Self {
            tags: vec![TagId(14)],
            into: TagId(12),
        }
    }
}
