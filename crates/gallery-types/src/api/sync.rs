//! `/sync/*` — per-device deltas from the phone library (DESIGN.md §9.4, §10
//! "Device scope", §11.3, `docs/PROTOCOL.md` §Sync).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::people::PersonLinkSource;
use crate::example::{Example, example_time};
use crate::geo::GeoPoint;
use crate::ids::{DeviceId, MediaId, PersonId};
use crate::time::Timestamp;

/// Most assets per `POST /sync/assets` call.
pub const MAX_SYNC_ASSETS: usize = 1000;

/// The current state of one phone asset. Absent fields are unchanged; `albums`
/// replaces the full membership set **of this device's link** when present.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssetDelta {
    /// Device-local asset id (as sent in `client_meta.local_id`).
    pub local_id: String,
    /// The asset's previous local id (Android MediaStore rebuild, iOS library
    /// restore): the server first moves every link of `replaces_local_id` to
    /// `local_id`, then applies the rest of the delta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_local_id: Option<String>,
    /// Cloud id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_id: Option<String>,
    /// The asset was deleted on the phone. Moves the linked item to the server trash
    /// only when `propagate_deletions` is on, this device's own upload created the
    /// item and no other device links it; a linked item failing that is `ignored`
    /// (except an own item already in the trash: `unchanged`). The link itself is
    /// never removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// Favourite state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    /// Hidden state. Only on items the device created; `false` (unhide) applies only
    /// when the device's user is an administrator. Once an administrator (or the
    /// Shotwell import) hid an item, a device whose user is not an administrator
    /// changes nothing of it: the creating device's whole delta is ignored and reported
    /// `unchanged`; any other device gets the answer a visible item would get, but
    /// nothing is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Complete set of album names containing the asset (for this device's link).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub albums: Option<Vec<String>>,
    /// Stable album ids, parallel to `albums` (same length and order). Optional;
    /// when present the server keys album membership and album→person links by id,
    /// so renamed or same-named albums stay distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_ids: Option<Vec<String>>,
    /// `false` when the phone reverted the asset to its original: the server stops
    /// rendering the `edited` file. A new edit is sent as an upload with
    /// `resource_role: edited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited: Option<bool>,
    /// Live Photo pairing id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_photo_id: Option<String>,
    /// Burst identifier shared by all frames of a burst.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_id: Option<String>,
    /// This frame is (no longer) the burst's picked frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_picked: Option<bool>,
    /// Capture time changed on the phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<Timestamp>,
    /// Location changed on the phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<GeoPoint>,
}

/// `POST /sync/assets` (device scope `sync`; browser sessions answer
/// `422 validation_failed`). Deltas only affect media linked to the calling device
/// through `asset_links` (its uploads and `known` links); on content it merely linked
/// only the link's own fields apply (see [`AssetRejection::NotOwner`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncAssetsRequest {
    /// Opaque client cursor (e.g. the PhotoKit persistent change token or the
    /// MediaStore generation) stored server-side after the deltas are applied, and
    /// returned by `GET /sync/state`. Absent or `null` keeps the stored cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Up to 1000 assets.
    #[schemars(length(max = 1000))]
    pub assets: Vec<AssetDelta>,
}

impl Example for SyncAssetsRequest {
    fn example() -> Self {
        Self {
            cursor: Some("ptok:AAAAAQAAAB4AAAAA".into()),
            assets: vec![
                AssetDelta {
                    local_id: "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001".into(),
                    favorite: Some(true),
                    albums: Some(vec!["Дача".into()]),
                    ..AssetDelta::default()
                },
                AssetDelta {
                    local_id: "1B2C3D4E-0000-4F55-9A11-3E2B1C0D9F88/L0/001".into(),
                    deleted: true,
                    ..AssetDelta::default()
                },
                AssetDelta {
                    local_id: "48213".into(),
                    replaces_local_id: Some("1077".into()),
                    edited: Some(false),
                    ..AssetDelta::default()
                },
            ],
        }
    }
}

