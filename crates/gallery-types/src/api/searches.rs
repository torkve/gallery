//! `/searches*` — saved searches (DESIGN.md §9.2). The query is a [`SearchQuery`] AST.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::example::{Example, example_time};
use crate::ids::SavedSearchId;
use crate::search::SearchQuery;
use crate::time::Timestamp;

/// A saved search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SavedSearch {
    /// Id.
    pub id: SavedSearchId,
    /// Name (unique, case-insensitive).
    pub name: String,
    /// Query AST.
    pub query: SearchQuery,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last modification.
    pub updated_at: Timestamp,
}

impl Example for SavedSearch {
    fn example() -> Self {
        Self {
            id: SavedSearchId(4),
            name: "Лучшее с дачи".into(),
            query: SearchQuery::example(),
            created_at: example_time(-86_400),
            updated_at: example_time(-3600),
        }
    }
}

/// `POST /searches`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateSearchRequest {
    /// Name.
    pub name: String,
    /// Query AST.
    pub query: SearchQuery,
}

impl Example for CreateSearchRequest {
    fn example() -> Self {
        Self {
            name: "Лучшее с дачи".into(),
            query: SearchQuery::example(),
        }
    }
}

/// `PATCH /searches/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateSearchRequest {
    /// New name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<SearchQuery>,
}

impl Example for UpdateSearchRequest {
    fn example() -> Self {
        Self {
            name: Some("Лучшее".into()),
            query: None,
        }
    }
}
