//! The async facade of phone sync: `GET /sync/state` and `POST /sync/assets`.
//!
//! Calls of one device are serialised (a per-device lock), so a background and a
//! foreground call cannot interleave their items or store cursors out of order.
//! Items are applied in writer transactions of [`super::CHUNK`] items; each item is
//! idempotent, so a call that failed half-way is simply repeated. The cursor is
//! stored in the last transaction, and only when no item was rejected (except as
//! `not_owner`, which is final): a client that has to resend rejected items must not
//! find its cursor already past them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};

use gallery_db::Db;
use gallery_types::api::sync::{
    AssetOutcome, AssetRejection, AssetResult, MAX_SYNC_ASSETS, SyncAssetsRequest,
    SyncAssetsResponse,
};
use gallery_types::{DeviceId, Timestamp, Visibility};

use super::Rules;
use super::delta::{self, Ctx};
use crate::error::{Error, Result};
use crate::settings::EventRules;

/// Longest accepted client cursor (bytes).
pub const MAX_CURSOR_LEN: usize = 4096;

type Locks = Mutex<HashMap<DeviceId, Weak<tokio::sync::Mutex<()>>>>;

/// Phone-sync service. Cheap to clone.
#[derive(Clone)]
pub struct SyncService {
    db: Db,
    rules: Arc<Rules>,
    events: Arc<EventRules>,
    tz: TimeZone,
    locks: Arc<Locks>,
}

impl std::fmt::Debug for SyncService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncService")
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// Whether a result keeps the call's cursor from being stored: a rejected item the
/// client must send again. A `not_owner` refusal is final (resending cannot succeed),
/// so it does not hold the cursor back.
fn holds_cursor(r: &AssetResult) -> bool {
    r.outcome == AssetOutcome::Rejected && r.reason != Some(AssetRejection::NotOwner)
}

/// The stored cursor of `device`.
pub fn cursor(conn: &Connection, device: DeviceId) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT sync_cursor FROM devices WHERE id = ?1",
            [device],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

impl SyncService {
    /// The service.
    pub fn new(db: Db, rules: Rules, events: EventRules, tz: TimeZone) -> Self {
        Self {
            db,
            rules: Arc::new(rules),
            events: Arc::new(events),
            tz,
            locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The mapping rules.
    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// The stored cursor of `device`.
    pub async fn cursor(&self, device: DeviceId) -> Result<Option<String>> {
        self.db.read(move |tx| cursor(tx, device)).await
    }

    fn device_lock(&self, device: DeviceId) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, w| w.strong_count() > 0);
        if let Some(l) = map.get(&device).and_then(Weak::upgrade) {
            return l;
        }
        let l = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(device, Arc::downgrade(&l));
        l
    }

    /// `POST /sync/assets` for `device`, whose user sees `vis` (only an administrator's
    /// device may unhide an item).
    pub async fn apply(
        &self,
        device: DeviceId,
        req: SyncAssetsRequest,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<SyncAssetsResponse> {
        if req.assets.len() > MAX_SYNC_ASSETS {
            return Err(Error::invalid(
                "assets",
                format!("at most {MAX_SYNC_ASSETS} assets per call"),
            ));
        }
        if let Some(c) = &req.cursor
            && (c.len() > MAX_CURSOR_LEN || c.chars().any(char::is_control))
        {
            return Err(Error::invalid(
                "cursor",
                format!("at most {MAX_CURSOR_LEN} bytes, no control characters"),
            ));
        }
        let lock = self.device_lock(device);
        let _guard = lock.lock().await;

        // Up-front decisions that do not need the database: malformed items and the
        // deletion cap (the first `max_deletions_per_call` deletions in request order).
        let mut pre: Vec<Option<AssetResult>> = Vec::with_capacity(req.assets.len());
        let mut allowed: Vec<bool> = Vec::with_capacity(req.assets.len());
        let mut deletions = 0u32;
        for item in &req.assets {
            let reject = delta::validate(item);
            pre.push(reject.map(|r| delta::rejected(item, r)));
            let mut ok = true;
            if reject.is_none() && item.deleted && self.rules.propagate_deletions {
                ok = deletions < self.rules.max_deletions_per_call;
                deletions = deletions.saturating_add(1);
            }
            allowed.push(ok);
        }
        let any_invalid = pre.iter().any(Option::is_some);

        let mut results: Vec<AssetResult> = Vec::with_capacity(req.assets.len());
        let mut items: Vec<_> = req
            .assets
            .into_iter()
            .zip(pre)
            .zip(allowed)
            .map(|((i, p), a)| (i, p, a))
            .collect();
        let mut chunks: Vec<Vec<_>> = Vec::new();
        while !items.is_empty() {
            let rest = items.split_off(items.len().min(super::CHUNK));
            chunks.push(std::mem::replace(&mut items, rest));
        }
        if chunks.is_empty() {
            chunks.push(Vec::new());
        }
        let last = chunks.len() - 1;
        let mut stored = None;
        for (n, chunk) in chunks.into_iter().enumerate() {
            let rules = self.rules.clone();
            let events = self.events.clone();
            let tz = self.tz.clone();
            let new_cursor = if n == last { req.cursor.clone() } else { None };
            let is_last = n == last;
            let prior_rejected = results.iter().any(holds_cursor);
            let (part, cur) = self
                .db
                .write(move |tx| -> Result<(Vec<AssetResult>, Option<String>)> {
                    crate::sqlfn::register(tx)?;
                    // Unpaired since the request was authenticated: change nothing.
                    super::authority::ensure_device_live(tx, device)?;
                    let ctx = Ctx {
                        rules: &rules,
                        events: &events,
                        tz: &tz,
                        device,
                        vis,
                    };
                    let mut out = Vec::with_capacity(chunk.len());
                    for (item, pre, allowed) in &chunk {
                        let r = match pre {
                            Some(r) => r.clone(),
                            None => delta::apply(tx, &ctx, item, *allowed, now)?,
                        };
                        out.push(r);
                    }
                    // Once every item of the chunk is applied (one may relocate an
                    // item another then hides): their places may be listed now.
                    let mut touched = Vec::new();
                    for (item, _, _) in &chunk {
                        touched.extend(delta::linked_media(tx, device, &item.local_id)?);
                    }
                    crate::geo::places::announce_listed(tx, &touched, now)?;
                    if !is_last {
                        return Ok((out, None));
                    }
                    let rejected = prior_rejected || out.iter().any(holds_cursor);
                    if let Some(c) = new_cursor
                        && !rejected
                    {
                        tx.execute(
                            "UPDATE devices SET sync_cursor = ?2 WHERE id = ?1",
                            params![device, c],
                        )?;
                    }
                    Ok((out, cursor(tx, device)?))
                })
                .await?;
            results.extend(part);
            if is_last {
                stored = cur;
            }
        }
        if any_invalid {
            tracing::info!(%device, "sync call with malformed items (rejected per item)");
        }
        Ok(SyncAssetsResponse {
            results,
            cursor: stored,
        })
    }
}