string_enum! {
    /// Outcome for one asset.
    pub enum AssetOutcome {
        /// Applied.
        Applied => "applied",
        /// Nothing changed.
        Unchanged => "unchanged",
        /// No media linked to this asset for this device (upload it first; for a
        /// deletion there is nothing to do).
        NotLinked => "not_linked",
        /// A deletion that is not propagated: either the server's rules
        /// (`propagate_deletions = false`) or the device scope (the item was not
        /// created by this device's own upload, or another device also links it).
        /// The item is not trashed and the link is kept (a re-key sent with the
        /// deletion has still been applied). With `propagate_deletions` on, an item
        /// this device created that is already in the trash answers `unchanged`
        /// instead, even if another device links it.
        Ignored => "ignored",
        /// The item was refused; `reason` says why. Nothing of it was applied, except
        /// with reason `not_owner` (see [`AssetRejection::NotOwner`]).
        Rejected => "rejected",
    }
}

string_enum! {
    /// Why an asset delta was rejected (outcome `rejected`).
    pub enum AssetRejection {
        /// Malformed item (empty or overlong id, `album_ids` not parallel to
        /// `albums`, invalid location, …).
        Invalid => "invalid",
        /// More deletions than `max_deletions_per_call` in this call; the ones after
        /// the cap are rejected before anything of them (a re-key included) is
        /// applied — send them again in a later call. With `propagate_deletions` on,
        /// every well-formed deletion item counts toward the cap in request order,
        /// whatever its outcome would have been (`ignored`, `not_linked` and
        /// `unchanged` deletions included).
        DeleteCapExceeded => "delete_cap_exceeded",
        /// `replaces_local_id` and `local_id` are both linked, to different media.
        /// Nothing of the item was applied. A device cannot drop a link, so resending
        /// the same re-key keeps failing while both links exist (a link goes only with
        /// its media item, e.g. when that is purged).
        RekeyConflict => "rekey_conflict",
        /// The item was not created by this device (it only linked known content), and
        /// the delta set a field only the creator may change (`hidden`, `edited`,
        /// `burst_id`, `taken_at`, `location`). Those fields were not applied; the
        /// link's own fields of the item (`albums`, `favorite`, `burst_picked`,
        /// `cloud_id`, `live_photo_id`, a re-key) were. Final: resending cannot
        /// succeed, and it does not hold back the cursor.
        NotOwner => "not_owner",
    }
}

/// Result for one asset, in request order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssetResult {
    /// Echo of `local_id`.
    pub local_id: String,
    /// Outcome.
    pub outcome: AssetOutcome,
    /// Linked media item — only when this device created it (a device without the
    /// `library` scope is never told the id of content it merely linked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<MediaId>,
    /// Why the item was rejected (outcome `rejected` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AssetRejection>,
}

/// `POST /sync/assets` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncAssetsResponse {
    /// Per-asset results.
    pub results: Vec<AssetResult>,
    /// The stored cursor.
    pub cursor: Option<String>,
}

impl Example for SyncAssetsResponse {
    fn example() -> Self {
        Self {
            results: vec![
                AssetResult {
                    local_id: "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001".into(),
                    outcome: AssetOutcome::Applied,
                    media_id: Some(MediaId(1306)),
                    reason: None,
                },
                AssetResult {
                    local_id: "1B2C3D4E-0000-4F55-9A11-3E2B1C0D9F88/L0/001".into(),
                    outcome: AssetOutcome::Ignored,
                    media_id: Some(MediaId(1290)),
                    reason: None,
                },
            ],
            cursor: Some("ptok:AAAAAQAAAB4AAAAA".into()),
        }
    }
}

string_enum! {
    /// What a phone favourite becomes.
    pub enum FavoriteMapping {
        /// Rating 5.
        Rating5 => "rating5",
        /// Flagged.
        Flagged => "flagged",
    }
}

string_enum! {
    /// What a phone album becomes.
    pub enum AlbumMapping {
        /// A tag `<album_tag_root>/<album>`; an item may be in several albums.
        Tag => "tag",
        /// A (manual) event named after the album; an item belongs to one event, so
        /// of several albums the first one listed wins. Only items in automatic
        /// events (or in this device's album events) are moved.
        Event => "event",
    }
}

string_enum! {
    /// Which frames of a burst the client uploads.
    pub enum BurstPolicy {
        /// Every frame, grouped by `burst_id`; the picked frame is flagged.
        All => "all",
        /// Only the picked frame(s).
        PickedOnly => "picked_only",
    }
}

