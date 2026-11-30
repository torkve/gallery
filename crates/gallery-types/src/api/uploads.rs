//! `/uploads*` — resumable uploads with upload tokens (DESIGN.md §7.1, §9.4,
//! `docs/PROTOCOL.md` §Uploads).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::client_meta::ClientMeta;
use crate::example::{Example, example_sha256, example_time};
use crate::hash::Sha256Digest;
use crate::ids::{MediaId, UploadId};
use crate::time::Timestamp;

/// Request header carrying the upload token on `HEAD`/`PATCH`/`finish`, and response
/// header of `POST /uploads` (201) carrying a fresh token.
pub const UPLOAD_TOKEN_HEADER: &str = "Upload-Token";
/// Byte offset header (`PATCH` request, `HEAD`/`PATCH` responses).
pub const UPLOAD_OFFSET_HEADER: &str = "Upload-Offset";
/// Declared total size header (`HEAD` response).
pub const UPLOAD_LENGTH_HEADER: &str = "Upload-Length";
/// Content type of `PATCH` bodies.
pub const UPLOAD_CHUNK_CONTENT_TYPE: &str = "application/offset+octet-stream";
/// Most items per `/uploads/check` call.
pub const MAX_CHECK_ITEMS: usize = 500;

/// One file to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadCheckItem {
    /// SHA-256 of the full file.
    pub sha256: Sha256Digest,
    /// Size in bytes.
    pub size: u64,
}

/// `POST /uploads/check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadCheckRequest {
    /// Up to 500 items.
    #[schemars(length(max = 500))]
    pub items: Vec<UploadCheckItem>,
}

impl Example for UploadCheckRequest {
    fn example() -> Self {
        Self {
            items: vec![UploadCheckItem {
                sha256: example_sha256(),
                size: 3_480_112,
            }],
        }
    }
}

/// Server knowledge about one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UploadCheckStatus {
    /// Content already in the library, or removed by a user (`ignored`); do not
    /// upload. `media_id` is absent for ignored content, and for a device without
    /// the `library` scope it is present only when that device created the item
    /// (nothing else about the item is disclosed).
    Known {
        /// The media item holding this content (see above for when it is absent).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_id: Option<MediaId>,
        /// The content was removed by a user and must not be re-imported.
        #[serde(default)]
        ignored: bool,
    },
    /// An unfinished upload by the same device/user exists. Resume it with the token
    /// kept from `POST /uploads`, or call `POST /uploads` again for a fresh token.
    Partial {
        /// The upload.
        upload_id: UploadId,
        /// Bytes durably received.
        offset: u64,
    },
    /// Unknown content: upload it.
    New,
}

/// Result for one item, in request order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadCheckResult {
    /// Echo of the item's hash.
    pub sha256: Sha256Digest,
    /// Echo of the item's size.
    pub size: u64,
    /// What the server knows.
    #[serde(flatten)]
    pub status: UploadCheckStatus,
}

/// `POST /uploads/check` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadCheckResponse {
    /// One result per requested item, same order.
    pub items: Vec<UploadCheckResult>,
}

impl Example for UploadCheckResponse {
    fn example() -> Self {
        Self {
            items: vec![
                UploadCheckResult {
                    sha256: example_sha256(),
                    size: 3_480_112,
                    status: UploadCheckStatus::Partial {
                        upload_id: UploadId(901),
                        offset: 1_048_576,
                    },
                },
                UploadCheckResult {
                    sha256: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                        .parse()
                        .expect("valid literal"),
                    size: 812_004,
                    status: UploadCheckStatus::Known {
                        media_id: Some(MediaId(1201)),
                        ignored: false,
                    },
                },
            ],
        }
    }
}

/// `POST /uploads`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateUploadRequest {
    /// SHA-256 of the full file (the bytes must hash to it).
    pub sha256: Sha256Digest,
    /// Exact size in bytes.
    pub size: u64,
    /// File name to store (sanitised server-side; `_1`, `_2` suffixes on collision).
    pub file_name: String,
    /// File modification time on the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
    /// Client-side facts.
    #[serde(default)]
    pub client_meta: ClientMeta,
}

