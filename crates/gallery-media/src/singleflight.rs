//! Single-flight execution: concurrent calls with the same key share one run.
//!
//! The first caller for a key (the leader) runs the operation; callers arriving while
//! it runs wait for its result. Nothing is remembered after completion — the
//! derivative cache is the memory. If the leader's future is dropped midway, waiting
//! callers start over (one of them becomes the new leader).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};

use tokio::sync::watch;

type Slot<V> = watch::Receiver<Option<V>>;

/// Coalesces concurrent operations by key.
#[derive(Debug)]
pub struct SingleFlight<V> {
    flights: Mutex<HashMap<String, Slot<V>>>,
}

impl<V> Default for SingleFlight<V> {
    fn default() -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
        }
    }
}

impl<V: Clone> SingleFlight<V> {
    /// Creates an empty group.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `op` unless a run for `key` is in flight, in which case its result is
    /// returned instead. `op` is called at most once per invocation.
    pub async fn run<F, Fut>(&self, key: &str, op: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        let guard = loop {
            let role = {
                let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
                match flights.get(key) {
                    Some(rx) => Err(rx.clone()),
                    None => {
                        let (tx, rx) = watch::channel(None);
                        flights.insert(key.to_string(), rx);
                        Ok(tx)
                    }
                }
            };
            match role {
                Ok(tx) => {
                    break Guard {
                        group: self,
                        key,
                        tx: Some(tx),
                    };
                }
                Err(mut rx) => {
                    // `Err` = the leader was dropped without a result: start over.
                    if let Ok(v) = rx.wait_for(Option::is_some).await
                        && let Some(v) = v.clone()
                    {
                        return v;
                    }
                }
            }
        };
        let value = op().await;
        guard.finish(value.clone());
        value
    }

    /// Number of keys currently in flight.
    pub fn in_flight(&self) -> usize {
        self.flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn unregister(&self, key: &str) {
        self.flights
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }
}

/// Unregisters the flight when the leader finishes or is dropped; dropping the sender
/// without a value tells followers to retry.
struct Guard<'a, V: Clone> {
    group: &'a SingleFlight<V>,
    key: &'a str,
    tx: Option<watch::Sender<Option<V>>>,
}

impl<V: Clone> Guard<'_, V> {
    fn finish(mut self, value: V) {
        // Publish first: a caller arriving before the key is removed then gets this
        // value instead of starting a duplicate run.
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(value));
        }
        self.group.unregister(self.key);
    }
}

impl<V: Clone> Drop for Guard<'_, V> {
    fn drop(&mut self) {
        if self.tx.take().is_some() {
            self.group.unregister(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn concurrent_calls_share_one_run() {
        let group = Arc::new(SingleFlight::<usize>::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let call = || {
            let (group, runs) = (group.clone(), runs.clone());
            async move {
                group
                    .run("k", || async {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        runs.fetch_add(1, Ordering::SeqCst) + 1
                    })
                    .await
            }
        };
        let (a, b, c) = tokio::join!(call(), call(), call());
        assert_eq!((a, b, c), (1, 1, 1));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(group.in_flight(), 0);
        // Completed flights are forgotten.
        assert_eq!(call().await, 2);
    }

    #[tokio::test]
    async fn dropped_leader_lets_a_follower_take_over() {
        let group = Arc::new(SingleFlight::<u32>::new());
        let leader = {
            let group = group.clone();
            tokio::spawn(async move {
                group
                    .run("k", || async {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        1
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let follower = {
            let group = group.clone();
            tokio::spawn(async move { group.run("k", || async { 2 }).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        assert_eq!(follower.await.ok(), Some(2));
        assert_eq!(group.in_flight(), 0);
    }
}
