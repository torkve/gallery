//! Property test of the job queue state machine: random sequences of enqueue, claim,
//! complete, fail, release, lease renewal, clock jumps, lease sweeps and restarts
//! against a real (in-memory) database. After every step the rows are checked against
//! the documented transitions and the global invariants; at the end every job must
//! drain to a final state.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use proptest::prelude::*;

use gallery_db::jobs::{self, ClaimedJob, NewJob};
use gallery_db::rusqlite::Connection;
use gallery_db::{CORE_MIGRATIONS, Error, migrate};
use gallery_types::api::admin::JobState;
use gallery_types::{JobId, Timestamp};

const KINDS: [&str; 2] = ["a", "b"];

#[derive(Debug, Clone)]
enum Op {
    Enqueue {
        kind: usize,
        key: u8,
        priority: i8,
        delay: u8,
        max_attempts: u8,
    },
    /// `which`: 0 = kind a, 1 = kind b, 2 = best of both (`claim_next`).
    Claim {
        which: u8,
        owner: u8,
        lease: u8,
    },
    Complete(usize),
    Fail {
        claim: usize,
        retry: Option<u8>,
    },
    Release(usize),
    Renew {
        claim: usize,
        extend: u8,
    },
    Advance(u8),
    Sweep,
    Restart,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..2usize, 0..4u8, -2..3i8, 0..20u8, 1..4u8).prop_map(
            |(kind, key, priority, delay, max_attempts)| Op::Enqueue {
                kind,
                key,
                priority,
                delay,
                max_attempts
            }
        ),
        4 => (0..3u8, 0..2u8, 1..30u8).prop_map(|(which, owner, lease)| Op::Claim {
            which,
            owner,
            lease
        }),
        3 => any::<usize>().prop_map(Op::Complete),
        2 => (any::<usize>(), proptest::option::of(0..20u8))
            .prop_map(|(claim, retry)| Op::Fail { claim, retry }),
        1 => any::<usize>().prop_map(Op::Release),
        1 => (any::<usize>(), 0..60u8).prop_map(|(claim, extend)| Op::Renew { claim, extend }),
        2 => (0..40u8).prop_map(Op::Advance),
        1 => Just(Op::Sweep),
        1 => Just(Op::Restart),
    ]
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: JobId,
    kind: String,
    key: String,
    state: JobState,
    priority: i32,
    attempts: u32,
    max_attempts: u32,
    claim_seq: i64,
    run_after: Timestamp,
    lease_owner: Option<String>,
    lease_until: Option<Timestamp>,
    rerun: bool,
    finished: bool,
}

fn rows(conn: &Connection) -> BTreeMap<JobId, Row> {
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, key, state, priority, attempts, max_attempts, claim_seq,
                    run_after, lease_owner, lease_until, rerun, finished_at IS NOT NULL
               FROM jobs",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok(Row {
            id: r.get(0)?,
            kind: r.get(1)?,
            key: r.get(2)?,
            state: r.get(3)?,
            priority: r.get(4)?,
            attempts: r.get(5)?,
            max_attempts: r.get(6)?,
            claim_seq: r.get(7)?,
            run_after: r.get(8)?,
            lease_owner: r.get(9)?,
            lease_until: r.get(10)?,
            rerun: r.get(11)?,
            finished: r.get(12)?,
        })
    })
    .unwrap()
    .map(|r| r.unwrap())
    .map(|r| (r.id, r))
    .collect()
}

/// Whether `claim` holds the row's current, unexpired lease.
fn live(rows: &BTreeMap<JobId, Row>, claim: &ClaimedJob, now: Timestamp) -> bool {
    rows.get(&claim.id).is_some_and(|r| {
        r.state == JobState::Running
            && r.lease_owner.as_deref() == Some(claim.lease_owner.as_str())
            && r.claim_seq == claim.claim_seq
            && r.lease_until.is_some_and(|l| l > now)
    })
}

