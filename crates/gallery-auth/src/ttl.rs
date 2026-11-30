//! A bounded in-memory map with per-entry expiry, used for WebAuthn ceremonies, login
//! tickets, the DPoP replay cache and the attempt limiters. Expired entries are swept
//! lazily when the map fills up; there is no background task. When the map is full of
//! live entries, inserts fail instead of evicting (eviction would re-enable replays).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;

use gallery_types::Timestamp;

/// The map is full of live entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

struct Entry<V> {
    expires: Timestamp,
    value: V,
}

/// See the module docs.
pub struct TtlMap<K, V> {
    capacity: usize,
    inner: Mutex<HashMap<K, Entry<V>>>,
}

impl<K, V> std::fmt::Debug for TtlMap<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TtlMap")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl<K: Eq + Hash, V> TtlMap<K, V> {
    /// An empty map holding at most `capacity` live entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<K, Entry<V>>> {
        // A panic while holding the lock cannot leave the map logically broken (every
        // operation is a single HashMap call), so poisoning is ignored.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn make_room(map: &mut HashMap<K, Entry<V>>, capacity: usize, now: Timestamp) -> bool {
        if map.len() >= capacity {
            map.retain(|_, e| e.expires > now);
        }
        map.len() < capacity
    }

    /// Inserts or replaces `key`.
    pub fn insert(&self, key: K, value: V, expires: Timestamp, now: Timestamp) -> Result<(), Full> {
        let mut map = self.lock();
        if !map.contains_key(&key) && !Self::make_room(&mut map, self.capacity, now) {
            return Err(Full);
        }
        map.insert(key, Entry { expires, value });
        Ok(())
    }

    /// Inserts or replaces `key`; when the map is full of live entries, the entry
    /// closest to expiry is evicted instead of failing. For state whose loss only
    /// costs a retry (anonymous login ceremonies), never for replay protection.
    pub fn insert_evicting_oldest(&self, key: K, value: V, expires: Timestamp, now: Timestamp)
    where
        K: Clone,
    {
        let mut map = self.lock();
        if !map.contains_key(&key) && !Self::make_room(&mut map, self.capacity, now) {
            let oldest = map
                .iter()
                .min_by_key(|(_, e)| e.expires)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                map.remove(&k);
            }
        }
        map.insert(key, Entry { expires, value });
    }

    /// Inserts `key` unless a live entry exists. Returns whether it was inserted.
    pub fn insert_if_absent(
        &self,
        key: K,
        value: V,
        expires: Timestamp,
        now: Timestamp,
    ) -> Result<bool, Full> {
        let mut map = self.lock();
        if let Some(e) = map.get(&key) {
            if e.expires > now {
                return Ok(false);
            }
            map.insert(key, Entry { expires, value });
            return Ok(true);
        }
        if !Self::make_room(&mut map, self.capacity, now) {
            return Err(Full);
        }
        map.insert(key, Entry { expires, value });
        Ok(true)
    }

    /// Whether a live entry exists for `key`.
    pub fn contains(&self, key: &K, now: Timestamp) -> bool {
        self.lock().get(key).is_some_and(|e| e.expires > now)
    }

    /// Removes and returns a live entry (single use).
    pub fn take(&self, key: &K, now: Timestamp) -> Option<V> {
        let e = self.lock().remove(key)?;
        (e.expires > now).then_some(e.value)
    }

    /// Runs `f` on a live entry. `f` returns `(result, keep)`; with `keep == false` the
    /// entry is removed afterwards.
    pub fn update<R>(
        &self,
        key: &K,
        now: Timestamp,
        f: impl FnOnce(&mut V) -> (R, bool),
    ) -> Option<R> {
        let mut map = self.lock();
        let e = map.get_mut(key)?;
        if e.expires <= now {
            map.remove(key);
            return None;
        }
        let (r, keep) = f(&mut e.value);
        if !keep {
            map.remove(key);
        }
        Some(r)
    }

    /// Runs `f` on the live entry of `key`, creating it with `init` first if absent.
    /// `f` may change the entry's expiry.
    pub fn upsert<R>(
        &self,
        key: K,
        now: Timestamp,
        init: impl FnOnce() -> V,
        f: impl FnOnce(&mut V, &mut Timestamp) -> R,
    ) -> Result<R, Full> {
        Self::upsert_locked(&mut self.lock(), self.capacity, key, now, init, f)
    }

    fn upsert_locked<R>(
        map: &mut HashMap<K, Entry<V>>,
        capacity: usize,
        key: K,
        now: Timestamp,
        init: impl FnOnce() -> V,
        f: impl FnOnce(&mut V, &mut Timestamp) -> R,
    ) -> Result<R, Full> {
        let live = map.get(&key).is_some_and(|e| e.expires > now);
        if !live {
            map.remove(&key);
            if !Self::make_room(map, capacity, now) {
                return Err(Full);
            }
        }
        let e = map.entry(key).or_insert_with(|| Entry {
            expires: now,
            value: init(),
        });
        Ok(f(&mut e.value, &mut e.expires))
    }

    /// Like [`TtlMap::upsert`], but when the map is full of live entries, first evicts
    /// the one entry closest to expiry among those for which `evictable` holds (for
    /// limiter state that carries no penalty); the other entries keep their state.
    /// Eviction and insertion happen under one lock, so concurrent inserts cannot
    /// refill the room made here.
    pub fn upsert_evicting<R>(
        &self,
        key: K,
        now: Timestamp,
        evictable: impl Fn(&V) -> bool,
        init: impl FnOnce() -> V,
        f: impl FnOnce(&mut V, &mut Timestamp) -> R,
    ) -> Result<R, Full>
    where
        K: Clone,
    {
        let mut map = self.lock();
        let live = map.get(&key).is_some_and(|e| e.expires > now);
        if !live && map.len() >= self.capacity {
            map.retain(|_, e| e.expires > now);
            if map.len() >= self.capacity {
                let victim = map
                    .iter()
                    .filter(|(k, e)| **k != key && evictable(&e.value))
                    .min_by_key(|(_, e)| e.expires)
                    .map(|(k, _)| k.clone());
                if let Some(k) = victim {
                    map.remove(&k);
                }
            }
        }
        Self::upsert_locked(&mut map, self.capacity, key, now, init, f)
    }

    /// Removes `key`.
    pub fn remove(&self, key: &K) {
        self.lock().remove(key);
    }

    /// Number of entries (live or not yet swept).
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the map is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ms: i64) -> Timestamp {
        Timestamp::from_unix_ms(ms)
    }

    #[test]
    fn expiry_take_and_capacity() {
        let m = TtlMap::new(2);
        m.insert(1, "a", t(100), t(0)).unwrap();
        m.insert(2, "b", t(50), t(0)).unwrap();
        assert_eq!(
            m.insert(3, "c", t(100), t(10)),
            Err(Full),
            "full of live entries"
        );
        assert_eq!(
            m.insert(3, "c", t(100), t(60)),
            Ok(()),
            "expired entry swept"
        );
        assert_eq!(m.take(&1, t(99)), Some("a"));
        assert_eq!(m.take(&1, t(99)), None, "single use");
        assert_eq!(m.take(&3, t(100)), None, "expired");
    }

    #[test]
    fn insert_evicting_oldest_never_fails() {
        let m = TtlMap::new(2);
        m.insert_evicting_oldest(1, "a", t(100), t(0));
        m.insert_evicting_oldest(2, "b", t(50), t(0));
        m.insert_evicting_oldest(3, "c", t(100), t(10));
        assert_eq!(m.take(&2, t(10)), None, "closest to expiry was evicted");
        assert_eq!(m.take(&1, t(10)), Some("a"));
        assert_eq!(m.take(&3, t(10)), Some("c"));
    }

    #[test]
    fn insert_if_absent_detects_live_duplicates() {
        let m = TtlMap::new(10);
        assert_eq!(m.insert_if_absent("k", (), t(100), t(0)), Ok(true));
        assert_eq!(m.insert_if_absent("k", (), t(100), t(50)), Ok(false));
        assert_eq!(m.insert_if_absent("k", (), t(300), t(100)), Ok(true));
    }

    #[test]
    fn update_and_upsert() {
        let m = TtlMap::new(10);
        let n = m
            .upsert(
                "k",
                t(0),
                || 0u32,
                |v, exp| {
                    *v += 1;
                    *exp = t(100);
                    *v
                },
            )
            .unwrap();
        assert_eq!(n, 1);
        let n = m.upsert(
            "k",
            t(1),
            || 0,
            |v, _| {
                *v += 1;
                *v
            },
        );
        assert_eq!(n, Ok(2));
        assert_eq!(m.update(&"k", t(2), |v| (*v, false)), Some(2));
        assert_eq!(m.update(&"k", t(2), |v| (*v, true)), None);
    }

    #[test]
    fn upsert_evicting_removes_only_one_entry() {
        let m = TtlMap::new(3);
        let set = |k: &'static str, v: bool, exp: i64| {
            m.upsert(k, t(0), || v, |_, e| *e = t(exp)).unwrap();
        };
        set("old", true, 100);
        set("newer", true, 200);
        set("blocked", false, 50);
        m.upsert_evicting("new", t(10), |v| *v, || true, |_, e| *e = t(300))
            .unwrap();
        // Only the evictable entry closest to expiry made room.
        assert!(!m.contains(&"old", t(10)));
        assert!(m.contains(&"newer", t(10)));
        assert!(m.contains(&"blocked", t(10)));
        assert!(m.contains(&"new", t(10)));
        // Nothing evictable left but the newest entries: still one at a time.
        m.upsert_evicting("x", t(10), |v| *v, || false, |_, e| *e = t(400))
            .unwrap();
        assert!(!m.contains(&"newer", t(10)));
        assert!(m.contains(&"new", t(10)));
        // Only non-evictable entries: full.
        assert_eq!(
            m.upsert_evicting("y", t(10), |_| false, || false, |_, _| ()),
            Err(Full)
        );
    }

    #[test]
    fn upsert_evicting_never_fails_while_entries_are_evictable() {
        // Every entry is evictable, so each call can always make room. Eviction and
        // insertion must be atomic: concurrent callers refilling the map between them
        // would make a call fail with `Full`.
        let m = std::sync::Arc::new(TtlMap::new(4));
        let threads: Vec<_> = (0..8u32)
            .map(|th| {
                let m = m.clone();
                std::thread::spawn(move || {
                    (0..5_000u32)
                        .filter(|i| {
                            m.upsert_evicting(
                                th * 1_000_000 + i,
                                t(0),
                                |_| true,
                                || (),
                                |_, exp| *exp = t(1_000),
                            )
                            .is_err()
                        })
                        .count()
                })
            })
            .collect();
        let failures: usize = threads.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(failures, 0);
        assert!(m.len() <= 4);
    }
}
