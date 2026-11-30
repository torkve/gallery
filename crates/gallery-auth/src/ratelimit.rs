//! In-memory abuse limits (DESIGN.md §10 "Abuse resistance").
//!
//! * [`FailureLimiter`]: per-key failure counter with exponential backoff. After
//!   `free_failures` failures every further failure blocks the key for
//!   `base · 2^(n−1)` (capped); a success clears the key; keys are forgotten after a
//!   quiet period. Used per account and per client IP for logins.
//! * [`RequestLimiter`]: fixed-window request counter per key (per IP on the
//!   unauthenticated device endpoints, applied before any signature work).
//! * [`InFlight`]: concurrent attempts per key, so parallel bursts cannot all pass a
//!   [`FailureLimiter`] check before the first failure is recorded.
//!
//! State is lost on restart, which an attacker cannot trigger. When a failure map is
//! full of live keys, one key that is not currently blocked (the least recently
//! failed) is evicted per new key, so other keys keep their failure history, and so
//! flooding the map with throw-away keys cannot release a blocked account or address;
//! only when every tracked key is blocked is a new key left untracked (logged). A full
//! request map leaves the new key untracked (logged).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gallery_types::Timestamp;

use crate::error::AuthError;
use crate::ttl::TtlMap;

const CAPACITY: usize = 100_000;

/// Parameters of a [`FailureLimiter`].
#[derive(Debug, Clone, Copy)]
pub struct FailurePolicy {
    /// Failures without delay.
    pub free_failures: u32,
    /// First delay.
    pub base: Duration,
    /// Longest delay.
    pub max: Duration,
    /// Forget a key after this long without failures.
    pub forget_after: Duration,
}

#[derive(Debug, Clone, Copy)]
struct FailureState {
    failures: u32,
    blocked_until: Timestamp,
}

/// See the module docs.
#[derive(Debug)]
pub struct FailureLimiter {
    policy: FailurePolicy,
    map: TtlMap<String, FailureState>,
}

fn retry_after(blocked_until: Timestamp, now: Timestamp) -> Option<u64> {
    let ms = blocked_until.as_unix_ms() - now.as_unix_ms();
    (ms > 0).then(|| u64::try_from(ms).unwrap_or(0).div_ceil(1000).max(1))
}

impl FailureLimiter {
    /// A limiter with `policy`.
    pub fn new(policy: FailurePolicy) -> Self {
        Self {
            policy,
            map: TtlMap::new(CAPACITY),
        }
    }

    /// `Err(RateLimited)` while `key` is blocked.
    pub fn check(&self, key: &str, now: Timestamp) -> Result<(), AuthError> {
        let blocked = self
            .map
            .update(&key.to_owned(), now, |s| {
                (retry_after(s.blocked_until, now), true)
            })
            .flatten();
        match blocked {
            Some(secs) => Err(AuthError::RateLimited {
                retry_after_secs: secs,
            }),
            None => Ok(()),
        }
    }

    /// Records a failure of `key`.
    pub fn record_failure(&self, key: &str, now: Timestamp) {
        let p = self.policy;
        let r = self.map.upsert_evicting(
            key.to_owned(),
            now,
            |s: &FailureState| s.blocked_until <= now,
            || FailureState {
                failures: 0,
                blocked_until: now,
            },
            |s, expires| {
                s.failures = s.failures.saturating_add(1);
                if s.failures > p.free_failures {
                    let exp = (s.failures - p.free_failures - 1).min(30);
                    let delay = p.base.saturating_mul(1u32 << exp).min(p.max);
                    s.blocked_until = now.saturating_add(delay);
                }
                *expires = now.saturating_add(p.forget_after.max(p.max));
            },
        );
        if r.is_err() {
            tracing::warn!("failure limiter is full; a key is not tracked");
        }
    }

    /// Clears `key` after a success.
    pub fn record_success(&self, key: &str) {
        self.map.remove(&key.to_owned());
    }
}

/// See the module docs.
#[derive(Debug)]
pub struct RequestLimiter {
    limit: u32,
    window: Duration,
    map: TtlMap<String, u32>,
}

impl RequestLimiter {
    /// At most `limit` requests per key and `window`.
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            map: TtlMap::new(CAPACITY),
        }
    }

    /// Counts a request of `key`; `Err(RateLimited)` above the limit.
    pub fn hit(&self, key: &str, now: Timestamp) -> Result<(), AuthError> {
        let window = self.window;
        let r = self.map.upsert(
            key.to_owned(),
            now,
            || 0,
            |n, expires| {
                if *n == 0 {
                    *expires = now.saturating_add(window);
                }
                *n = n.saturating_add(1);
                (*n, *expires)
            },
        );
        match r {
            Ok((n, _)) if n <= self.limit => Ok(()),
            Ok((_, until)) => Err(AuthError::RateLimited {
                retry_after_secs: retry_after(until, now).unwrap_or(1),
            }),
            Err(_) => {
                tracing::warn!("request limiter is full; a key is not tracked");
                Ok(())
            }
        }
    }
}

