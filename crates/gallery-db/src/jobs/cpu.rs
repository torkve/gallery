//! A bounded pool of dedicated threads for CPU-bound work (DESIGN.md §4.1: "CPU-heavy
//! work runs on a bounded pool, never tokio's blocking pool").

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use tokio::sync::{Semaphore, oneshot};

use crate::{Error, Result};

type Task = Box<dyn FnOnce() + Send>;

/// A fixed set of threads running closures. Callers wait asynchronously (FIFO) for a
/// free thread, so at most `threads` tasks are queued or running at once. Cheap to
/// clone; the threads exit when the last clone is dropped.
#[derive(Clone)]
pub struct CpuPool {
    inner: Arc<Inner>,
}

struct Inner {
    tx: crossbeam_channel::Sender<Task>,
    permits: Arc<Semaphore>,
    threads: usize,
}

impl std::fmt::Debug for CpuPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuPool")
            .field("threads", &self.inner.threads)
            .field("busy", &self.busy())
            .finish()
    }
}

impl CpuPool {
    /// Starts `threads` (≥ 1) threads. A thread that cannot be spawned is logged and
    /// left out; with none at all, [`CpuPool::run`] fails with [`Error::Closed`].
    pub fn new(threads: usize) -> CpuPool {
        let (tx, rx) = crossbeam_channel::unbounded::<Task>();
        let mut started = 0;
        for i in 0..threads.max(1) {
            let rx = rx.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("gallery-cpu-{i}"))
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        task();
                    }
                });
            match spawned {
                Ok(_) => started += 1,
                Err(e) => tracing::error!(error = %e, "cannot start CPU pool thread"),
            }
        }
        CpuPool {
            inner: Arc::new(Inner {
                tx,
                permits: Arc::new(Semaphore::new(started)),
                threads: started,
            }),
        }
    }

    /// Runs `f` on a pool thread and returns its result. A panic in `f` is contained
    /// and reported as [`Error::Panicked`]. If the returned future is dropped, `f`
    /// still runs to completion (its result is discarded) once it has started.
    pub async fn run<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if self.inner.threads == 0 {
            return Err(Error::Closed);
        }
        let permit = self
            .inner
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Closed)?;
        let (otx, orx) = oneshot::channel();
        let task: Task = Box::new(move || {
            if otx.is_closed() {
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(f)).map_err(|_| Error::Panicked);
            // The thread is free once the result exists.
            drop(permit);
            let _ = otx.send(result);
        });
        self.inner.tx.send(task).map_err(|_| Error::Closed)?;
        orx.await.map_err(|_| Error::Panicked)?
    }

    /// Number of threads.
    pub fn threads(&self) -> usize {
        self.inner.threads
    }

    /// Tasks queued or running.
    pub fn busy(&self) -> usize {
        self.inner
            .threads
            .saturating_sub(self.inner.permits.available_permits())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_on_pool_threads_and_contains_panics() {
        let pool = CpuPool::new(2);
        let name = pool
            .run(|| std::thread::current().name().map(str::to_owned))
            .await
            .unwrap();
        assert!(name.unwrap().starts_with("gallery-cpu-"));
        let r: Result<()> = pool.run(|| panic!("boom")).await;
        assert!(matches!(r, Err(Error::Panicked)));
        assert_eq!(pool.run(|| 2 + 2).await.unwrap(), 4);
        let results = futures_join(&pool).await;
        assert_eq!(results, (0..8).map(|i| i * i).collect::<Vec<_>>());
        assert_eq!(pool.busy(), 0);
    }

    async fn futures_join(pool: &CpuPool) -> Vec<u64> {
        let mut set = tokio::task::JoinSet::new();
        for i in 0..8u64 {
            let p = pool.clone();
            set.spawn(async move { (i, p.run(move || i * i).await.unwrap()) });
        }
        let mut out = vec![0; 8];
        while let Some(r) = set.join_next().await {
            let (i, v) = r.unwrap();
            out[usize::try_from(i).unwrap()] = v;
        }
        out
    }
}
