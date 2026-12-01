//! Resumable uploads (`docs/PROTOCOL.md` §6): `check`, create, offset, append, finish.
//!
//! Upload tokens are issued and verified by the auth package (`gallery-auth`); this
//! module stores the token hash and expiry with the row, checks the verified hash
//! when an operation starts and again whenever a `PATCH` records received bytes, so a
//! transfer running under a token that was re-issued meanwhile stops at its next
//! checkpoint.

use std::io::SeekFrom;
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use gallery_types::api::uploads::{
    CreateUploadRequest, FinishState, MAX_CHECK_ITEMS, UploadCheckItem, UploadCheckResult,
    UploadCheckStatus,
};
use gallery_types::client_meta::{ClientMeta, ResourceRole};
use gallery_types::{DeviceId, MediaId, Sha256Digest, Timestamp, UploadId, UserId};

use super::commit::{self, Known};
use super::error::{IngestError, IngestResult};
use super::{Digests, Ingest, Origin, StagedFile, fail_upload, naming, space};

/// A `PATCH` body that stays silent this long is abandoned (its bytes are kept).
pub const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Received bytes are flushed and recorded at least every this many bytes.
const CHECKPOINT_BYTES: u64 = 64 << 20;

/// Longest accepted `client_meta` text field (ids, names), in bytes.
const MAX_META_TEXT: usize = 512;
/// Most album names per upload.
const MAX_ALBUMS: usize = 200;

/// Free space for uploads (see [`Ingest::space`]).
#[derive(Debug, Clone, Copy)]
struct Space {
    staging: u64,
    library: u64,
    same_fs: bool,
}

/// Who uploads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uploader {
    /// User.
    pub user_id: UserId,
    /// Device (`None` for browser sessions).
    pub device_id: Option<DeviceId>,
}

/// A token issued by the auth package for a new or re-issued upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenGrant {
    /// SHA-256 of the token.
    pub hash: [u8; 32],
    /// Expiry (also the upload's expiry).
    pub expires: Timestamp,
}

/// `POST /uploads` outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// Started or resumed (`201` with the granted token).
    Upload {
        /// Upload id.
        id: UploadId,
        /// Bytes already received.
        offset: u64,
        /// Expiry.
        expires: Timestamp,
    },
    /// Content already present (`200 known`).
    Known(MediaId),
}

/// What the auth layer needs to verify a presented token against an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadAuth {
    /// Stored token hash (`None` once revoked).
    pub token_hash: Option<Vec<u8>>,
    /// Expiry.
    pub expires: Timestamp,
}

#[derive(Debug, Clone)]
struct Row {
    state: String,
    user_id: UserId,
    device_id: Option<DeviceId>,
    sha256: Sha256Digest,
    size: u64,
    received: u64,
    file_name: String,
    mtime: Option<Timestamp>,
    client_meta_json: String,
    token_hash: Option<Vec<u8>>,
    expires: Timestamp,
    staging_name: String,
    media_id: Option<MediaId>,
}