impl Example for CreateUploadRequest {
    fn example() -> Self {
        Self {
            sha256: example_sha256(),
            size: 3_480_112,
            file_name: "IMG_4211.HEIC".into(),
            mtime: Some(example_time(5)),
            client_meta: ClientMeta::example(),
        }
    }
}

/// `POST /uploads` response: 201 `created` (with the `Upload-Token` header) or
/// 200 `known`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CreateUploadResponse {
    /// Upload started (or resumed: same id, current offset, fresh token).
    Created {
        /// Upload id.
        id: UploadId,
        /// Bytes already received.
        offset: u64,
        /// The upload and its token expire at this time.
        expires: Timestamp,
    },
    /// Content already present; nothing to upload. For a device upload the asset
    /// link was recorded.
    Known {
        /// Always present. The media item for browser sessions, `library` devices and
        /// a device that created the item itself. Any other device gets an opaque
        /// **negative** per-link handle instead (in `-2^52..=-1`): never a media id,
        /// stable for the link, derived only from the device and what the client sent
        /// (`local_id`, else the content hash). Clients store it and never use it as a
        /// media id.
        #[schemars(schema_with = "media_id_or_link_handle")]
        media_id: MediaId,
    },
}

impl Example for CreateUploadResponse {
    fn example() -> Self {
        CreateUploadResponse::Created {
            id: UploadId(901),
            offset: 0,
            expires: example_time(86_400),
        }
    }
}

string_enum! {
    /// Outcome of `finish`.
    pub enum FinishState {
        /// A new media item (or a new file of an existing item) was created.
        Imported => "imported",
        /// The content was already present; the asset link was recorded.
        Duplicate => "duplicate",
    }
}

/// `POST /uploads/{id}/finish` response. Repeating `finish` returns the same body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FinishUploadResponse {
    /// Outcome.
    pub state: FinishState,
    /// Always present. The media item the file belongs to — except for a
    /// `duplicate` answered to a device without the `library` scope that did not
    /// create the item: then the opaque negative per-link handle (`-2^52..=-1`) of
    /// [`CreateUploadResponse::Known`] (keyed by the upload's `local_id`, else
    /// `upload:<id>`).
    #[schemars(schema_with = "media_id_or_link_handle")]
    pub media_id: MediaId,
}

/// Schema of a `media_id` that may be a per-link handle: a positive media id or a
/// negative handle in `-2^52..=-1` (exact as a JavaScript number), never 0. The field's
/// doc comment supplies the description. The Rust [`MediaId`] deserialiser accepts
/// only positive values, so this only widens the documented wire shape.
fn media_id_or_link_handle(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "integer",
        "format": "int64",
        "minimum": -4_503_599_627_370_496_i64,
        "not": {"const": 0}
    })
}

impl Example for FinishUploadResponse {
    fn example() -> Self {
        Self {
            state: FinishState::Imported,
            media_id: MediaId(1306),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_result_flattens_status() {
        let r = UploadCheckResponse::example();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["items"][0]["status"], "partial");
        assert_eq!(v["items"][0]["offset"], 1_048_576);
        assert_eq!(v["items"][1]["status"], "known");
        assert_eq!(serde_json::from_value::<UploadCheckResponse>(v).unwrap(), r);
        let new: UploadCheckResult = serde_json::from_value(serde_json::json!({
            "sha256": example_sha256().to_string(), "size": 1, "status": "new"
        }))
        .unwrap();
        assert_eq!(new.status, UploadCheckStatus::New);
    }

    #[test]
    fn create_response_is_tagged_by_state() {
        let v = serde_json::to_value(CreateUploadResponse::example()).unwrap();
        assert_eq!(v["state"], "created");
        let known = CreateUploadResponse::Known {
            media_id: MediaId(5),
        };
        assert_eq!(
            serde_json::to_value(known).unwrap(),
            serde_json::json!({"state": "known", "media_id": 5})
        );
    }

    #[test]
    fn client_meta_defaults_to_empty() {
        let r: CreateUploadRequest = serde_json::from_value(serde_json::json!({
            "sha256": example_sha256().to_string(), "size": 10, "file_name": "a.jpg"
        }))
        .unwrap();
        assert_eq!(r.client_meta, ClientMeta::default());
    }
}