string_enum! {
    /// Treatment of screenshots and screen recordings.
    pub enum ScreenshotPolicy {
        /// Upload like any other asset.
        Include => "include",
        /// Do not upload.
        Exclude => "exclude",
        /// Upload and tag `Screenshots`.
        Tag => "tag",
    }
}

/// Server-side mapping rules (DESIGN.md §11.3); clients use them to decide what to
/// upload and how to present the result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncRules {
    /// Tag under which albums are mirrored (`Albums` → `Albums/<name>`).
    pub album_tag_root: String,
    /// Albums become tags (default) or events.
    #[serde(default = "default_album_mapping")]
    pub album_mapping: AlbumMapping,
    /// What a favourite becomes.
    pub favorite: FavoriteMapping,
    /// Upload hidden assets (as hidden media).
    pub upload_hidden: bool,
    /// Screenshot handling.
    pub screenshots: ScreenshotPolicy,
    /// Burst handling.
    #[serde(default = "default_burst_policy")]
    pub bursts: BurstPolicy,
    /// Phone deletions move linked media to the server trash.
    pub propagate_deletions: bool,
    /// Most deletion items per `/sync/assets` call (counted in request order,
    /// whatever their outcome); further ones are rejected per item with reason
    /// `delete_cap_exceeded`.
    pub max_deletions_per_call: u32,
}

fn default_album_mapping() -> AlbumMapping {
    AlbumMapping::Tag
}

fn default_burst_policy() -> BurstPolicy {
    BurstPolicy::All
}

impl Example for SyncRules {
    fn example() -> Self {
        Self {
            album_tag_root: "Albums".into(),
            album_mapping: AlbumMapping::Tag,
            favorite: FavoriteMapping::Rating5,
            upload_hidden: false,
            screenshots: ScreenshotPolicy::Include,
            bursts: BurstPolicy::All,
            propagate_deletions: false,
            max_deletions_per_call: 50,
        }
    }
}

/// `GET /sync/state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SyncStateResponse {
    /// The calling device (`null` for browser sessions).
    pub device_id: Option<DeviceId>,
    /// Last cursor stored by `POST /sync/assets`.
    pub cursor: Option<String>,
    /// Mapping rules.
    pub rules: SyncRules,
    /// Server time (for clock-skew diagnostics).
    pub server_time: Timestamp,
}

impl Example for SyncStateResponse {
    fn example() -> Self {
        Self {
            device_id: Some(DeviceId(3)),
            cursor: Some("ptok:AAAAAQAAAB4AAAAA".into()),
            rules: SyncRules::example(),
            server_time: example_time(0),
        }
    }
}

/// `POST /people/{id}/reference-faces` query: the external identity the image shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReferenceFaceQuery {
    /// Kind of identity; only `contact` is accepted.
    pub source: PersonLinkSource,
    /// Contact identifier on the calling device.
    pub external_id: String,
}

impl Example for ReferenceFaceQuery {
    fn example() -> Self {
        Self {
            source: PersonLinkSource::Contact,
            external_id: "410FE041-5C4E-48DA-B4DE-04C15EA3DBAC:ABPerson".into(),
        }
    }
}

/// `POST /people/{id}/reference-faces` response (201).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReferenceFaceResponse {
    /// Id of the stored reference face. Reference faces are not library faces: this
    /// id is not usable with `/faces/{id}`.
    pub face_id: i64,
}

impl Example for ReferenceFaceResponse {
    fn example() -> Self {
        Self { face_id: 12 }
    }
}

/// A proposed person ↔ contact match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContactMatch {
    /// The person whose confirmed faces resemble the contact's reference face.
    pub person_id: PersonId,
    /// Contact identifier (on the device that uploaded the reference face).
    pub external_id: String,
    /// Similarity score, 0..1 (≥ the server's face match threshold).
    pub score: f32,
}

/// `GET /people/contact-matches`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContactMatchesResponse {
    /// Best match per reference face, highest score first.
    pub items: Vec<ContactMatch>,
}

impl Example for ContactMatchesResponse {
    fn example() -> Self {
        Self {
            items: vec![ContactMatch {
                person_id: PersonId(5),
                external_id: ReferenceFaceQuery::example().external_id,
                score: 0.83,
            }],
        }
    }
}
