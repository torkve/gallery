//! Job engine behaviour on a real file database: wake-ups, priorities, bounded
//! concurrency, retries, crash recovery, lease loss and graceful shutdown.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};

use common::{ManualClock, effects, eventually, open, system_clock, t0};
use gallery_db::jobs::{
    self, Clock, EngineConfig, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob,
    priority,
};
use gallery_db::{Db, Error};
use gallery_types::Timestamp;
use gallery_types::api::admin::JobState;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Payload {
    key: String,
}

/// Records one `effects` row through `complete_with` and tracks concurrency.
#[derive(Clone, Default)]
struct Probe {
    running: Arc<AtomicUsize>,
    max_running: Arc<AtomicUsize>,
    hold: Duration,
}

impl Probe {
    async fn run(&self, ctx: JobContext, key: String) -> Result<(), JobError> {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_running.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(self.hold).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        ctx.complete_with(move |tx| -> Result<(), Error> {
            tx.execute("INSERT INTO effects (key) VALUES (?1)", [key])?;
            Ok(())
        })
        .await?;
        Ok(())
    }
}

struct Plain(Probe);

impl JobHandler for Plain {
    const KIND: &'static str = "plain";
    type Payload = Payload;

    async fn run(&self, ctx: JobContext, p: Payload) -> Result<(), JobError> {
        self.0.run(ctx, p.key).await
    }
}

struct HeavyA(Probe);
struct HeavyB(Probe);

impl JobHandler for HeavyA {
    const KIND: &'static str = "heavy_a";
    type Payload = Payload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, p: Payload) -> Result<(), JobError> {
        // CPU section on the engine's pool.
        let sum = ctx.cpu().run(|| (0..10_000u64).sum::<u64>()).await?;
        assert_eq!(sum, 49_995_000);
        self.0.run(ctx, p.key).await
    }
}

impl JobHandler for HeavyB {
    const KIND: &'static str = "heavy_b";
    type Payload = Payload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, p: Payload) -> Result<(), JobError> {
        self.0.run(ctx, p.key).await
    }
}

/// Fails according to the key: `retry`, `fatal`, `panic`, `db`.
struct Flaky;

impl JobHandler for Flaky {
    const KIND: &'static str = "flaky";
    type Payload = Payload;

    async fn run(&self, _ctx: JobContext, p: Payload) -> Result<(), JobError> {
        match p.key.as_str() {
            "retry" => Err(JobError::Retry {
                message: "try again".into(),
                after: None,
            }),
            "fatal" => Err(JobError::Fatal("broken input".into())),
            "panic" => panic!("handler bug"),
            "db" => Err(JobError::Db(Error::Interrupted)),
            _ => Ok(()),
        }
    }
}

/// Blocks until released, then records its effect.
struct Gate {
    started: Arc<Notify>,
    release: Arc<Notify>,
    finished: Arc<AtomicBool>,
}

impl JobHandler for Gate {
    const KIND: &'static str = "gate";
    type Payload = Payload;

    async fn run(&self, ctx: JobContext, p: Payload) -> Result<(), JobError> {
        self.started.notify_one();
        self.release.notified().await;
        let key = p.key;
        let r = ctx
            .complete_with(move |tx| -> Result<(), Error> {
                tx.execute("INSERT INTO effects (key) VALUES (?1)", [key])?;
                Ok(())
            })
            .await;
        self.finished.store(true, Ordering::SeqCst);
        r?;
        Ok(())
    }
}

fn job<H: JobHandler<Payload = Payload>>(key: &str) -> NewJob {
    NewJob::new::<H>(key, &Payload { key: key.into() }).unwrap()
}

fn kind(concurrency: usize) -> KindConfig {
    KindConfig {
        concurrency,
        lease: Duration::from_secs(60),
        backoff_base: Duration::from_millis(20),
        backoff_max: Duration::from_millis(100),
    }
}

