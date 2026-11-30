//! The worker loop behind [`JobEngine::run`].
//!
//! One dispatcher task per group of kinds owns that group's worker tasks (a
//! `JoinSet`), so slot accounting needs no locks: a slot frees exactly when a worker
//! task is joined. A dispatcher creates and `enable()`s its notifier future *before*
//! claiming, so an enqueue that commits between an empty claim and the wait is not
//! lost.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use gallery_types::Timestamp;

use super::{
    ClaimedJob, Clock, CpuPool, EngineConfig, ErasedHandler, JobContext, JobEngine, JobError,
    KindConfig, backoff, claim_next, complete, fail, next_due, release, renew_lease,
    requeue_running,
};
use crate::{Db, Error, Result};

/// Lower bound of [`EngineConfig::idle_poll`], so a zero setting cannot spin.
const MIN_IDLE_POLL: Duration = Duration::from_millis(100);

/// Retry delay after the writer refused a claim (e.g. `SQLITE_BUSY` from outside).
const CLAIM_ERROR_DELAY: Duration = Duration::from_secs(1);

struct Shared {
    db: Db,
    owner: String,
    clock: Clock,
    cpu: CpuPool,
}

struct KindSlot {
    kind: &'static str,
    handler: Arc<dyn ErasedHandler>,
    config: KindConfig,
    running: usize,
}

/// Kinds dispatched together under one slot limit.
struct Group {
    kinds: Vec<KindSlot>,
    slots: usize,
}

