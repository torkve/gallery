//! What upload answers tell a device about existing content (DESIGN.md §10 "Device
//! scope", `docs/PROTOCOL.md` §6).
//!
//! A device without the `library` scope cannot read the library, so `check`, `known`
//! and `duplicate` answers must not tell it anything about an item it did not create
//! beyond the fact that the content is known: no media id, no metadata. Where the wire
//! format requires an id (`POST /uploads` `known`, `finish`), such a device gets the
//! opaque per-link handle of [`gallery_library::sync::authority::link_handle`]
//! instead. Browser sessions and `library` devices read the library anyway and get
//! the real id.

use gallery_db::rusqlite::OptionalExtension;
use gallery_library::sync::authority;
use gallery_types::api::uploads::{UploadCheckResult, UploadCheckStatus};
use gallery_types::{DeviceId, DeviceScope, MediaId, Principal, Sha256Digest, UploadId};

use crate::error::ApiResult;
use crate::state::AppState;

/// The device whose answers are restricted: a device principal without `library`.
pub fn restricted_device(p: &Principal) -> Option<DeviceId> {
    p.device
        .as_ref()
        .filter(|d| !d.scopes.contains(&DeviceScope::Library))
        .map(|d| d.id)
}

/// `POST /uploads/check`: drops the media id of known content `device` did not create.
pub async fn check_results(
    state: &AppState,
    device: DeviceId,
    mut items: Vec<UploadCheckResult>,
) -> ApiResult<Vec<UploadCheckResult>> {
    let known: Vec<MediaId> = items
        .iter()
        .filter_map(|i| match i.status {
            UploadCheckStatus::Known {
                media_id: Some(m), ..
            } => Some(m),
            _ => None,
        })
        .collect();
    if known.is_empty() {
        return Ok(items);
    }
    let own = state
        .db()
        .read(move |tx| -> gallery_library::Result<Vec<MediaId>> {
            let mut own = Vec::new();
            for m in known {
                if authority::created_by(tx, device, m)? {
                    own.push(m);
                }
            }
            Ok(own)
        })
        .await?;
    for i in &mut items {
        if let UploadCheckStatus::Known { media_id, .. } = &mut i.status
            && media_id.is_some_and(|m| !own.contains(&m))
        {
            *media_id = None;
        }
    }
    Ok(items)
}

/// `POST /uploads` answered `known`: the id `device` is told. The handle key is the
/// link's `local_id`, or the content hash when the request recorded no link.
pub async fn known_id(
    state: &AppState,
    device: DeviceId,
    media: MediaId,
    local_id: Option<&str>,
    sha256: &Sha256Digest,
) -> ApiResult<MediaId> {
    let key = match local_id {
        Some(l) => l.to_owned(),
        None => format!("sha:{sha256}"),
    };
    Ok(state
        .db()
        .read(move |tx| authority::disclosed_media_id(tx, device, media, &key))
        .await?)
}

/// `finish` (authenticated by the upload token alone): the id the uploading device is
/// told. Browser uploads and `library` devices get the media id.
pub async fn finish_id(state: &AppState, upload: UploadId, media: MediaId) -> ApiResult<MediaId> {
    Ok(state
        .db()
        .read(move |tx| -> gallery_library::Result<MediaId> {
            let row: Option<(Option<DeviceId>, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT u.device_id, d.scopes_json, json_extract(u.client_meta_json, '$.local_id') \
                     FROM uploads u LEFT JOIN devices d ON d.id = u.device_id WHERE u.id = ?1",
                    [upload],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((Some(device), scopes, local_id)) = row else {
                return Ok(media);
            };
            let library = scopes
                .and_then(|s| serde_json::from_str::<Vec<DeviceScope>>(&s).ok())
                .is_some_and(|s| s.contains(&DeviceScope::Library));
            if library {
                return Ok(media);
            }
            let key = local_id.unwrap_or_else(|| format!("upload:{upload}"));
            authority::disclosed_media_id(tx, device, media, &key)
        })
        .await?)
}