fn quiet_config() -> EngineConfig {
    EngineConfig {
        cpu_slots: 1,
        // Long enough that only `Notify` and due times can wake the dispatchers.
        idle_poll: Duration::from_secs(3600),
        lease_check: Duration::from_secs(3600),
        shutdown_grace: Duration::from_secs(5),
    }
}

struct Running {
    stop: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<gallery_db::Result<()>>,
}

impl Running {
    async fn stop(mut self) -> gallery_db::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        tokio::time::timeout(Duration::from_secs(20), self.handle)
            .await
            .expect("engine stops")
            .unwrap()
    }
}

fn start(engine: JobEngine) -> Running {
    let (stop, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(engine.run(async move {
        let _ = rx.await;
    }));
    Running {
        stop: Some(stop),
        handle,
    }
}

async fn state(db: &Db, kind: &str, key: &str) -> Option<JobState> {
    let (kind, key) = (kind.to_owned(), key.to_owned());
    db.read(move |tx| jobs::job_state(tx, &kind, &key))
        .await
        .unwrap()
}

async fn attempts(db: &Db, kind: &str, key: &str) -> i64 {
    let (kind, key) = (kind.to_owned(), key.to_owned());
    db.read(move |tx| -> Result<i64, Error> {
        Ok(tx.query_row(
            "SELECT attempts FROM jobs WHERE kind = ?1 AND key = ?2",
            [kind, key],
            |r| r.get(0),
        )?)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notify_wakes_workers_and_concurrency_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let probe = Probe {
        hold: Duration::from_millis(30),
        ..Probe::default()
    };
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(quiet_config());
    engine.register(Plain(probe.clone()), kind(3));
    let running = start(engine);
    // Let the dispatcher go idle first: only the notification can wake it now.
    tokio::time::sleep(Duration::from_millis(100)).await;
    for i in 0..12 {
        db.enqueue(job::<Plain>(&format!("k{i}")), Timestamp::now())
            .await
            .unwrap();
    }
    eventually(Duration::from_secs(10), || async {
        let s = db.stats().await.unwrap();
        s.jobs.iter().any(|k| k.kind == "plain" && k.done == 12)
    })
    .await;
    for i in 0..12 {
        assert_eq!(effects(&db, &format!("k{i}")).await, 1);
    }
    let max = probe.max_running.load(Ordering::SeqCst);
    assert!((2..=3).contains(&max), "max concurrent = {max}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delayed_job_runs_when_due_without_polling() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(quiet_config());
    engine.register(Plain(Probe::default()), kind(1));
    let running = start(engine);
    let now = Timestamp::now();
    db.enqueue(
        job::<Plain>("later").with_run_after(now.saturating_add(Duration::from_millis(300))),
        now,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(state(&db, "plain", "later").await, Some(JobState::Queued));
    eventually(Duration::from_secs(5), || async {
        state(&db, "plain", "later").await == Some(JobState::Done)
    })
    .await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cpu_heavy_kinds_share_slots_and_respect_priority() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let probe = Probe {
        hold: Duration::from_millis(10),
        ..Probe::default()
    };
    let now = Timestamp::now();
    for i in 0..6 {
        db.enqueue(
            job::<HeavyA>(&format!("a{i}")).with_priority(priority::BACKFILL),
            now,
        )
        .await
        .unwrap();
    }
    db.enqueue(job::<HeavyB>("b").with_priority(priority::INTERACTIVE), now)
        .await
        .unwrap();
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(quiet_config());
    // Per-kind limits above the shared CPU slot count (1).
    engine.register(HeavyA(probe.clone()), kind(4));
    engine.register(HeavyB(probe.clone()), kind(4));
    let running = start(engine);
    eventually(Duration::from_secs(10), || async {
        db.stats()
            .await
            .unwrap()
            .jobs
            .iter()
            .map(|k| k.done)
            .sum::<u64>()
            == 7
    })
    .await;
    let order: Vec<String> = db
        .read(|tx| -> Result<Vec<String>, Error> {
            let mut stmt = tx.prepare("SELECT key FROM effects ORDER BY seq")?;
            let keys = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(keys)
        })
        .await
        .unwrap();
    assert_eq!(order.first().map(String::as_str), Some("b"), "{order:?}");
    assert_eq!(probe.max_running.load(Ordering::SeqCst), 1);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_retry_with_backoff_then_fail() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let now = Timestamp::now();
    for key in ["retry", "fatal", "panic", "db", "ok"] {
        db.enqueue(job::<Flaky>(key).with_max_attempts(3), now)
            .await
            .unwrap();
    }
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(quiet_config());
    engine.register(Flaky, kind(2));
    let running = start(engine);
    eventually(Duration::from_secs(10), || async {
        let s = db.stats().await.unwrap();
        s.jobs
            .iter()
            .any(|k| k.kind == "flaky" && k.failed == 4 && k.done == 1)
    })
    .await;
    assert_eq!(attempts(&db, "flaky", "retry").await, 3);
    assert_eq!(attempts(&db, "flaky", "panic").await, 3);
    assert_eq!(attempts(&db, "flaky", "db").await, 3);
    assert_eq!(
        attempts(&db, "flaky", "fatal").await,
        1,
        "fatal is not retried"
    );
    let error: Option<String> = db
        .read(|tx| -> Result<Option<String>, Error> {
            Ok(
                tx.query_row("SELECT error FROM jobs WHERE key = 'panic'", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(error.as_deref(), Some("handler panicked"));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_recovery_requeues_jobs_left_running() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let now = Timestamp::now();
    db.enqueue(job::<Plain>("orphan"), now).await.unwrap();
    // A previous process claimed the job and died without completing it.
    let claimed = db
        .write(move |tx| jobs::claim(tx, "plain", "dead-process", Duration::from_secs(3600), now))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.attempt, 1);
    assert_eq!(state(&db, "plain", "orphan").await, Some(JobState::Running));

    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(quiet_config());
    engine.register(Plain(Probe::default()), kind(1));
    let running = start(engine);
    eventually(Duration::from_secs(5), || async {
        state(&db, "plain", "orphan").await == Some(JobState::Done)
    })
    .await;
    assert_eq!(effects(&db, "orphan").await, 1);
    // A claim made before the engine started cannot complete the job.
    let stale = db
        .write(move |tx| jobs::complete(tx, &claimed, Timestamp::now()))
        .await;
    assert!(matches!(stale, Err(Error::LeaseLost)));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn effects_are_exactly_once_when_a_lease_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let clock = ManualClock::new(t0());
    let gate = Gate {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        finished: Arc::new(AtomicBool::new(false)),
    };
    let (started, release, finished) = (
        gate.started.clone(),
        gate.release.clone(),
        gate.finished.clone(),
    );
    db.enqueue(job::<Gate>("once"), t0()).await.unwrap();
    let mut engine = JobEngine::new(db.clone(), "w1", clock.clock()).with_config(EngineConfig {
        lease_check: Duration::from_millis(20),
        ..quiet_config()
    });
    engine.register(gate, kind(1));
    let running = start(engine);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("first attempt starts");

    // The lease expires (the clock jumps past it); the sweep re-queues the job and a
    // second worker completes it with its effect.
    clock.advance(Duration::from_secs(61));
    eventually(Duration::from_secs(5), || async {
        state(&db, "gate", "once").await == Some(JobState::Queued)
    })
    .await;
    let clk: Clock = clock.clock();
    let other = db
        .write({
            let now = clk();
            move |tx| jobs::claim(tx, "gate", "w2", Duration::from_secs(60), now)
        })
        .await
        .unwrap()
        .unwrap();
    JobContext::new(db.clone(), other, clk)
        .complete_with(|tx| -> Result<(), Error> {
            tx.execute("INSERT INTO effects (key) VALUES ('once')", [])?;
            Ok(())
        })
        .await
        .unwrap();

    // The first attempt now tries to complete: its effects must roll back.
    release.notify_one();
    eventually(Duration::from_secs(5), || async {
        finished.load(Ordering::SeqCst)
    })
    .await;
    assert_eq!(effects(&db, "once").await, 1);
    assert_eq!(state(&db, "gate", "once").await, Some(JobState::Done));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_job_keeps_its_lease_by_renewal() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let probe = Probe {
        hold: Duration::from_millis(1500),
        ..Probe::default()
    };
    db.enqueue(job::<Plain>("long"), Timestamp::now())
        .await
        .unwrap();
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(EngineConfig {
        lease_check: Duration::from_millis(50),
        ..quiet_config()
    });
    engine.register(
        Plain(probe),
        KindConfig {
            lease: Duration::from_millis(900),
            ..kind(1)
        },
    );
    let running = start(engine);
    eventually(Duration::from_secs(5), || async {
        state(&db, "plain", "long").await == Some(JobState::Done)
    })
    .await;
    assert_eq!(attempts(&db, "plain", "long").await, 1, "never re-queued");
    assert_eq!(effects(&db, "long").await, 1);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graceful_shutdown_finishes_or_releases() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let gate = Gate {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        finished: Arc::new(AtomicBool::new(false)),
    };
    let started = gate.started.clone();
    let probe = Probe {
        hold: Duration::from_millis(200),
        ..Probe::default()
    };
    let now = Timestamp::now();
    db.enqueue(job::<Gate>("stuck"), now).await.unwrap();
    db.enqueue(job::<Plain>("quick"), now).await.unwrap();
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(EngineConfig {
        shutdown_grace: Duration::from_millis(600),
        ..quiet_config()
    });
    engine.register(gate, kind(1));
    engine.register(Plain(probe.clone()), kind(1));
    let running = start(engine);
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    eventually(Duration::from_secs(5), || async {
        probe.running.load(Ordering::SeqCst) == 1
    })
    .await;
    running.stop().await.unwrap();
    // Finished within the grace period.
    assert_eq!(state(&db, "plain", "quick").await, Some(JobState::Done));
    // Aborted after the grace period: queued again, the attempt not counted.
    assert_eq!(state(&db, "gate", "stuck").await, Some(JobState::Queued));
    assert_eq!(attempts(&db, "gate", "stuck").await, 0);
    assert_eq!(effects(&db, "stuck").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_engine_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let mut first = JobEngine::new(db.clone(), "w1", system_clock()).with_config(quiet_config());
    first.register(Plain(Probe::default()), kind(1));
    let running = start(first);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut second = JobEngine::new(db.clone(), "w2", system_clock()).with_config(quiet_config());
    second.register(Plain(Probe::default()), kind(1));
    let r = tokio::time::timeout(Duration::from_secs(5), second.run(std::future::pending()))
        .await
        .expect("second engine returns at once");
    assert!(matches!(r, Err(Error::Io(_))), "{r:?}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_dispatcher_stops_the_engine_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    // The clock works for start-up, then panics inside the dispatcher.
    let calls = Arc::new(AtomicUsize::new(0));
    let clock: Clock = Arc::new(move || {
        assert!(calls.fetch_add(1, Ordering::SeqCst) == 0, "clock failure");
        t0()
    });
    let mut engine = JobEngine::new(db.clone(), "w", clock).with_config(quiet_config());
    engine.register(Plain(Probe::default()), kind(1));
    let r = tokio::time::timeout(Duration::from_secs(10), engine.run(std::future::pending()))
        .await
        .expect("the engine returns without being shut down");
    assert!(
        matches!(&r, Err(Error::Io(e)) if e.to_string().contains("dispatcher")),
        "{r:?}"
    );
}
