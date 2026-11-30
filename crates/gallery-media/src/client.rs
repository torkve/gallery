//! Server side of the media-worker protocol: a pool of sandboxed worker processes.
//!
//! * N workers at most ([`WorkerConfig::workers`]), spawned lazily and reused;
//! * each worker runs in its own process group; on timeout, protocol error, crash,
//!   cancellation (the request future is dropped) or pool drop the whole group
//!   (worker + its ffmpeg children) is killed with `SIGKILL` (`kill_on_drop` covers
//!   the worker itself);
//! * a per-request wall-clock timeout that includes the wait for a free worker (a
//!   request still queued at its deadline fails without touching any worker);
//! * a worker that died is replaced by a fresh one on the next request ("restart
//!   after crash"); a request that finds an idle worker dead before it could be sent
//!   is retried once on a fresh worker;
//! * [`MediaWorkerPool::call_keyed`] coalesces concurrent identical requests
//!   (single-flight per cache key).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Semaphore;

use crate::ffmpeg::FfmpegConfig;
use crate::limits::Limits;
use crate::protocol::{
    Hello, MAX_FRAME, PROTOCOL_VERSION, Ready, RemoteError, Request, RequestFrame, Response,
    ResponseFrame, decode_body, encode_frame,
};
use crate::sandbox::SandboxPolicy;
use crate::singleflight::SingleFlight;

/// How workers are started.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Worker binary (normally the `gallery` executable itself).
    pub program: PathBuf,
    /// Arguments (normally `["media-worker"]`).
    pub args: Vec<OsString>,
    /// Maximum number of concurrent worker processes.
    pub workers: usize,
    /// Default wall-clock limit per request, from the call (waiting for a free worker
    /// included) to the answer.
    pub request_timeout: Duration,
    /// Limit for start-up and handshake.
    pub startup_timeout: Duration,
    /// Sandbox each worker applies.
    pub policy: SandboxPolicy,
    /// ffmpeg settings.
    pub ffmpeg: FfmpegConfig,
    /// Decode caps.
    pub limits: Limits,
    /// Extra environment variables (the environment is otherwise cleared except
    /// `PATH`).
    pub env: Vec<(OsString, OsString)>,
}

impl WorkerConfig {
    /// Defaults: the current executable with `media-worker`, 2 workers, 300 s.
    pub fn new(policy: SandboxPolicy) -> Self {
        Self {
            program: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("gallery")),
            args: vec![OsString::from("media-worker")],
            workers: 2,
            request_timeout: Duration::from_secs(300),
            startup_timeout: Duration::from_secs(10),
            policy,
            ffmpeg: FfmpegConfig::default(),
            limits: Limits::default(),
            env: Vec::new(),
        }
    }
}

/// Why a pool request failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
    /// The worker handled the request and reported a failure.
    #[error("media worker: {0}")]
    Remote(#[from] RemoteError),
    /// The request exceeded its wall-clock limit: still waiting for a free worker, or
    /// running (then the worker was killed).
    #[error("media worker timed out after {0:?}")]
    Timeout(Duration),
    /// The worker died while handling the request.
    #[error("media worker crashed: {0}")]
    Crashed(String),
    /// The worker sent something unexpected; it was killed.
    #[error("media worker protocol error: {0}")]
    Protocol(String),
    /// A worker could not be started.
    #[error("cannot start media worker: {0}")]
    Spawn(String),
}

struct Inner {
    cfg: WorkerConfig,
    idle: Mutex<Vec<Worker>>,
    permits: Semaphore,
    flights: SingleFlight<Result<Response, WorkerError>>,
    next_id: AtomicU64,
    /// Read-only trees added after start ([`MediaWorkerPool::allow_read_paths`]).
    extra_read: Mutex<Vec<PathBuf>>,
    /// Bumped whenever `extra_read` grows; idle workers of an older epoch are retired.
    epoch: AtomicU64,
}

/// A pool of media workers. Cheap to clone.
#[derive(Clone)]
pub struct MediaWorkerPool {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MediaWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaWorkerPool")
            .field("program", &self.inner.cfg.program)
            .field("workers", &self.inner.cfg.workers)
            .finish_non_exhaustive()
    }
}

