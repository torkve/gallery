//! Running ffmpeg/ffprobe (DESIGN.md §3.3): fixed argument vectors (never a shell),
//! `-nostdin -hide_banner -protocol_whitelist file,pipe`, `file:`-prefixed paths,
//! capped `-threads`, bounded stdout/stderr and a wall-clock timeout. Used only inside
//! the media worker (and tests).

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};

/// How ffmpeg and ffprobe are run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegConfig {
    /// ffmpeg binary (absolute, or looked up on `PATH` before the sandbox is applied).
    pub ffmpeg: PathBuf,
    /// ffprobe binary.
    pub ffprobe: PathBuf,
    /// `-threads` for decoding and encoding.
    pub threads: u32,
    /// Wall-clock limit for one ffmpeg/ffprobe run, seconds.
    pub timeout_secs: u64,
}

impl Default for FfmpegConfig {
    fn default() -> Self {
        Self {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            threads: 2,
            timeout_secs: 600,
        }
    }
}

impl FfmpegConfig {
    /// The per-run timeout.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.max(1))
    }

    /// Resolves relative binary names against `PATH`. Done before the sandbox is
    /// applied, because the sandbox may hide parts of the file system.
    pub fn resolved(&self) -> Self {
        Self {
            ffmpeg: which(&self.ffmpeg).unwrap_or_else(|| self.ffmpeg.clone()),
            ffprobe: which(&self.ffprobe).unwrap_or_else(|| self.ffprobe.clone()),
            ..self.clone()
        }
    }

    /// Whether both binaries can be found.
    pub fn available(&self) -> bool {
        which(&self.ffmpeg).is_some() && which(&self.ffprobe).is_some()
    }

    /// Common leading arguments of every ffmpeg run.
    pub fn ffmpeg_args(&self) -> Vec<OsString> {
        [
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-threads",
        ]
        .iter()
        .map(OsString::from)
        .chain([OsString::from(self.threads.clamp(1, 16).to_string())])
        .collect()
    }

    /// Common leading arguments of every ffprobe run.
    pub fn ffprobe_args(&self) -> Vec<OsString> {
        [
            "-hide_banner",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file,pipe",
        ]
        .iter()
        .map(OsString::from)
        .collect()
    }
}

/// Finds an executable: absolute/relative paths with a separator are taken as is,
/// bare names are searched on `PATH`.
pub fn which(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return program.is_file().then(|| program.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// `file:<absolute path>`: ffmpeg must never interpret a path as another protocol or
/// an option.
pub fn file_url(path: &Path) -> Result<OsString> {
    if !path.is_absolute() {
        return Err(MediaError::Invalid(format!(
            "{} is not an absolute path",
            path.display()
        )));
    }
    let mut s = OsString::from("file:");
    s.push(path.as_os_str());
    Ok(s)
}

/// Result of a finished run.
#[derive(Debug)]
pub struct Output {
    /// Captured stdout.
    pub stdout: Vec<u8>,
    /// The last few KiB of stderr.
    pub stderr: String,
    /// Exit status.
    pub status: ExitStatus,
}

const STDERR_KEEP: usize = 8 * 1024;

/// Runs `program args…` with stdin closed, stdout capped at `max_stdout` bytes (the
/// process is killed beyond that) and the given wall-clock limit.
pub fn run(
    program: &Path,
    args: &[OsString],
    max_stdout: usize,
    timeout: Duration,
) -> Result<Output> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        // Builds linking OpenBLAS/OpenMP start a thread per core at load time, which
        // fails under the worker's RLIMIT_AS and spins against its RLIMIT_CPU.
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            MediaError::FfmpegUnavailable(format!("cannot run {}: {e}", program.display()))
        })?;
    let overflow = Arc::new(AtomicBool::new(false));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = {
        let overflow = overflow.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(s) = stdout {
                let mut limited = s.take(max_stdout as u64 + 1);
                let _ = limited.read_to_end(&mut buf);
                if buf.len() > max_stdout {
                    overflow.store(true, Ordering::Relaxed);
                    buf.truncate(max_stdout);
                    // Keep draining so the child is not blocked on a full pipe until
                    // it is killed.
                    let mut rest = limited.into_inner();
                    let _ = std::io::copy(&mut rest, &mut std::io::sink());
                }
            }
            buf
        })
    };
    let err_thread = std::thread::spawn(move || {
        let mut tail: Vec<u8> = Vec::new();
        if let Some(mut s) = stderr {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > 2 * STDERR_KEEP {
                    tail.drain(..tail.len() - STDERR_KEEP);
                }
            }
        }
        if tail.len() > STDERR_KEEP {
            tail.drain(..tail.len() - STDERR_KEEP);
        }
        String::from_utf8_lossy(&tail).into_owned()
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {}
            Err(e) => break Err(MediaError::Ffmpeg(format!("wait: {e}"))),
        }
        if overflow.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Err(MediaError::Ffmpeg(format!(
                "{} produced more than {max_stdout} bytes",
                name(program)
            )));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err(MediaError::Timeout(timeout));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    let status = status?;
    if overflow.load(Ordering::Relaxed) {
        return Err(MediaError::Ffmpeg(format!(
            "{} produced more than {max_stdout} bytes",
            name(program)
        )));
    }
    Ok(Output {
        stdout,
        stderr,
        status,
    })
}