/// Attempts of one key that are in flight at once (see [`InFlight`]).
#[derive(Debug)]
pub struct InFlight {
    limit: u32,
    inner: Arc<Mutex<HashMap<String, u32>>>,
}

/// Holds one in-flight slot of a key; released on drop.
#[derive(Debug)]
pub struct InFlightGuard {
    key: String,
    inner: Arc<Mutex<HashMap<String, u32>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = map.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.key);
            }
        }
    }
}

impl InFlight {
    /// At most `limit` concurrent attempts per key.
    ///
    /// A [`FailureLimiter`] is checked before an attempt and updated after it, so a
    /// burst of parallel attempts would all pass the check before the first failure
    /// lands. Bounding the attempts in flight per key closes that gap: with a limit of
    /// 1, attempts of an account run one after another, each seeing the failures of
    /// the previous ones. Entries exist only while attempts run.
    pub fn new(limit: u32) -> Self {
        Self {
            limit: limit.max(1),
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// A slot for `key`, or `RateLimited` (retry in a second) when `limit` attempts
    /// of it are already running.
    pub fn begin(&self, key: &str) -> Result<InFlightGuard, AuthError> {
        let mut map = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let n = map.entry(key.to_owned()).or_insert(0);
        if *n >= self.limit {
            return Err(AuthError::RateLimited {
                retry_after_secs: 1,
            });
        }
        *n += 1;
        Ok(InFlightGuard {
            key: key.to_owned(),
            inner: self.inner.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: i64) -> Timestamp {
        Timestamp::from_unix_secs(secs)
    }

    #[test]
    fn exponential_backoff() {
        let l = FailureLimiter::new(FailurePolicy {
            free_failures: 2,
            base: Duration::from_secs(1),
            max: Duration::from_secs(8),
            forget_after: Duration::from_secs(3600),
        });
        l.record_failure("a", t(0));
        l.record_failure("a", t(0));
        assert!(l.check("a", t(0)).is_ok());
        l.record_failure("a", t(0));
        assert!(matches!(
            l.check("a", t(0)),
            Err(AuthError::RateLimited {
                retry_after_secs: 1
            })
        ));
        assert!(l.check("a", t(1)).is_ok());
        l.record_failure("a", t(1));
        assert!(matches!(
            l.check("a", t(1)),
            Err(AuthError::RateLimited {
                retry_after_secs: 2
            })
        ));
        for _ in 0..10 {
            l.record_failure("a", t(10));
        }
        assert!(matches!(
            l.check("a", t(10)),
            Err(AuthError::RateLimited {
                retry_after_secs: 8
            })
        ));
        assert!(l.check("b", t(10)).is_ok(), "keys are independent");
        l.record_success("a");
        assert!(l.check("a", t(10)).is_ok());
    }

    #[test]
    fn a_full_map_evicts_unblocked_keys_first() {
        let l = FailureLimiter {
            policy: FailurePolicy {
                free_failures: 1,
                base: Duration::from_secs(60),
                max: Duration::from_secs(60),
                forget_after: Duration::from_secs(3600),
            },
            map: TtlMap::new(3),
        };
        l.record_failure("victim", t(0));
        l.record_failure("victim", t(0));
        assert!(l.check("victim", t(1)).is_err());
        for k in ["a", "b", "c", "d"] {
            l.record_failure(k, t(1));
        }
        assert!(
            l.check("victim", t(2)).is_err(),
            "the blocked key survived the flood"
        );
    }

    #[test]
    fn in_flight_slots() {
        let l = InFlight::new(1);
        let g = l.begin("a").unwrap();
        assert!(matches!(l.begin("a"), Err(AuthError::RateLimited { .. })));
        let _b = l.begin("b").unwrap();
        drop(g);
        let _a = l.begin("a").unwrap();
    }

    #[test]
    fn request_windows() {
        let l = RequestLimiter::new(2, Duration::from_secs(60));
        assert!(l.hit("ip", t(0)).is_ok());
        assert!(l.hit("ip", t(1)).is_ok());
        assert!(matches!(
            l.hit("ip", t(2)),
            Err(AuthError::RateLimited {
                retry_after_secs: 58
            })
        ));
        assert!(l.hit("ip", t(60)).is_ok(), "new window");
    }
}