fn check_invariants(rows: &BTreeMap<JobId, Row>, seqs: &mut BTreeMap<JobId, i64>) {
    for r in rows.values() {
        assert!(r.attempts <= r.max_attempts, "{r:?}");
        if r.state == JobState::Queued {
            assert!(
                r.attempts < r.max_attempts,
                "queued without attempts left: {r:?}"
            );
        }
        let running = r.state == JobState::Running;
        assert_eq!(running, r.lease_owner.is_some(), "{r:?}");
        assert_eq!(running, r.lease_until.is_some(), "{r:?}");
        assert!(running || !r.rerun, "rerun outside running: {r:?}");
        assert_eq!(
            r.finished,
            matches!(r.state, JobState::Done | JobState::Failed),
            "{r:?}"
        );
        let seq = seqs.entry(r.id).or_insert(r.claim_seq);
        assert!(r.claim_seq >= *seq, "claim_seq went backwards: {r:?}");
        *seq = r.claim_seq;
    }
}

struct World {
    conn: Connection,
    now: Timestamp,
    claims: Vec<ClaimedJob>,
    seqs: BTreeMap<JobId, i64>,
    enqueued: BTreeSet<(String, String)>,
}

impl World {
    fn new() -> World {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &[CORE_MIGRATIONS], Timestamp::from_unix_secs(1)).unwrap();
        World {
            conn,
            now: Timestamp::from_unix_secs(1_000),
            claims: Vec::new(),
            seqs: BTreeMap::new(),
            enqueued: BTreeSet::new(),
        }
    }

    fn secs(&self, s: u8) -> Timestamp {
        self.now.saturating_add(Duration::from_secs(u64::from(s)))
    }

    fn pick(&self, i: usize) -> Option<usize> {
        (!self.claims.is_empty()).then(|| i % self.claims.len())
    }

    fn apply(&mut self, op: &Op) {
        let before = rows(&self.conn);
        let now = self.now;
        match *op {
            Op::Enqueue {
                kind,
                key,
                priority,
                delay,
                max_attempts,
            } => {
                let (kind, key) = (KINDS[kind].to_owned(), format!("k{key}"));
                let job = NewJob {
                    kind: kind.clone(),
                    key: key.clone(),
                    payload: serde_json::json!({}),
                    priority: i32::from(priority),
                    run_after: Some(self.secs(delay)),
                    max_attempts: u32::from(max_attempts),
                };
                let id = jobs::enqueue(&self.conn, &job, now).unwrap();
                self.enqueued.insert((kind.clone(), key.clone()));
                let after = rows(&self.conn);
                let row = &after[&id];
                assert_eq!((row.kind.as_str(), row.key.as_str()), (&*kind, &*key));
                match before.values().find(|r| r.kind == kind && r.key == key) {
                    Some(old) => {
                        assert_eq!(old.id, id, "enqueue never duplicates (kind, key)");
                        if old.state == JobState::Running {
                            assert_eq!(row.state, JobState::Running);
                            assert!(row.rerun, "re-enqueue while running sets rerun");
                            assert_eq!(row.claim_seq, old.claim_seq);
                            if old.rerun {
                                assert_eq!(row.priority, old.priority.max(job.priority));
                                assert_eq!(
                                    row.run_after,
                                    old.run_after.min(self.secs(delay)),
                                    "a pending rerun is never postponed"
                                );
                            } else {
                                assert_eq!(row.run_after, self.secs(delay));
                            }
                        } else {
                            assert_eq!(row.state, JobState::Queued);
                        }
                        if old.state == JobState::Queued {
                            assert_eq!(row.priority, old.priority.max(job.priority));
                            assert_eq!(row.run_after, old.run_after.min(self.secs(delay)));
                            assert_eq!(row.attempts, old.attempts);
                        }
                        if matches!(old.state, JobState::Done | JobState::Failed) {
                            assert_eq!(row.attempts, 0, "re-armed with a fresh budget");
                        }
                    }
                    None => {
                        assert_eq!(row.state, JobState::Queued);
                        assert_eq!(row.attempts, 0);
                    }
                }
            }
            Op::Claim {
                which,
                owner,
                lease,
            } => {
                let owner = format!("w{owner}");
                let lease = Duration::from_secs(u64::from(lease));
                let kinds: Vec<&str> = match which {
                    0 => vec![KINDS[0]],
                    1 => vec![KINDS[1]],
                    _ => KINDS.to_vec(),
                };
                let expected = before
                    .values()
                    .filter(|r| {
                        r.state == JobState::Queued
                            && kinds.contains(&r.kind.as_str())
                            && r.run_after <= now
                    })
                    .min_by_key(|r| (std::cmp::Reverse(r.priority), r.run_after, r.id))
                    .map(|r| r.id);
                let claimed = if kinds.len() == 1 {
                    jobs::claim(&self.conn, kinds[0], &owner, lease, now).unwrap()
                } else {
                    let with_lease: Vec<(&str, Duration)> =
                        kinds.iter().map(|k| (*k, lease)).collect();
                    jobs::claim_next(&self.conn, &with_lease, &owner, now).unwrap()
                };
                assert_eq!(claimed.as_ref().map(|c| c.id), expected, "claim order");
                if let Some(c) = claimed {
                    let (old, new) = (&before[&c.id], &rows(&self.conn)[&c.id]);
                    assert_eq!(new.state, JobState::Running);
                    assert_eq!(new.attempts, old.attempts + 1);
                    assert_eq!(c.attempt, new.attempts);
                    assert_eq!(new.claim_seq, old.claim_seq + 1);
                    assert_eq!(new.lease_until, Some(now.saturating_add(lease)));
                    assert!(!new.rerun);
                    self.claims.push(c);
                }
            }
            Op::Complete(i) => {
                let Some(i) = self.pick(i) else { return };
                let claim = self.claims[i].clone();
                let ok = live(&before, &claim, now);
                let r = jobs::complete(&self.conn, &claim, now);
                self.check_guarded(&before, &claim, ok, r);
                if ok {
                    let (old, new) = (&before[&claim.id], &rows(&self.conn)[&claim.id]);
                    if old.rerun {
                        assert_eq!((new.state, new.attempts), (JobState::Queued, 0));
                    } else {
                        assert_eq!(new.state, JobState::Done);
                    }
                }
            }
            Op::Fail { claim: i, retry } => {
                let Some(i) = self.pick(i) else { return };
                let claim = self.claims[i].clone();
                let ok = live(&before, &claim, now);
                let retry_at = retry.map(|s| self.secs(s));
                let r = jobs::fail(&self.conn, &claim, "boom", retry_at, now);
                let state = r.as_ref().ok().copied();
                self.check_guarded(&before, &claim, ok, r.map(drop));
                if ok {
                    let (old, new) = (&before[&claim.id], &rows(&self.conn)[&claim.id]);
                    assert_eq!(state, Some(new.state));
                    if old.rerun {
                        assert_eq!((new.state, new.attempts), (JobState::Queued, 0));
                    } else if let Some(at) = retry_at.filter(|_| old.attempts < old.max_attempts) {
                        assert_eq!((new.state, new.run_after), (JobState::Queued, at));
                    } else {
                        assert_eq!(new.state, JobState::Failed);
                    }
                }
            }
            Op::Release(i) => {
                let Some(i) = self.pick(i) else { return };
                let claim = self.claims[i].clone();
                let ok = live(&before, &claim, now);
                let r = jobs::release(&self.conn, &claim, now);
                self.check_guarded(&before, &claim, ok, r);
                if ok {
                    let (old, new) = (&before[&claim.id], &rows(&self.conn)[&claim.id]);
                    assert_eq!(new.state, JobState::Queued);
                    let attempts = if old.rerun { 0 } else { old.attempts - 1 };
                    assert_eq!(new.attempts, attempts, "release does not use an attempt");
                }
            }
            Op::Renew { claim: i, extend } => {
                let Some(i) = self.pick(i) else { return };
                let ok = live(&before, &self.claims[i], now);
                let until = self.secs(extend);
                let mut claim = self.claims[i].clone();
                let r = jobs::renew_lease(&self.conn, &mut claim, until, now);
                self.check_guarded(&before, &claim, ok, r);
                if ok {
                    let old = before[&claim.id].lease_until.unwrap();
                    let new = rows(&self.conn)[&claim.id].lease_until.unwrap();
                    assert_eq!(new, old.max(until), "a lease is never shortened");
                    assert_eq!(claim.lease_until, new);
                    self.claims[i] = claim;
                }
            }
            Op::Advance(s) => self.now = self.secs(s),
            Op::Sweep | Op::Restart => {
                let all = matches!(op, Op::Restart);
                jobs::requeue_running(&self.conn, all, now).unwrap();
                let after = rows(&self.conn);
                for (id, old) in &before {
                    let new = &after[id];
                    let expired = old.lease_until.is_some_and(|l| l <= now);
                    if old.state == JobState::Running && (all || expired) {
                        assert_ne!(new.state, JobState::Running);
                        if old.rerun {
                            assert_eq!(new.state, JobState::Queued);
                            assert_eq!(new.run_after, old.run_after.max(now), "rerun delay kept");
                        }
                    } else {
                        assert_eq!(old, new, "untouched by the sweep");
                    }
                }
            }
        }
        let after = rows(&self.conn);
        check_invariants(&after, &mut self.seqs);
        let live_claims = self
            .claims
            .iter()
            .filter(|c| live(&after, c, self.now))
            .map(|c| c.id)
            .collect::<Vec<_>>();
        let unique: BTreeSet<_> = live_claims.iter().collect();
        assert_eq!(
            unique.len(),
            live_claims.len(),
            "two live claims on one job"
        );
    }

    /// A guarded operation succeeds exactly when the claim is live, and a refused one
    /// changes nothing.
    fn check_guarded(
        &self,
        before: &BTreeMap<JobId, Row>,
        claim: &ClaimedJob,
        live: bool,
        result: Result<(), Error>,
    ) {
        match result {
            Ok(()) => assert!(live, "stale claim accepted: {claim:?}"),
            Err(Error::LeaseLost) => {
                assert!(!live, "live claim refused: {claim:?}");
                assert_eq!(&rows(&self.conn), before, "refused operation wrote");
            }
            Err(e) => panic!("unexpected error {e}"),
        }
    }

    /// Restart, then run everything due: nothing may stay queued or running.
    fn drain(&mut self) {
        self.now = self.now.saturating_add(Duration::from_secs(1_000_000));
        jobs::requeue_running(&self.conn, true, self.now).unwrap();
        let total = rows(&self.conn).len();
        let mut runs = 0;
        while let Some(c) = jobs::claim_next(
            &self.conn,
            &[
                ("a", Duration::from_secs(60)),
                ("b", Duration::from_secs(60)),
            ],
            "drain",
            self.now,
        )
        .unwrap()
        {
            jobs::complete(&self.conn, &c, self.now).unwrap();
            runs += 1;
            assert!(runs <= total, "a job came back after completing");
        }
        let after = rows(&self.conn);
        for r in after.values() {
            assert!(
                matches!(r.state, JobState::Done | JobState::Failed),
                "left behind: {r:?}"
            );
        }
        let present: BTreeSet<(String, String)> = after
            .values()
            .map(|r| (r.kind.clone(), r.key.clone()))
            .collect();
        assert_eq!(present, self.enqueued, "every enqueued job has its row");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn queue_state_machine(ops in proptest::collection::vec(op(), 1..80)) {
        let mut world = World::new();
        for op in &ops {
            world.apply(op);
        }
        world.drain();
    }
}
