//! Shared wire building blocks: cursors, pages, selections.

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::example::Example;
use crate::ids::MediaId;

/// Default page size when `limit` is absent.
pub const DEFAULT_LIMIT: u32 = 100;
/// Largest accepted `limit`.
pub const MAX_LIMIT: u32 = 500;
/// Longest accepted cursor string.
pub const MAX_CURSOR_LEN: usize = 1024;

/// An opaque keyset-pagination cursor. Clients pass back exactly what the server
/// returned in `next`; the content is a server implementation detail (base64url of a
/// small JSON document) and may change between server versions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub String);

/// The cursor could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid cursor")]
pub struct InvalidCursor;

impl Cursor {
    /// Encodes a position (`base64url(json)`).
    pub fn encode<T: Serialize>(position: &T) -> Cursor {
        let json = serde_json::to_vec(position).expect("cursor positions serialise infallibly");
        Cursor(URL_SAFE_NO_PAD.encode(json))
    }

    /// Decodes a position produced by [`Cursor::encode`].
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, InvalidCursor> {
        if self.0.len() > MAX_CURSOR_LEN {
            return Err(InvalidCursor);
        }
        let bytes = URL_SAFE_NO_PAD.decode(&self.0).map_err(|_| InvalidCursor)?;
        serde_json::from_slice(&bytes).map_err(|_| InvalidCursor)
    }
}

impl JsonSchema for Cursor {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Cursor".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "maxLength": MAX_CURSOR_LEN,
            "description": "Opaque keyset cursor; pass back unchanged",
        })
    }
}

impl Example for Cursor {
    fn example() -> Self {
        Cursor::encode(&Keyset {
            k: serde_json::json!(1_715_938_200_000_i64),
            id: 1234,
        })
    }
}

/// The standard keyset position: the sort key of the last returned row plus its id
/// as tie-breaker. Endpoints may use other position types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keyset {
    /// Sort-key value of the last row (`null` for rows with a NULL key).
    pub k: serde_json::Value,
    /// Id of the last row.
    pub id: i64,
}

/// `?limit=&cursor=` (embedded field by field in each list query, because query
/// strings cannot use `#[serde(flatten)]` with numbers).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PageQuery {
    /// Page size, 1…500 (default 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor from the previous page's `next`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

/// Clamps a requested page size to `1..=MAX_LIMIT`, defaulting to [`DEFAULT_LIMIT`].
pub fn effective_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

impl Example for PageQuery {
    fn example() -> Self {
        Self {
            limit: Some(100),
            cursor: None,
        }
    }
}

/// A page of results: `{"items": [...], "next": "…" | null}`. `next` is `null` on the
/// last page. Small collections are returned as a single page with `next: null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PageOf{T}")]
pub struct Page<T> {
    /// The rows of this page.
    pub items: Vec<T>,
    /// Cursor of the following page, `null` when this is the last page.
    pub next: Option<Cursor>,
}

impl<T> Page<T> {
    /// A complete (single-page) collection.
    pub fn complete(items: Vec<T>) -> Self {
        Self { items, next: None }
    }
}

impl<T: Example> Example for Page<T> {
    fn example() -> Self {
        Self {
            items: vec![T::example()],
            next: Some(Cursor::example()),
        }
    }
}

/// Bulk selection body: `{"media": [1, 2, …]}` (at most 10 000 ids).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaSelection {
    /// Selected media ids.
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
}

/// Largest accepted bulk selection.
pub const MAX_SELECTION: usize = 10_000;

impl Example for MediaSelection {
    fn example() -> Self {
        Self {
            media: vec![MediaId(1201), MediaId(1202), MediaId(1203)],
        }
    }
}

/// Result of a bulk operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BulkResult {
    /// Number of media items actually changed.
    pub affected: u32,
    /// Ids that do not exist or were skipped (e.g. not linked to the device).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<MediaId>,
}

impl Example for BulkResult {
    fn example() -> Self {
        Self {
            affected: 3,
            skipped: Vec::new(),
        }
    }
}

/// An empty JSON object `{}` (requests without parameters).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

impl Example for Empty {
    fn example() -> Self {
        Empty {}
    }
}

/// `GET /health` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Health {
    /// Always `"ok"` when the server answers.
    pub status: String,
    /// Server version.
    pub version: String,
    /// API version (`1`).
    pub api: u32,
}

impl Example for Health {
    fn example() -> Self {
        Self {
            status: "ok".into(),
            version: "0.1.0".into(),
            api: 1,
        }
    }
}

/// Serde helper for `Option<Option<T>>` PATCH fields: absent → `None`,
/// `null` → `Some(None)`, value → `Some(Some(v))`. Use with
/// `#[serde(default, deserialize_with = "double_option::deserialize", skip_serializing_if = "Option::is_none")]`.
pub mod double_option {
    use serde::{Deserialize, Deserializer};

    /// Deserializes a present field (possibly `null`) as `Some(..)`.
    pub fn deserialize<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(d).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip() {
        let k = Keyset {
            k: serde_json::json!("Дача"),
            id: 9,
        };
        let c = Cursor::encode(&k);
        assert!(
            c.0.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(c.decode::<Keyset>().unwrap(), k);
        assert_eq!(Cursor("!!".into()).decode::<Keyset>(), Err(InvalidCursor));
        assert_eq!(
            Cursor("x".repeat(2000)).decode::<Keyset>(),
            Err(InvalidCursor)
        );
    }

    #[test]
    fn page_shape() {
        let p: Page<u32> = Page::complete(vec![1, 2]);
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({"items": [1, 2], "next": null})
        );
        assert_eq!(effective_limit(None), DEFAULT_LIMIT);
        assert_eq!(effective_limit(Some(0)), 1);
        assert_eq!(effective_limit(Some(9999)), MAX_LIMIT);
    }

    #[test]
    fn double_option_distinguishes_null_from_absent() {
        #[derive(Deserialize)]
        struct P {
            #[serde(default, deserialize_with = "double_option::deserialize")]
            title: Option<Option<String>>,
        }
        assert_eq!(serde_json::from_str::<P>("{}").unwrap().title, None);
        assert_eq!(
            serde_json::from_str::<P>(r#"{"title":null}"#)
                .unwrap()
                .title,
            Some(None)
        );
        assert_eq!(
            serde_json::from_str::<P>(r#"{"title":"x"}"#).unwrap().title,
            Some(Some("x".into()))
        );
    }
}