pub(super) async fn run(
    engine: JobEngine,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<()> {
    let JobEngine {
        db,
        owner,
        clock,
        handlers,
        cpu_heavy,
        config,
    } = engine;
    let _lock = lock_engine(&db)?;

    let now = clock();
    let requeued = db.write(move |tx| requeue_running(tx, true, now)).await?;
    if requeued > 0 {
        tracing::info!(
            requeued,
            "re-queued jobs left running by a previous process"
        );
    }

    let cpu = CpuPool::new(config.cpu_slots.max(1));
    let shared = Arc::new(Shared {
        db: db.clone(),
        owner,
        clock: clock.clone(),
        cpu,
    });

    let mut cpu_group = Group {
        kinds: Vec::new(),
        slots: config.cpu_slots.max(1),
    };
    let mut groups = Vec::new();
    let mut min_lease: Option<Duration> = None;
    for (kind, (handler, kind_config)) in handlers {
        min_lease = Some(min_lease.map_or(kind_config.lease, |m| m.min(kind_config.lease)));
        let slot = KindSlot {
            kind,
            handler,
            config: kind_config,
            running: 0,
        };
        if cpu_heavy.contains(kind) {
            cpu_group.kinds.push(slot);
        } else {
            groups.push(Group {
                slots: kind_config.concurrency.max(1),
                kinds: vec![slot],
            });
        }
    }
    if !cpu_group.kinds.is_empty() {
        groups.push(cpu_group);
    }

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    for group in groups {
        tasks.spawn(dispatch(shared.clone(), group, config, stop_rx.clone()));
    }
    if let Some(min_lease) = min_lease {
        let period = config
            .lease_check
            .min(min_lease / 2)
            .max(Duration::from_millis(10));
        tasks.spawn(sweep_leases(shared.clone(), period, stop_rx.clone()));
    }

    // Dispatchers and the sweeper only end when told to: one that ends earlier
    // (a panic) would silently stop its kinds, so the whole engine stops and reports it.
    tokio::pin!(shutdown);
    let failure = tokio::select! {
        () = &mut shutdown => None,
        Some(r) = tasks.join_next() => Some(match r {
            Err(e) => format!("job dispatcher task failed: {e}"),
            Ok(()) => "job dispatcher task ended unexpectedly".to_owned(),
        }),
    };
    if let Some(f) = &failure {
        tracing::error!(error = %f, "stopping the job engine");
    }
    let _ = stop_tx.send(true);
    while let Some(r) = tasks.join_next().await {
        if let Err(e) = r {
            tracing::error!(error = %e, "job dispatcher task failed");
        }
    }
    match failure {
        None => Ok(()),
        Some(f) => Err(Error::Io(std::io::Error::other(f))),
    }
}

/// Takes the per-database engine lock (`<db>-jobs.lock`).
fn lock_engine(db: &Db) -> Result<std::fs::File> {
    let mut path = db.path().as_os_str().to_owned();
    path.push("-jobs.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "another job engine is running on this database",
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

async fn sweep_leases(shared: Arc<Shared>, period: Duration, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(period) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        let now = (shared.clock)();
        match shared
            .db
            .write(move |tx| requeue_running(tx, false, now))
            .await
        {
            Ok(0) => {}
            Ok(n) => {
                tracing::warn!(jobs = n, "re-queued jobs whose lease expired");
                shared.db.notify_jobs();
            }
            Err(e) => tracing::warn!(error = %e, "expired-lease sweep failed"),
        }
    }
}

/// What a dispatcher remembers about a running worker.
struct InFlight {
    kind: usize,
    job: ClaimedJob,
}

async fn dispatch(
    shared: Arc<Shared>,
    mut group: Group,
    config: EngineConfig,
    mut stop: watch::Receiver<bool>,
) {
    let mut workers: JoinSet<()> = JoinSet::new();
    let mut in_flight: HashMap<tokio::task::Id, InFlight> = HashMap::new();
    loop {
        let notified = shared.db.jobs_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if *stop.borrow() {
            break;
        }

        let total: usize = group.kinds.iter().map(|k| k.running).sum();
        let eligible: Vec<usize> = if total < group.slots {
            (0..group.kinds.len())
                .filter(|&i| group.kinds[i].running < group.kinds[i].config.concurrency.max(1))
                .collect()
        } else {
            Vec::new()
        };

        let mut wait = config.idle_poll.max(MIN_IDLE_POLL);
        if !eligible.is_empty() {
            let kinds: Vec<(&'static str, Duration)> = eligible
                .iter()
                .map(|&i| (group.kinds[i].kind, group.kinds[i].config.lease))
                .collect();
            let owner = shared.owner.clone();
            let now = (shared.clock)();
            let claimed = shared
                .db
                .write(
                    move |tx| -> Result<(Option<ClaimedJob>, Option<Timestamp>)> {
                        let names: Vec<&str> = kinds.iter().map(|(k, _)| *k).collect();
                        match claim_next(tx, &kinds, &owner, now)? {
                            Some(job) => Ok((Some(job), None)),
                            None => Ok((None, next_due(tx, &names)?)),
                        }
                    },
                )
                .await;
            match claimed {
                Ok((Some(job), _)) => {
                    let Some(i) = group.kinds.iter().position(|k| k.kind == job.kind) else {
                        tracing::error!(kind = %job.kind, "claimed a job of an unknown kind");
                        continue;
                    };
                    let slot = &mut group.kinds[i];
                    slot.running += 1;
                    let handle = workers.spawn(work(
                        shared.clone(),
                        slot.handler.clone(),
                        slot.config,
                        job.clone(),
                    ));
                    in_flight.insert(handle.id(), InFlight { kind: i, job });
                    // Look for more work right away.
                    continue;
                }
                Ok((None, due)) => {
                    if let Some(due) = due {
                        let now = (shared.clock)();
                        let ms = due.as_unix_ms().saturating_sub(now.as_unix_ms()).max(0);
                        let until_due = Duration::from_millis(u64::try_from(ms).unwrap_or(0));
                        // At least 1 ms: a job due "now" that another dispatcher took
                        // must not turn this loop into a spin.
                        wait = wait.min(until_due.max(Duration::from_millis(1)));
                    }
                }
                Err(Error::Closed) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "claiming a job failed");
                    wait = wait.min(CLAIM_ERROR_DELAY);
                }
            }
        }

        tokio::select! {
            _ = &mut notified => {}
            Some(joined) = workers.join_next_with_id(), if !workers.is_empty() => {
                finish(&mut group, &mut in_flight, joined);
            }
            _ = tokio::time::sleep(wait) => {}
            _ = stop.wait_for(|s| *s) => {}
        }
    }

    drain(
        &shared,
        &mut group,
        workers,
        in_flight,
        config.shutdown_grace,
    )
    .await;
}

fn finish(
    group: &mut Group,
    in_flight: &mut HashMap<tokio::task::Id, InFlight>,
    joined: std::result::Result<(tokio::task::Id, ()), tokio::task::JoinError>,
) {
    let id = match joined {
        Ok((id, ())) => id,
        Err(e) => {
            if e.is_panic() {
                tracing::error!("job worker task panicked");
            }
            e.id()
        }
    };
    if let Some(f) = in_flight.remove(&id)
        && let Some(slot) = group.kinds.get_mut(f.kind)
    {
        slot.running = slot.running.saturating_sub(1);
    }
}

/// Graceful shutdown of one group: wait up to `grace`, then abort the rest and give
/// their leases back.
async fn drain(
    shared: &Shared,
    group: &mut Group,
    mut workers: JoinSet<()>,
    mut in_flight: HashMap<tokio::task::Id, InFlight>,
    grace: Duration,
) {
    let deadline = tokio::time::sleep(grace);
    tokio::pin!(deadline);
    while !workers.is_empty() {
        tokio::select! {
            Some(joined) = workers.join_next_with_id() => finish(group, &mut in_flight, joined),
            _ = &mut deadline => break,
        }
    }
    if workers.is_empty() {
        return;
    }
    workers.abort_all();
    while let Some(joined) = workers.join_next_with_id().await {
        // Workers that completed during the abort are simply removed.
        if let Ok((id, ())) = joined {
            in_flight.remove(&id);
        }
    }
    for f in in_flight.into_values() {
        let now = (shared.clock)();
        let job = f.job;
        let (id, kind) = (job.id, job.kind.clone());
        match shared.db.write(move |tx| release(tx, &job, now)).await {
            Ok(()) => tracing::info!(id = id.0, %kind, "released job lease on shutdown"),
            Err(Error::LeaseLost) => {}
            Err(e) => tracing::warn!(id = id.0, %kind, error = %e, "cannot release job lease"),
        }
    }
}

/// Aborts the task when dropped (a dropped `JoinHandle` would only detach it).
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Outcome {
    Finished(Result<(), JobError>),
    Panicked,
    /// The lease was lost (or the database closed) while running: nothing to record.
    Abandoned,
}

/// Runs one claimed job: the handler in its own task, lease renewal alongside, then
/// the outcome is recorded.
async fn work(
    shared: Arc<Shared>,
    handler: Arc<dyn ErasedHandler>,
    config: KindConfig,
    job: ClaimedJob,
) {
    let ctx = JobContext::new(shared.db.clone(), job.clone(), shared.clock.clone())
        .with_cpu_pool(shared.cpu.clone());
    let payload = job.payload.clone();
    let handler_ctx = ctx.clone();
    let mut task = AbortOnDrop(tokio::spawn(async move {
        handler.dispatch(handler_ctx, payload).await
    }));

    let renew_every = (config.lease / 3).max(Duration::from_millis(10));
    let mut renew =
        tokio::time::interval_at(tokio::time::Instant::now() + renew_every, renew_every);
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut lease = job.clone();
    let outcome = loop {
        tokio::select! {
            joined = &mut task.0 => {
                break match joined {
                    Ok(result) => Outcome::Finished(result),
                    Err(e) if e.is_panic() => Outcome::Panicked,
                    Err(_) => Outcome::Abandoned,
                };
            }
            _ = renew.tick() => {
                let now = (shared.clock)();
                let until = now.saturating_add(config.lease);
                let mut current = lease.clone();
                match shared
                    .db
                    .write(move |tx| renew_lease(tx, &mut current, until, now).map(|()| current))
                    .await
                {
                    Ok(renewed) => lease = renewed,
                    Err(Error::LeaseLost) => {
                        tracing::warn!(id = job.id.0, kind = %job.kind, "job lease lost; abandoning the attempt");
                        break Outcome::Abandoned;
                    }
                    Err(Error::Closed) => break Outcome::Abandoned,
                    Err(e) => tracing::warn!(id = job.id.0, error = %e, "cannot renew job lease"),
                }
            }
        }
    };
    // Dropping the guard aborts the handler if it is still running.
    drop(task);
    record(&shared, &ctx, &job, &config, outcome).await;
}

async fn record(
    shared: &Shared,
    ctx: &JobContext,
    job: &ClaimedJob,
    config: &KindConfig,
    outcome: Outcome,
) {
    let retry_at = |after: Option<Duration>| {
        let delay =
            after.unwrap_or_else(|| backoff(job.attempt, config.backoff_base, config.backoff_max));
        (shared.clock)().saturating_add(delay)
    };
    let failure: Option<(String, Option<Timestamp>)> = match outcome {
        Outcome::Abandoned => return,
        Outcome::Finished(Ok(())) => {
            if ctx.is_completed() {
                return;
            }
            let job = job.clone();
            let now = (shared.clock)();
            match shared.db.write(move |tx| complete(tx, &job, now)).await {
                Ok(()) | Err(Error::Closed) => {}
                Err(Error::LeaseLost) => {
                    tracing::warn!(id = ctx.job().id.0, "job finished after its lease was lost");
                }
                Err(e) => tracing::error!(id = ctx.job().id.0, error = %e, "cannot complete job"),
            }
            return;
        }
        Outcome::Finished(Err(_)) if ctx.is_completed() => {
            tracing::warn!(
                id = job.id.0,
                "job returned an error after completing; ignored"
            );
            return;
        }
        Outcome::Finished(Err(JobError::Db(Error::LeaseLost | Error::Closed))) => return,
        Outcome::Finished(Err(JobError::Retry { message, after })) => {
            Some((message, Some(retry_at(after))))
        }
        Outcome::Finished(Err(JobError::Db(e))) => Some((e.to_string(), Some(retry_at(None)))),
        Outcome::Finished(Err(JobError::Fatal(message))) => Some((message, None)),
        Outcome::Panicked => Some(("handler panicked".to_owned(), Some(retry_at(None)))),
    };
    let Some((message, retry)) = failure else {
        return;
    };
    let claimed = job.clone();
    let now = (shared.clock)();
    let msg = message.clone();
    match shared
        .db
        .write(move |tx| fail(tx, &claimed, &msg, retry, now))
        .await
    {
        Ok(state) => tracing::warn!(
            id = job.id.0,
            kind = %job.kind,
            // What the job was about (for per-media jobs: `media:<id>`), so a failure
            // can be traced to its item without looking the job up.
            key = %job.key,
            attempt = job.attempt,
            ?state,
            error = %message,
            "job attempt failed"
        ),
        Err(Error::LeaseLost | Error::Closed) => {}
        Err(e) => tracing::error!(id = job.id.0, error = %e, "cannot record job failure"),
    }
}
