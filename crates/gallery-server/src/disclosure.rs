//! What upload answers tell a caller about existing content (DESIGN.md §10 "Device
//! scope", `docs/PROTOCOL.md` §6).
//!
//! A device without the `library` scope cannot read the library, so `check`, `known`
//! and `duplicate` answers must not tell it anything about an item it did not create
//! beyond the fact that the content is known: no media id, no metadata. Where the wire
//! format requires an id (`POST /uploads` `known`, `finish`), such a device gets the
//! opaque per-link handle of [`gallery_library::sync::authority::link_handle`]
//! instead.
//!
//! Hidden items exist only for administrators: a caller who is not one is treated, for
//! a hidden item, like a device that did not create it — whatever its scopes, browser
//! sessions included (they get [`gallery_library::sync::authority::user_handle`]). The
//! device whose own upload created the hidden item is still told its id, as its sync
//! answers tell it. Everybody else (administrators, `library` devices and browser
//! sessions for visible items) gets the real id.

use gallery_db::rusqlite::{Connection, OptionalExtension};
use gallery_library::sync::authority;
use gallery_types::api::uploads::{UploadCheckResult, UploadCheckStatus};
use gallery_types::{
    DeviceId, DeviceScope, MediaId, Principal, Role, Sha256Digest, UploadId, UserId, Visibility,
};

use crate::error::ApiResult;
use crate::state::AppState;

/// Who is told about existing content, and how restricted the answers are.
#[derive(Debug, Clone, Copy)]
pub struct Audience {
    user: UserId,
    device: Option<DeviceId>,
    /// The device lacks the `library` scope: only items it created are disclosed.
    narrow: bool,
    vis: Visibility,
}

impl Audience {
    /// The audience of an authenticated request.
    pub fn of(p: &Principal) -> Audience {
        Audience {
            user: p.user_id,
            device: p.device_id(),
            narrow: p
                .device
                .as_ref()
                .is_some_and(|d| !d.scopes.contains(&DeviceScope::Library)),
            vis: p.visibility(),
        }
    }

    /// Whether answers may need to hide something from this audience.
    pub fn restricted(&self) -> bool {
        self.narrow || !self.vis.sees_hidden()
    }

    /// Whether this audience may be told the id of `media`.
    fn may_know(&self, conn: &Connection, media: MediaId) -> gallery_library::Result<bool> {
        let created = match self.device {
            Some(d) => authority::created_by(conn, d, media)?,
            None => false,
        };
        if self.narrow && !created {
            return Ok(false);
        }
        if !self.vis.sees_hidden() && !created {
            let hidden: Option<bool> = conn
                .query_row("SELECT hidden FROM media WHERE id = ?1", [media], |r| {
                    r.get(0)
                })
                .optional()?;
            return Ok(hidden != Some(true));
        }
        Ok(true)
    }

    /// The id this audience is told for `media`: the id itself, or the opaque handle
    /// keyed by `key` (what the client sent).
    fn disclosed(
        &self,
        conn: &Connection,
        media: MediaId,
        key: &str,
    ) -> gallery_library::Result<MediaId> {
        if self.may_know(conn, media)? {
            return Ok(media);
        }
        Ok(match self.device {
            Some(d) => authority::link_handle(d, key),
            None => authority::user_handle(self.user, key),
        })
    }
}

/// `POST /uploads/check`: drops the media id of known content the audience may not
/// know.
pub async fn check_results(
    state: &AppState,
    audience: Audience,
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
    if known.is_empty() || !audience.restricted() {
        return Ok(items);
    }
    let told = state
        .db()
        .read(move |tx| -> gallery_library::Result<Vec<MediaId>> {
            let mut told = Vec::new();
            for m in known {
                if audience.may_know(tx, m)? {
                    told.push(m);
                }
            }
            Ok(told)
        })
        .await?;
    for i in &mut items {
        if let UploadCheckStatus::Known { media_id, .. } = &mut i.status
            && media_id.is_some_and(|m| !told.contains(&m))
        {
            *media_id = None;
        }
    }
    Ok(items)
}

/// `POST /uploads` answered `known`: the id the audience is told. The handle key is the
/// link's `local_id`, or the content hash when the request recorded no link.
pub async fn known_id(
    state: &AppState,
    audience: Audience,
    media: MediaId,
    local_id: Option<&str>,
    sha256: &Sha256Digest,
) -> ApiResult<MediaId> {
    if !audience.restricted() {
        return Ok(media);
    }
    let key = match local_id {
        Some(l) => l.to_owned(),
        None => format!("sha:{sha256}"),
    };
    Ok(state
        .db()
        .read(move |tx| audience.disclosed(tx, media, &key))
        .await?)
}

/// `finish` (authenticated by the upload token alone): the id the uploader is told.
/// The audience is read from the upload: its user (and that user's role now) and
/// device.
pub async fn finish_id(state: &AppState, upload: UploadId, media: MediaId) -> ApiResult<MediaId> {
    Ok(state
        .db()
        .read(move |tx| -> gallery_library::Result<MediaId> {
            type Row = (
                UserId,
                Option<DeviceId>,
                Option<String>,
                Option<String>,
                Option<Role>,
            );
            let row: Option<Row> = tx
                .query_row(
                    "SELECT u.user_id, u.device_id, d.scopes_json, \
                         json_extract(u.client_meta_json, '$.local_id'), us.role \
                     FROM uploads u LEFT JOIN devices d ON d.id = u.device_id \
                         LEFT JOIN users us ON us.id = u.user_id \
                     WHERE u.id = ?1",
                    [upload],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((user, device, scopes, local_id, role)) = row else {
                return Ok(media);
            };
            let library = scopes
                .and_then(|s| serde_json::from_str::<Vec<DeviceScope>>(&s).ok())
                .is_some_and(|s| s.contains(&DeviceScope::Library));
            let audience = Audience {
                user,
                device,
                narrow: device.is_some() && !library,
                // A user who is gone or unknown is told nothing hidden.
                vis: if role == Some(Role::Admin) {
                    Visibility::All
                } else {
                    Visibility::NotHidden
                },
            };
            let key = local_id.unwrap_or_else(|| format!("upload:{upload}"));
            audience.disclosed(tx, media, &key)
        })
        .await?)
}