fn load(conn: &Connection, id: UploadId) -> IngestResult<Option<Row>> {
    conn.query_row(
        "SELECT state, user_id, device_id, sha256, size, received, file_name, mtime, \
             client_meta_json, token_hash, expires_at, staging_name, media_id \
         FROM uploads WHERE id = ?1",
        [id],
        |r| {
            Ok(Row {
                state: r.get(0)?,
                user_id: r.get(1)?,
                device_id: r.get(2)?,
                sha256: r.get(3)?,
                size: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
                received: u64::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
                file_name: r.get(6)?,
                mtime: r.get(7)?,
                client_meta_json: r.get(8)?,
                token_hash: r.get(9)?,
                expires: r.get(10)?,
                staging_name: r.get(11)?,
                media_id: r.get(12)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// What an operation may do with an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Transfer,
    Finish,
}

/// Checks the verified token hash and the state for `purpose`.
fn authorize(
    row: Option<Row>,
    token: &[u8; 32],
    purpose: Purpose,
    now: Timestamp,
) -> IngestResult<Row> {
    let Some(row) = row else {
        return Err(IngestError::TokenInvalid);
    };
    if row.token_hash.as_deref() != Some(&token[..]) {
        return Err(IngestError::TokenInvalid);
    }
    match row.state.as_str() {
        "expired" | "failed" => return Err(IngestError::Expired),
        "imported" | "duplicate" if purpose == Purpose::Transfer => {
            return Err(IngestError::TokenInvalid);
        }
        _ => {}
    }
    if row.expires <= now {
        return Err(IngestError::Expired);
    }
    Ok(row)
}

fn i64_of(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn check_text(field: &'static str, v: Option<&str>) -> IngestResult<()> {
    match v {
        Some(s) if s.is_empty() || s.len() > MAX_META_TEXT || s.contains('\0') => Err(
            IngestError::invalid(field, format!("must be 1..={MAX_META_TEXT} bytes")),
        ),
        _ => Ok(()),
    }
}

/// Validates `client_meta` (`422 validation_failed`).
pub fn validate_client_meta(m: &ClientMeta) -> IngestResult<()> {
    check_text("client_meta.local_id", m.local_id.as_deref())?;
    check_text("client_meta.cloud_id", m.cloud_id.as_deref())?;
    check_text("client_meta.live_photo_id", m.live_photo_id.as_deref())?;
    check_text("client_meta.burst_id", m.burst_id.as_deref())?;
    check_text("client_meta.time_zone", m.time_zone.as_deref())?;
    if let Some(n) = &m.original_file_name {
        naming::check_client_name(n).map_err(|_| {
            IngestError::invalid("client_meta.original_file_name", "not a valid file name")
        })?;
    }
    if m.albums.len() > MAX_ALBUMS {
        return Err(IngestError::invalid(
            "client_meta.albums",
            format!("at most {MAX_ALBUMS} albums"),
        ));
    }
    for a in &m.albums {
        check_text("client_meta.albums", Some(a))?;
    }
    // The phone-sync album rules (ids parallel to names, no control characters).
    let ids = (!m.album_ids.is_empty()).then_some(m.album_ids.as_slice());
    if crate::sync::albums::parse(&m.albums, ids).is_none() {
        return Err(IngestError::invalid(
            "client_meta.album_ids",
            "album names must be non-blank without control characters, and album_ids \
             (when sent) parallel to albums",
        ));
    }
    if let Some(o) = m.utc_offset_min
        && o.abs() > gallery_types::time::MAX_OFFSET_MIN
    {
        return Err(IngestError::invalid(
            "client_meta.utc_offset_min",
            "out of range",
        ));
    }
    if let Some(g) = &m.location {
        g.validate()
            .map_err(|e| IngestError::invalid("client_meta.location", e.reason))?;
    }
    if m.attach_to.is_some()
        && m.resource_role.unwrap_or(ResourceRole::Original) == ResourceRole::Original
    {
        return Err(IngestError::invalid(
            "client_meta.attach_to",
            "only non-original resources can be attached",
        ));
    }
    Ok(())
}

/// The open upload of this content by the same device (or the same user, for browser
/// sessions).
fn find_partial(
    conn: &Connection,
    who: Uploader,
    sha: &Sha256Digest,
    size: u64,
    now: Timestamp,
) -> IngestResult<Option<(UploadId, u64)>> {
    conn.query_row(
        "SELECT id, received FROM uploads WHERE sha256 = ?1 AND size = ?2 \
           AND state IN ('receiving', 'received') AND expires_at > ?3 \
           AND user_id = ?4 AND device_id IS ?5 \
         ORDER BY id DESC LIMIT 1",
        params![sha, i64_of(size), now, who.user_id, who.device_id],
        |r| Ok((r.get(0)?, u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0))),
    )
    .optional()
    .map_err(Into::into)
}

/// A random staging file name.
fn staging_name() -> IngestResult<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| IngestError::Io(std::io::Error::other(e.to_string())))?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("up-{hex}.part"))
}

impl Ingest {
    /// Free bytes for uploads: the smaller of the staging and the primary library file
    /// systems (they differ when staging is configured elsewhere).
    async fn free_bytes(&self) -> IngestResult<u64> {
        let sp = self.space(false).await?;
        Ok(sp.staging.min(sp.library))
    }

    /// Free bytes of the staging and the primary library file systems; with `probe`,
    /// also whether a staged file reaches the library root by a rename (then staged
    /// bytes already occupy their final space). That is tried with a probe file
    /// ([`super::place::rename_capable`]), not judged from `st_dev`, which bind mounts
    /// share; without `probe`, `same_fs` is `false` (the cautious answer).
    async fn space(&self, probe: bool) -> IngestResult<Space> {
        let staging = self.config().staging_dir.clone();
        let root = self.config().roots.first().cloned();
        tokio::task::spawn_blocking(move || -> std::io::Result<Space> {
            let s = space::free_bytes(&staging)?;
            Ok(match root {
                Some(r) => Space {
                    staging: s,
                    library: space::free_bytes(&r)?,
                    same_fs: probe && super::place::rename_capable(&staging, &r, "")?,
                },
                None => Space {
                    staging: s,
                    library: s,
                    same_fs: true,
                },
            })
        })
        .await
        .map_err(|e| IngestError::Io(std::io::Error::other(e)))?
        .map_err(IngestError::Io)
    }

    fn staged_path(&self, name: &str) -> PathBuf {
        self.config().staging_dir.join(name)
    }

    /// `POST /uploads/check` for `who`.
    pub async fn check_uploads(
        &self,
        who: Uploader,
        items: Vec<UploadCheckItem>,
        now: Timestamp,
    ) -> IngestResult<Vec<UploadCheckResult>> {
        if items.len() > MAX_CHECK_ITEMS {
            return Err(IngestError::invalid(
                "items",
                format!("at most {MAX_CHECK_ITEMS} items"),
            ));
        }
        self.db()
            .read(move |tx| -> IngestResult<Vec<UploadCheckResult>> {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    let status = match lookup_sha(tx, &it.sha256, it.size)? {
                        Some(Known::Ignored) => UploadCheckStatus::Known {
                            media_id: None,
                            ignored: true,
                        },
                        Some(Known::Media(m)) => UploadCheckStatus::Known {
                            media_id: Some(m),
                            ignored: false,
                        },
                        None => match find_partial(tx, who, &it.sha256, it.size, now)? {
                            Some((upload_id, offset)) => {
                                UploadCheckStatus::Partial { upload_id, offset }
                            }
                            None => UploadCheckStatus::New,
                        },
                    };
                    out.push(UploadCheckResult {
                        sha256: it.sha256,
                        size: it.size,
                        status,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// `POST /uploads`: dedupe, resume an open upload (same id, fresh token), or start
    /// a new one. `grant` is the token the caller will hand out for a 201.
    pub async fn create_upload(
        &self,
        who: Uploader,
        req: CreateUploadRequest,
        grant: TokenGrant,
        now: Timestamp,
    ) -> IngestResult<Created> {
        naming::check_client_name(&req.file_name)?;
        validate_client_meta(&req.client_meta)?;
        let limits = self.config().limits;
        if req.size > limits.max_file_bytes {
            return Err(IngestError::TooLarge {
                max: limits.max_file_bytes,
            });
        }
        let (sha, size) = (req.sha256, req.size);
        let known = self.db().read(move |tx| lookup_sha(tx, &sha, size)).await?;
        match known {
            Some(Known::Ignored) => return Err(IngestError::Ignored),
            Some(Known::Media(m)) => {
                let meta = req.client_meta.clone();
                let Some(device) = who.device_id else {
                    return Ok(Created::Known(m));
                };
                if meta.local_id.is_none() {
                    return Ok(Created::Known(m));
                }
                // Amendment 4: record the link and apply this request's client_meta,
                // deciding on the content again inside the write (it may have been
                // purged or removed since the read).
                let commit_cfg = self.config().commit.clone();
                let outcome = self
                    .db()
                    .write(move |tx| -> IngestResult<Option<Known>> {
                        let Some(local) = meta.local_id.as_deref() else {
                            return Ok(Some(Known::Media(m)));
                        };
                        let m = match lookup_sha(tx, &sha, size)? {
                            Some(Known::Media(m)) => m,
                            other => return Ok(other),
                        };
                        let role = meta.resource_role.unwrap_or(ResourceRole::Original);
                        commit::upsert_link(
                            tx,
                            &commit_cfg,
                            device,
                            local,
                            role,
                            meta.cloud_id.as_deref(),
                            m,
                            now,
                        )?;
                        // The original is known: an earlier resource's provisional item
                        // joins it (PROTOCOL.md §6.6), before this resource's facts are
                        // applied, so the link keeps owning what it asserts.
                        if role == ResourceRole::Original {
                            commit::absorb_provisional(
                                tx,
                                &commit_cfg,
                                device,
                                local,
                                meta.live_photo_id.as_deref(),
                                m,
                                now,
                            )?;
                        }
                        let facts = crate::sync::links::LinkFacts {
                            albums: &meta.albums,
                            album_ids: &meta.album_ids,
                            favorite: meta.favorite,
                            hidden: meta.hidden,
                            burst_id: meta.burst_id.as_deref(),
                            burst_picked: meta.burst_picked,
                            live_photo_id: meta.live_photo_id.as_deref(),
                        };
                        crate::sync::links::record_link_facts(
                            tx,
                            &commit_cfg.mapping,
                            &commit_cfg.events,
                            device,
                            local,
                            m,
                            &facts,
                            crate::sync::links::LinkKind::Existing,
                            now,
                        )?;
                        Ok(Some(Known::Media(m)))
                    })
                    .await?;
                match outcome {
                    Some(Known::Media(m)) => return Ok(Created::Known(m)),
                    Some(Known::Ignored) => return Err(IngestError::Ignored),
                    // Purged meanwhile: upload it like new content.
                    None => {}
                }
            }
            None => {}
        }
        let meta_json = serde_json::to_string(&req.client_meta)?;
        let file_name = req.file_name.clone();
        let mtime = req.mtime;
        // Resume an open upload of the same content.
        let resumed = {
            let (meta_json, file_name) = (meta_json.clone(), file_name.clone());
            self.db()
                .write(move |tx| -> IngestResult<Option<(UploadId, u64)>> {
                    let Some((id, received)) = find_partial(tx, who, &sha, size, now)? else {
                        return Ok(None);
                    };
                    tx.execute(
                        "UPDATE uploads SET token_hash = ?2, expires_at = ?3, file_name = ?4, \
                             mtime = ?5, client_meta_json = ?6, updated_at = ?7 WHERE id = ?1",
                        params![
                            id,
                            &grant.hash[..],
                            grant.expires,
                            file_name,
                            mtime,
                            meta_json,
                            now
                        ],
                    )?;
                    Ok(Some((id, received)))
                })
                .await?
        };
        if let Some((id, offset)) = resumed {
            return Ok(Created::Upload {
                id,
                offset,
                expires: grant.expires,
            });
        }
        let sp = self.space(true).await?;
        if sp.staging.min(sp.library) < limits.min_free_bytes.saturating_add(size) {
            return Err(IngestError::InsufficientStorage);
        }
        let min_free = limits.min_free_bytes;
        let name = staging_name()?;
        let quota = limits.staging_quota_bytes;
        let id = {
            let name = name.clone();
            self.db()
                .write(move |tx| -> IngestResult<UploadId> {
                    let used: i64 = tx.query_row(
                        "SELECT coalesce(sum(size), 0) FROM uploads \
                         WHERE state IN ('receiving', 'received') AND expires_at > ?1 \
                           AND ((?2 IS NOT NULL AND device_id = ?2) \
                                OR (?2 IS NULL AND device_id IS NULL AND user_id = ?3))",
                        params![now, who.device_id, who.user_id],
                        |r| r.get(0),
                    )?;
                    // A device may carry its own quota (`devices.staging_quota_bytes`).
                    let own: Option<i64> = match who.device_id {
                        Some(d) => tx
                            .query_row(
                                "SELECT staging_quota_bytes FROM devices WHERE id = ?1",
                                [d],
                                |r| r.get(0),
                            )
                            .optional()?
                            .flatten(),
                        None => None,
                    };
                    let quota = own.and_then(|q| u64::try_from(q).ok()).unwrap_or(quota);
                    if u64::try_from(used).unwrap_or(0).saturating_add(size) > quota {
                        return Err(IngestError::QuotaExceeded);
                    }
                    // Free space is reserved for what every open upload still needs
                    // (decided in this transaction, so concurrent creates cannot
                    // over-commit together). Staging owes the missing bytes of each
                    // upload; a separate library file system owes every open upload's
                    // whole size (placement copies it there).
                    let u = |v: i64| u64::try_from(v).unwrap_or(0);
                    let missing: i64 = tx.query_row(
                        "SELECT coalesce(sum(size - received), 0) FROM uploads \
                         WHERE state = 'receiving' AND expires_at > ?1",
                        [now],
                        |r| r.get(0),
                    )?;
                    let room = |free: u64, owed: u64| {
                        free >= min_free.saturating_add(owed).saturating_add(size)
                    };
                    if !room(sp.staging, u(missing)) {
                        return Err(IngestError::InsufficientStorage);
                    }
                    if !sp.same_fs {
                        let open: i64 = tx.query_row(
                            "SELECT coalesce(sum(size), 0) FROM uploads \
                             WHERE state IN ('receiving', 'received') AND expires_at > ?1",
                            [now],
                            |r| r.get(0),
                        )?;
                        if !room(sp.library, u(open)) {
                            return Err(IngestError::InsufficientStorage);
                        }
                    }
                    let inserted = tx.execute(
                        "INSERT INTO uploads (user_id, device_id, sha256, size, file_name, mtime, \
                             client_meta_json, token_hash, expires_at, staging_name, created_at, updated_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                        params![
                            who.user_id,
                            who.device_id,
                            sha,
                            i64_of(size),
                            file_name,
                            mtime,
                            meta_json,
                            &grant.hash[..],
                            grant.expires,
                            name,
                            now
                        ],
                    );
                    match inserted {
                        Ok(_) => Ok(UploadId(tx.last_insert_rowid())),
                        // The user or device was deleted after this request authenticated.
                        Err(rusqlite::Error::SqliteFailure(e, _))
                            if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY =>
                        {
                            Err(IngestError::Library(crate::Error::Conflict(
                                "the uploading user or device no longer exists".into(),
                            )))
                        }
                        Err(e) => Err(e.into()),
                    }
                })
                .await?
        };
        // The row exists before its staging file, so the GC never sees an orphan.
        let path = self.staged_path(&name);
        let created = tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|f| f.sync_all())
        })
        .await
        .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
        if let Err(e) = created {
            let _ = self
                .db()
                .write(move |tx| -> IngestResult<usize> {
                    Ok(tx.execute("DELETE FROM uploads WHERE id = ?1", [id])?)
                })
                .await;
            return Err(e.into());
        }
        Ok(Created::Upload {
            id,
            offset: 0,
            expires: grant.expires,
        })
    }

    /// The stored token hash and expiry of an upload (`None`: unknown id, or an
    /// upload of a revoked device).
    pub async fn upload_auth(&self, id: UploadId) -> IngestResult<Option<UploadAuth>> {
        self.db()
            .read(move |tx| -> IngestResult<_> {
                Ok(tx
                    .query_row(
                        // An upload of a revoked device has no valid token (its
                        // tokens bypass DPoP, so revocation must reach them too).
                        "SELECT u.token_hash, u.expires_at FROM uploads u \
                         WHERE u.id = ?1 AND (u.device_id IS NULL OR NOT EXISTS \
                             (SELECT 1 FROM devices d WHERE d.id = u.device_id \
                                AND d.revoked_at IS NOT NULL))",
                        [id],
                        |r| {
                            Ok(UploadAuth {
                                token_hash: r.get(0)?,
                                expires: r.get(1)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    /// `HEAD /uploads/{id}`: `(offset, declared size)`.
    pub async fn upload_offset(
        &self,
        id: UploadId,
        token: [u8; 32],
        now: Timestamp,
    ) -> IngestResult<(u64, u64)> {
        let row = self.db().read(move |tx| load(tx, id)).await?;
        let row = authorize(row, &token, Purpose::Transfer, now)?;
        Ok((row.received, row.size))
    }

    /// `PATCH /uploads/{id}`: appends `body` at `offset`. Returns the new offset. The
    /// bytes are flushed before the offset is recorded; bytes of a body that breaks off
    /// are kept. A newer `PATCH` of the same upload supersedes this one.
    ///
    /// The transfer runs in its own task: when the client disconnects, the server
    /// drops the request future, and the task still sees the body end, flushes and
    /// records the bytes that arrived.
    pub async fn append_upload<S, E>(
        &self,
        id: UploadId,
        token: [u8; 32],
        offset: u64,
        body: S,
        now: Timestamp,
    ) -> IngestResult<u64>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
        E: std::fmt::Display + Send + 'static,
    {
        let me = self.clone();
        tokio::spawn(async move {
            let guard = me.slot_guard(id);
            me.append_locked(guard.slot(), id, token, offset, body, now)
                .await
        })
        .await
        .map_err(|e| IngestError::Unavailable(format!("append task: {e}")))?
    }

    async fn append_locked<S, E>(
        &self,
        slot: &super::UploadSlot,
        id: UploadId,
        token: [u8; 32],
        offset: u64,
        mut body: S,
        now: Timestamp,
    ) -> IngestResult<u64>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + Unpin,
        E: std::fmt::Display,
    {
        // Supersede any older writer of this upload, then wait for it to stop.
        let mut mine = 0;
        slot.generation.send_modify(|g| {
            *g += 1;
            mine = *g;
        });
        let mut superseded = slot.generation.subscribe();
        let _guard = slot.lock.lock().await;
        if *superseded.borrow() != mine {
            let row = self.db().read(move |tx| load(tx, id)).await?;
            let row = authorize(row, &token, Purpose::Transfer, now)?;
            return Err(IngestError::OffsetMismatch {
                offset: row.received,
            });
        }
        let row = self.db().read(move |tx| load(tx, id)).await?;
        let row = authorize(row, &token, Purpose::Transfer, now)?;
        if row.state != "receiving" || offset != row.received {
            return Err(IngestError::OffsetMismatch {
                offset: row.received,
            });
        }
        let min_free = self.config().limits.min_free_bytes;
        // A complete upload needs no room here: placing it (`finish`) checks the room a
        // copy to another file system needs, after the duplicate lookup.
        if row.received < row.size && self.free_bytes().await? < min_free {
            return Err(IngestError::InsufficientStorage);
        }
        let path = self.staged_path(&row.staging_name);
        let mut file = match tokio::fs::OpenOptions::new().write(true).open(&path).await {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // The staged bytes are gone (GC, operator): discard the upload.
                self.db()
                    .write(move |tx| fail_upload(tx, id, "staging file lost", now))
                    .await?;
                return Err(IngestError::Expired);
            }
            Err(e) => return Err(e.into()),
        };
        // A tail past the recorded offset was never acknowledged: drop it.
        file.set_len(row.received).await?;
        file.seek(SeekFrom::Start(row.received)).await?;
        let mut received = row.received;
        let mut recorded = row.received;
        let mut exceeded = false;
        let mut out_of_space = false;
        loop {
            let next = tokio::select! {
                n = tokio::time::timeout(BODY_IDLE_TIMEOUT, body.next()) => n,
                _ = superseded.wait_for(|g| *g != mine) => {
                    tracing::debug!(upload = %id, "PATCH superseded by a newer request");
                    break;
                }
            };
            let chunk = match next {
                Err(_) => {
                    tracing::debug!(upload = %id, "PATCH body idle; keeping the bytes received");
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    tracing::debug!(upload = %id, error = %e, "PATCH body broke off; keeping the bytes received");
                    break;
                }
                Ok(Some(Ok(c))) => c,
            };
            let room = row.size - received;
            let take = usize::try_from(room).map_or(chunk.len(), |r| r.min(chunk.len()));
            if take > 0 {
                file.write_all(&chunk[..take]).await?;
                received += take as u64;
            }
            if take < chunk.len() {
                exceeded = true;
                break;
            }
            if received - recorded >= CHECKPOINT_BYTES {
                file.sync_data().await?;
                self.record_received(id, token, recorded, received, now)
                    .await?;
                recorded = received;
                if received < row.size && self.free_bytes().await? < min_free {
                    out_of_space = true;
                    break;
                }
            }
        }
        file.sync_data().await?;
        drop(file);
        if received != recorded {
            self.record_received(id, token, recorded, received, now)
                .await?;
        }
        if exceeded {
            return Err(IngestError::SizeExceeded { offset: received });
        }
        if out_of_space {
            return Err(IngestError::InsufficientStorage);
        }
        if received == row.size {
            self.verify_received(id, &row, now).await?;
        }
        Ok(received)
    }

    async fn record_received(
        &self,
        id: UploadId,
        token: [u8; 32],
        from: u64,
        to: u64,
        now: Timestamp,
    ) -> IngestResult<()> {
        let n = self
            .db()
            .write(move |tx| -> IngestResult<usize> {
                Ok(tx.execute(
                    "UPDATE uploads SET received = ?3, updated_at = ?4 \
                     WHERE id = ?1 AND received = ?2 AND state = 'receiving' AND token_hash = ?5",
                    params![id, i64_of(from), i64_of(to), now, &token[..]],
                )?)
            })
            .await?;
        if n == 1 {
            Ok(())
        } else {
            // Re-issued token, discarded upload or a concurrent writer: let the client
            // re-synchronise (HEAD) with a token it holds.
            Err(IngestError::TokenInvalid)
        }
    }

    /// Streaming SHA-256 + MD5 pass over a completely received upload. A match marks
    /// it `received` (MD5 stored); a mismatch discards it.
    async fn verify_received(
        &self,
        id: UploadId,
        row: &Row,
        now: Timestamp,
    ) -> IngestResult<Digests> {
        let path = self.staged_path(&row.staging_name);
        let digests = match self.hash(path.clone()).await {
            Ok(d) => d,
            Err(IngestError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                self.db()
                    .write(move |tx| fail_upload(tx, id, "staging file lost", now))
                    .await?;
                return Err(IngestError::Expired);
            }
            Err(e) => return Err(e),
        };
        if digests.sha256 != row.sha256 || digests.size != row.size {
            self.db()
                .write(move |tx| fail_upload(tx, id, "SHA-256 mismatch", now))
                .await?;
            let _ = tokio::fs::remove_file(&path).await;
            return Err(IngestError::HashMismatch);
        }
        let md5 = digests.md5;
        self.db()
            .write(move |tx| -> IngestResult<()> {
                tx.execute(
                    "UPDATE uploads SET state = 'received', updated_at = ?2 \
                     WHERE id = ?1 AND state = 'receiving' AND received = size",
                    params![id, now],
                )?;
                tx.execute(
                    "INSERT INTO upload_digests (upload_id, md5, verified_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (upload_id) DO UPDATE SET md5 = excluded.md5, verified_at = excluded.verified_at",
                    params![id, &md5[..], now],
                )?;
                Ok(())
            })
            .await?;
        Ok(digests)
    }

    /// `POST /uploads/{id}/finish`: imports a completely received upload; repeating it
    /// returns the same answer.
    pub async fn finish_upload(
        &self,
        id: UploadId,
        token: [u8; 32],
        now: Timestamp,
    ) -> IngestResult<(FinishState, MediaId)> {
        // Detached from the request: a client that disconnects (and retries) must not
        // interrupt the placement between its journal row and its commit.
        let me = self.clone();
        tokio::spawn(async move {
            let guard = me.slot_guard(id);
            let _locked = guard.slot().lock.lock().await;
            me.finish_locked(id, token, now).await
        })
        .await
        .map_err(|e| IngestError::Unavailable(format!("finish task: {e}")))?
    }

    async fn finish_locked(
        &self,
        id: UploadId,
        token: [u8; 32],
        now: Timestamp,
    ) -> IngestResult<(FinishState, MediaId)> {
        let row = self.db().read(move |tx| load(tx, id)).await?;
        let row = authorize(row, &token, Purpose::Finish, now)?;
        let done = match row.state.as_str() {
            "imported" => Some(FinishState::Imported),
            "duplicate" => Some(FinishState::Duplicate),
            _ => None,
        };
        if let Some(state) = done {
            return row.media_id.map(|m| (state, m)).ok_or(IngestError::Expired);
        }
        if row.received < row.size {
            return Err(IngestError::Incomplete {
                offset: row.received,
            });
        }
        // The room a cross-file-system copy needs is checked at placement, after the
        // duplicate lookup (a duplicate is never refused for lack of space) and with a
        // reservation shared by concurrent placements.
        let md5: Option<Vec<u8>> = self
            .db()
            .read(move |tx| -> IngestResult<_> {
                Ok(tx
                    .query_row(
                        "SELECT md5 FROM upload_digests WHERE upload_id = ?1",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await?;
        let digests = match (
            row.state.as_str(),
            md5.and_then(|m| <[u8; 16]>::try_from(m).ok()),
        ) {
            ("received", Some(md5)) => Digests {
                sha256: row.sha256,
                md5,
                size: row.size,
            },
            // Received completely but not verified yet (or the digest row is missing).
            _ => self.verify_received(id, &row, now).await?,
        };
        let client_meta: ClientMeta =
            serde_json::from_str(&row.client_meta_json).unwrap_or_default();
        let file_name = client_meta
            .original_file_name
            .clone()
            .filter(|o| same_extension(o, &row.file_name))
            .unwrap_or_else(|| row.file_name.clone());
        let staged = StagedFile {
            path: self.staged_path(&row.staging_name),
            digests,
            file_name,
            mtime: row.mtime,
            client_meta,
        };
        let origin = Origin::Upload {
            upload_id: id,
            user_id: row.user_id,
            device_id: row.device_id,
            token_hash: Some(token),
        };
        match self.import_staged(&staged, origin, now).await {
            Ok(super::Committed::Imported(m)) => Ok((FinishState::Imported, m)),
            Ok(super::Committed::Duplicate(m)) => Ok((FinishState::Duplicate, m)),
            Err(e @ (IngestError::Unsupported(_) | IngestError::Ignored)) => {
                let msg = e.to_string();
                self.db()
                    .write(move |tx| fail_upload(tx, id, &msg, now))
                    .await?;
                let _ = tokio::fs::remove_file(&staged.path).await;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether two names have the same extension (case-insensitive).
fn same_extension(a: &str, b: &str) -> bool {
    let ext = |n: &str| crate::files::split_name(n).1.to_lowercase();
    ext(a) == ext(b)
}

/// Content lookup for uploads: SHA-256 only is not enough for Shotwell rows, but the
/// client's MD5 is not known before the bytes arrive, so `check`/create match by
/// SHA-256 (and size) only; the finish path also matches MD5.
fn lookup_sha(conn: &Connection, sha: &Sha256Digest, size: u64) -> IngestResult<Option<Known>> {
    let ignored = conn
        .query_row(
            "SELECT 1 FROM ignored_hashes WHERE sha256 = ?1 LIMIT 1",
            [sha],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if ignored {
        return Ok(Some(Known::Ignored));
    }
    let found: Option<MediaId> = conn
        .query_row(
            "SELECT id FROM media WHERE sha256 = ?1 AND size = ?2 \
             UNION ALL SELECT media_id FROM media_files WHERE sha256 = ?1 AND size = ?2 LIMIT 1",
            params![sha, i64_of(size)],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.map(Known::Media))
}

impl Ingest {
    /// `DELETE /uploads/{id}`: the client gives up an unfinished upload. A writer still
    /// waiting for body bytes is superseded, the upload is marked `failed`, its token
    /// revoked and its staged bytes deleted. An upload that has been imported (or is
    /// being imported right now: the finish holds the upload's lock, so this waits and
    /// then sees the outcome) is a [`IngestError::Conflict`]-style refusal.
    pub async fn discard_upload(
        &self,
        id: UploadId,
        token: [u8; 32],
        now: Timestamp,
    ) -> IngestResult<()> {
        let imported = || {
            IngestError::Library(crate::Error::Conflict(
                "the upload has been imported".into(),
            ))
        };
        // Authorised before anything is signalled: only the token holder may interrupt
        // a running PATCH.
        let row = self.db().read(move |tx| load(tx, id)).await?;
        let row = authorize(row, &token, Purpose::Finish, now)?;
        if matches!(row.state.as_str(), "imported" | "duplicate") {
            return Err(imported());
        }
        let me = self.clone();
        tokio::spawn(async move {
            let guard = me.slot_guard(id);
            // A PATCH waiting for body bytes stops at once instead of holding the lock.
            guard.slot().generation.send_modify(|g| *g += 1);
            let _locked = guard.slot().lock.lock().await;
            // Checked again under the lock: a finish may have imported it meanwhile.
            let row = me.db().read(move |tx| load(tx, id)).await?;
            let row = authorize(row, &token, Purpose::Finish, now)?;
            if matches!(row.state.as_str(), "imported" | "duplicate") {
                return Err(imported());
            }
            me.db()
                .write(move |tx| -> IngestResult<()> {
                    tx.execute(
                        "UPDATE uploads SET state = 'failed', error = 'discarded by the client', \
                             token_hash = NULL, updated_at = ?2 \
                         WHERE id = ?1 AND state IN ('receiving', 'received')",
                        params![id, now],
                    )?;
                    tx.execute("DELETE FROM upload_digests WHERE upload_id = ?1", [id])?;
                    Ok(())
                })
                .await?;
            match tokio::fs::remove_file(me.staged_path(&row.staging_name)).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                // The staging GC removes files without an open upload later.
                Err(e) => {
                    tracing::warn!(upload = %id, error = %e, "cannot delete a discarded upload's staged bytes")
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| IngestError::Unavailable(format!("discard task: {e}")))?
    }
}