/// Whether an exit status says the tool never got to the input: the shell/loader codes
/// 126 (not executable) and 127 (not found, e.g. a missing shared library), or death by
/// `SIGSYS` (a system call the sandbox forbids).
pub fn host_failure(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    matches!(status.code(), Some(126 | 127)) || status.signal() == Some(libc::SIGSYS)
}

/// [`run`], failing unless the exit status is success.
pub fn run_ok(
    program: &Path,
    args: &[OsString],
    max_stdout: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let out = run(program, args, max_stdout, timeout)?;
    if host_failure(&out.status) {
        // The tool could not run here (missing library, not executable, killed by the
        // seccomp filter): a problem of this host, not of the input.
        return Err(MediaError::FfmpegUnavailable(format!(
            "{} could not run ({}): {}",
            name(program),
            out.status,
            out.stderr.trim()
        )));
    }
    if !out.status.success() {
        return Err(MediaError::Ffmpeg(format!(
            "{} failed ({}): {}",
            name(program),
            out.status,
            out.stderr.trim()
        )));
    }
    Ok(out.stdout)
}

fn name(p: &Path) -> std::borrow::Cow<'_, str> {
    p.file_name().unwrap_or(p.as_os_str()).to_string_lossy()
}

/// Builds an argument vector from string-ish parts.
#[macro_export]
#[doc(hidden)]
macro_rules! os_args {
    ($($a:expr),* $(,)?) => { vec![$(::std::ffi::OsString::from($a)),*] };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn host_failures_are_told_apart_from_rejected_input() {
        let exit = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        assert!(host_failure(&exit(127)) && host_failure(&exit(126)));
        assert!(host_failure(&std::process::ExitStatus::from_raw(
            libc::SIGSYS
        )));
        // ffprobe's own failure on a bad file, a crash on it, success.
        assert!(!host_failure(&exit(1)));
        assert!(!host_failure(&std::process::ExitStatus::from_raw(
            libc::SIGSEGV
        )));
        assert!(!host_failure(&exit(0)));
    }

    #[test]
    fn a_tool_that_cannot_load_is_unavailable() {
        // `sh -c 'exit 127'` stands in for a binary whose loader fails.
        let r = run_ok(
            Path::new("/bin/sh"),
            &["-c".into(), "exit 127".into()],
            1024,
            Duration::from_secs(10),
        );
        assert!(matches!(r, Err(MediaError::FfmpegUnavailable(_))), "{r:?}");
        let r = run_ok(
            Path::new("/bin/sh"),
            &["-c".into(), "exit 1".into()],
            1024,
            Duration::from_secs(10),
        );
        assert!(matches!(r, Err(MediaError::Ffmpeg(_))), "{r:?}");
    }
}