/// One running worker. Dropping it kills its process group.
struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    pgid: Option<rustix::process::Pid>,
    ready: Ready,
    /// The pool epoch whose sandbox policy this worker applied.
    epoch: u64,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.kill_group();
        let _ = self.child.start_kill();
    }
}

enum ExchangeError {
    /// The request could not be written (worker already gone).
    Send(String),
    /// No valid response.
    Recv(String),
    Protocol(String),
}

async fn read_frame_async(r: &mut ChildStdout) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).await?;
    Ok(body)
}

impl Worker {
    async fn spawn(
        cfg: &WorkerConfig,
        extra_read: &[PathBuf],
        epoch: u64,
    ) -> Result<Self, WorkerError> {
        let mut cmd = tokio::process::Command::new(&cfg.program);
        cmd.args(&cfg.args)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("MALLOC_ARENA_MAX", "2")
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| WorkerError::Spawn(format!("{}: {e}", cfg.program.display())))?;
        let pid = child.id();
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(WorkerError::Spawn("missing pipes".into()));
        };
        tokio::spawn(forward_stderr(stderr, pid));
        let mut w = Self {
            pgid: pid
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw),
            child,
            stdin,
            stdout,
            ready: Ready {
                version: 0,
                pid: pid.unwrap_or(0),
                sandbox: Default::default(),
                ffmpeg: false,
                libheif_hevc: false,
            },
            epoch,
        };
        let mut sandbox = cfg.policy.clone();
        sandbox.read_paths.extend(extra_read.iter().cloned());
        let hello = Hello {
            version: PROTOCOL_VERSION,
            sandbox,
            ffmpeg: cfg.ffmpeg.clone(),
            limits: cfg.limits,
        };
        let handshake = async {
            let bytes = encode_frame(&hello).map_err(|e| WorkerError::Spawn(e.to_string()))?;
            w.stdin
                .write_all(&bytes)
                .await
                .map_err(|e| WorkerError::Spawn(format!("handshake: {e}")))?;
            w.stdin
                .flush()
                .await
                .map_err(|e| WorkerError::Spawn(format!("handshake: {e}")))?;
            let body = read_frame_async(&mut w.stdout)
                .await
                .map_err(|e| WorkerError::Spawn(format!("handshake: {e}")))?;
            let ready: Ready =
                decode_body(&body).map_err(|e| WorkerError::Protocol(e.to_string()))?;
            if ready.version != PROTOCOL_VERSION {
                return Err(WorkerError::Protocol(format!(
                    "worker speaks protocol {}",
                    ready.version
                )));
            }
            Ok(ready)
        };
        let ready = tokio::time::timeout(cfg.startup_timeout, handshake)
            .await
            .map_err(|_| WorkerError::Spawn("handshake timed out".into()))??;
        for warning in &ready.sandbox.warnings {
            tracing::warn!(pid = ready.pid, "media worker sandbox degraded: {warning}");
        }
        w.ready = ready;
        Ok(w)
    }

    async fn exchange(&mut self, id: u64, req: &Request) -> Result<ResponseFrame, ExchangeError> {
        let bytes = encode_frame(&RequestFrame {
            id,
            request: req.clone(),
        })
        .map_err(|e| ExchangeError::Protocol(e.to_string()))?;
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|e| ExchangeError::Send(e.to_string()))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| ExchangeError::Send(e.to_string()))?;
        let body = read_frame_async(&mut self.stdout)
            .await
            .map_err(|e| ExchangeError::Recv(e.to_string()))?;
        let frame: ResponseFrame =
            decode_body(&body).map_err(|e| ExchangeError::Protocol(e.to_string()))?;
        if frame.id != id {
            return Err(ExchangeError::Protocol(format!(
                "response id {} for request {id}",
                frame.id
            )));
        }
        Ok(frame)
    }

    /// Exit status, if the worker has exited (waits briefly so a crash is visible).
    async fn exit_reason(&mut self) -> String {
        match tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await {
            Ok(Ok(st)) => {
                self.kill_group();
                st.to_string()
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "no response".into(),
        }
    }

    fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            _ => {
                self.kill_group();
                false
            }
        }
    }

    /// Kills leftover group members (ffmpeg). Called before or right after the leader
    /// is reaped, so the group id cannot have been reused yet.
    fn kill_group(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
}

