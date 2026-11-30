//! `client_meta`: what an uploading client knows that the file does not
//! (DESIGN.md §9.4). Stored verbatim as `uploads.client_meta_json`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::auth::Platform;
use crate::geo::GeoPoint;
use crate::ids::MediaId;
use crate::time::Timestamp;

string_enum! {
    /// Which resource of a phone asset a file is (`asset_links.variant`).
    pub enum ResourceRole {
        /// The asset's primary original resource (photo or video). Becomes the master.
        Original => "original",
        /// The full-size edited rendition. Stored as an `edited` file of the same media.
        Edited => "edited",
        /// The paired movie of a Live Photo. Stored as a `live_movie` file.
        LiveMovie => "live_movie",
        /// The second photo of a RAW+JPEG pair (iOS alternate photo resource). The RAW
        /// file becomes the master and the JPEG its `raw_development` file with
        /// developer `camera`.
        Alternate => "alternate",
    }
}

/// Client-side facts about an uploaded file. Every field is optional; web uploads
/// usually send `{}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClientMeta {
    /// Uploading platform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    /// Device-local asset id (iOS `PHAsset.localIdentifier`, Android MediaStore `_ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_id: Option<String>,
    /// Cross-device cloud id (iOS `PHCloudIdentifier`), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_id: Option<String>,
    /// Which resource of the asset this file is. Default: `original`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_role: Option<ResourceRole>,
    /// File name on the device (e.g. `IMG_0001.HEIC`), when different from the
    /// upload's `file_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_file_name: Option<String>,
    /// Names of the albums (iOS) or buckets/folders (Android) containing the asset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub albums: Vec<String>,
    /// Stable album ids parallel to `albums` (same length and order), when the
    /// platform has them: iOS `PHAssetCollection.localIdentifier`, Android the
    /// MediaStore `BUCKET_ID` (decimal). Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub album_ids: Vec<String>,
    /// Marked favourite on the device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    /// Hidden on the device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Screenshot or screen recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<bool>,
    /// Live Photo pairing id (the content identifier shared by photo and movie).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_photo_id: Option<String>,
    /// Burst identifier shared by all frames of a burst.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_id: Option<String>,
    /// This frame is the burst's picked (representative) frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_picked: Option<bool>,
    /// Capture instant as the device records it (used when the file has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<Timestamp>,
    /// IANA time zone of the capture (e.g. `Europe/Moscow`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// UTC offset of the capture in minutes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_min: Option<i16>,
    /// Location as the device records it (used when the file has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<GeoPoint>,
    /// For a non-`original` resource uploaded from the web: the media item to attach
    /// the file to. Phone uploads pair resources by `local_id` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_to: Option<MediaId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_meta_is_empty_object() {
        assert_eq!(serde_json::to_string(&ClientMeta::default()).unwrap(), "{}");
        assert_eq!(
            serde_json::from_str::<ClientMeta>("{}").unwrap(),
            ClientMeta::default()
        );
    }

    #[test]
    fn full_meta_round_trip() {
        let m = ClientMeta {
            platform: Some(Platform::Ios),
            local_id: Some("A1B2/L0/001".into()),
            resource_role: Some(ResourceRole::LiveMovie),
            albums: vec!["Дача".into()],
            favorite: Some(true),
            live_photo_id: Some("C0FFEE".into()),
            utc_offset_min: Some(180),
            ..ClientMeta::default()
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["resource_role"], "live_movie");
        assert_eq!(serde_json::from_value::<ClientMeta>(v).unwrap(), m);
    }
}