async fn forward_stderr(mut stderr: tokio::process::ChildStderr, pid: Option<u32>) {
    let mut buf = vec![0u8; 4096];
    let mut line: Vec<u8> = Vec::new();
    loop {
        let n = match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b == b'\n' || line.len() >= 4096 {
                tracing::info!(pid, "media worker: {}", sanitize_log_line(&line));
                line.clear();
                if b == b'\n' {
                    continue;
                }
            }
            line.push(b);
        }
    }
    if !line.is_empty() {
        tracing::info!(pid, "media worker: {}", sanitize_log_line(&line));
    }
}

/// A forwarded worker line as plain text: ANSI/VT escape sequences (CSI, OSC and
/// two-byte escapes) are removed and other control characters (except tab) dropped,
/// so neither colour codes nor a misbehaving worker can inject terminal control
/// sequences or fake log lines into the server log.
fn sanitize_log_line(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte @…~.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC (and DCS/PM/APC strings): up to BEL or ST (ESC \).
                Some(']' | 'P' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // Two-byte escape (or a lone ESC at the end).
                _ => {}
            },
            // C1 CSI.
            '\u{9b}' => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl MediaWorkerPool {
    /// Creates a pool; no process is started until the first request.
    pub fn new(cfg: WorkerConfig) -> Self {
        let n = cfg.workers.max(1);
        Self {
            inner: Arc::new(Inner {
                cfg,
                idle: Mutex::new(Vec::new()),
                permits: Semaphore::new(n),
                flights: SingleFlight::new(),
                next_id: AtomicU64::new(1),
                extra_read: Mutex::new(Vec::new()),
                epoch: AtomicU64::new(0),
            }),
        }
    }

    /// Lets workers read below `paths` too (library roots registered after start,
    /// e.g. Shotwell companion roots). Paths already covered by the configured policy
    /// or an earlier call are ignored. When something is added, idle workers are
    /// retired so the next request starts a worker with the wider policy; running
    /// requests finish under the old one. Returns whether anything was added.
    pub fn allow_read_paths<I: IntoIterator<Item = PathBuf>>(&self, paths: I) -> bool {
        let mut extra = self
            .inner
            .extra_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut added = false;
        for p in paths {
            let covered = self
                .inner
                .cfg
                .policy
                .read_paths
                .iter()
                .chain(extra.iter())
                .any(|r| p.starts_with(r));
            if !covered && p.is_absolute() {
                extra.push(p);
                added = true;
            }
        }
        if added {
            self.inner.epoch.fetch_add(1, Ordering::SeqCst);
            drop(extra);
            self.inner
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        added
    }

    /// The read-only trees added with [`MediaWorkerPool::allow_read_paths`].
    pub fn extra_read_paths(&self) -> Vec<PathBuf> {
        self.inner
            .extra_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn spawn_worker(&self) -> Result<Worker, WorkerError> {
        let (extra, epoch) = {
            let extra = self
                .inner
                .extra_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (extra.clone(), self.inner.epoch.load(Ordering::SeqCst))
        };
        Worker::spawn(&self.inner.cfg, &extra, epoch).await
    }

    /// The configuration.
    pub fn config(&self) -> &WorkerConfig {
        &self.inner.cfg
    }

    /// Starts a worker and returns its handshake (sandbox report, capabilities). The
    /// worker is kept for later requests.
    pub async fn ready(&self) -> Result<Ready, WorkerError> {
        let _permit = self
            .inner
            .permits
            .acquire()
            .await
            .map_err(|_| WorkerError::Spawn("pool closed".into()))?;
        let w = match self.take_idle() {
            Some(w) => w,
            None => self.spawn_worker().await?,
        };
        let r = w.ready.clone();
        self.put_idle(w);
        Ok(r)
    }

    fn take_idle(&self) -> Option<Worker> {
        let mut idle = self
            .inner
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let epoch = self.inner.epoch.load(Ordering::SeqCst);
        while let Some(mut w) = idle.pop() {
            if w.epoch == epoch && w.is_alive() {
                return Some(w);
            }
        }
        None
    }

    fn put_idle(&self, w: Worker) {
        self.inner
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(w);
    }

    /// Sends `req` with the default timeout.
    pub async fn call(&self, req: Request) -> Result<Response, WorkerError> {
        self.call_with_timeout(req, self.inner.cfg.request_timeout)
            .await
    }

    /// Sends `req`; fails with [`WorkerError::Timeout`] unless the answer arrives
    /// within `timeout` of this call. Time spent waiting for a free worker counts: a
    /// request still queued at the deadline gives up without a worker; one running at
    /// the deadline has its worker killed.
    pub async fn call_with_timeout(
        &self,
        req: Request,
        timeout: Duration,
    ) -> Result<Response, WorkerError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let _permit = match tokio::time::timeout_at(deadline, self.inner.permits.acquire()).await {
            Ok(p) => p.map_err(|_| WorkerError::Spawn("pool closed".into()))?,
            Err(_) => {
                tracing::debug!(
                    ?timeout,
                    "media worker request timed out waiting for a free worker"
                );
                return Err(WorkerError::Timeout(timeout));
            }
        };
        let mut retried = false;
        loop {
            let (mut w, reused) = match self.take_idle() {
                Some(w) => (w, true),
                // Starting a worker counts against the deadline too (a worker dropped
                // half-started is killed).
                None => match tokio::time::timeout_at(deadline, self.spawn_worker()).await {
                    Ok(w) => (w?, false),
                    Err(_) => return Err(WorkerError::Timeout(timeout)),
                },
            };
            let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            match tokio::time::timeout_at(deadline, w.exchange(id, &req)).await {
                Err(_) => {
                    tracing::warn!(pid = w.ready.pid, "media worker timed out; killing it");
                    drop(w);
                    return Err(WorkerError::Timeout(timeout));
                }
                Ok(Err(ExchangeError::Send(e))) if reused && !retried => {
                    tracing::debug!("idle media worker was gone ({e}); retrying on a fresh one");
                    retried = true;
                    drop(w);
                }
                Ok(Err(ExchangeError::Send(e) | ExchangeError::Recv(e))) => {
                    let reason = w.exit_reason().await;
                    tracing::warn!(pid = w.ready.pid, "media worker crashed: {reason} ({e})");
                    drop(w);
                    return Err(WorkerError::Crashed(reason));
                }
                Ok(Err(ExchangeError::Protocol(e))) => {
                    drop(w);
                    return Err(WorkerError::Protocol(e));
                }
                Ok(Ok(frame)) => {
                    if frame.retire {
                        drop(w);
                    } else {
                        self.put_idle(w);
                    }
                    return frame.result.map_err(WorkerError::Remote);
                }
            }
        }
    }

    /// Like [`call`](Self::call), but concurrent calls with the same `key` share one
    /// execution: the first caller runs the request, the others wait for its result.
    /// Nothing is remembered after completion (the derivative cache is the memory).
    pub async fn call_keyed(&self, key: &str, req: Request) -> Result<Response, WorkerError> {
        self.inner.flights.run(key, || self.call(req)).await
    }
}

#[cfg(test)]
mod log_line_tests {
    use super::sanitize_log_line;

    #[test]
    fn escape_sequences_and_controls_are_removed() {
        assert_eq!(
            sanitize_log_line(b"\x1b[2m2025-01-01\x1b[0m \x1b[32m INFO\x1b[0m worker: ok"),
            "2025-01-01  INFO worker: ok"
        );
        assert_eq!(
            sanitize_log_line(b"a\x1b]0;title\x07b\x1b]8;;http://x\x1b\\c"),
            "abc"
        );
        assert_eq!(sanitize_log_line(b"x\ry\x1bMz\tw\x1b"), "xyz\tw");
        assert_eq!(sanitize_log_line("\u{9b}31mred".as_bytes()), "red");
        assert_eq!(sanitize_log_line("кадр 1".as_bytes()), "кадр 1");
        assert_eq!(sanitize_log_line(b"bad \xff utf8"), "bad \u{fffd} utf8");
    }
}
