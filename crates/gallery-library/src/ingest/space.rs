//! Free-space checks and per-process instance locks.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Bytes available to unprivileged users on the file system holding `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let s = rustix::fs::statvfs(path)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

/// Bytes promised to placements that copy across file systems and have not finished
/// yet (in this process). A copy is admitted only when the target file system's free
/// space, minus what earlier admitted copies still need, keeps `min_free` bytes; the
/// check and the reservation happen under one lock, so concurrent placements cannot
/// count the same free bytes twice.
#[derive(Debug, Default)]
pub struct Reservations {
    held: std::sync::Mutex<u64>,
}

/// A reservation; released when dropped (the copy finished or failed).
#[derive(Debug)]
pub struct Reservation {
    pool: std::sync::Arc<Reservations>,
    bytes: u64,
}

impl Reservations {
    /// Reserves `size` bytes when `free` (the target file system's available bytes,
    /// read just before) still holds `min_free` beyond everything reserved; `None`
    /// otherwise.
    pub fn try_reserve(
        self: &std::sync::Arc<Self>,
        free: u64,
        min_free: u64,
        size: u64,
    ) -> Option<Reservation> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let needed = min_free.saturating_add(*held).saturating_add(size);
        if free < needed {
            return None;
        }
        *held = held.saturating_add(size);
        Some(Reservation {
            pool: self.clone(),
            bytes: size,
        })
    }

    /// Bytes currently reserved.
    pub fn held(&self) -> u64 {
        *self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut held = self
            .pool
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *held = held.saturating_sub(self.bytes);
    }
}

/// Directory of instance lock files below the staging directory.
pub fn locks_dir(staging: &Path) -> PathBuf {
    staging.join(".locks")
}

/// An exclusive lock held for the lifetime of an importing process. Journal rows name
/// the instance; recovery treats a row as abandoned once its lock file can be locked
/// (or is gone), which is immune to PID reuse.
#[derive(Debug)]
pub struct InstanceLock {
    id: String,
    path: PathBuf,
    _file: File,
}

impl InstanceLock {
    /// Creates and locks `<staging>/.locks/<random>.lock`. The file is created and
    /// locked under a temporary name that pruning ignores and only then renamed, so no
    /// other process can see the lock file before it is held.
    pub fn acquire(staging: &Path) -> io::Result<InstanceLock> {
        let dir = locks_dir(staging);
        std::fs::create_dir_all(&dir)?;
        let mut raw = [0u8; 12];
        getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
        let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = dir.join(format!(".{id}.tmp"));
        let path = dir.join(format!("{id}.lock"));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let locked = match file.try_lock() {
            Ok(()) => std::fs::rename(&tmp, &path),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "fresh instance lock is already locked",
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        };
        if let Err(e) = locked {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(InstanceLock {
            id,
            path,
            _file: file,
        })
    }

    /// Instance id stored in journal rows.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether the process holding instance `id` may still be alive. Only a missing lock
/// file or one nobody holds means dead; any other error counts as alive (an
/// importer's rows are never taken over on doubt).
pub fn instance_alive(staging: &Path, id: &str) -> bool {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let path = locks_dir(staging).join(format!("{id}.lock"));
    let file = match OpenOptions::new().write(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    match file.try_lock() {
        Ok(()) => {
            // Nobody holds it: the owner died without removing it.
            let _ = std::fs::remove_file(&path);
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => true,
    }
}

/// Removes lock files of dead instances (start-up housekeeping).
pub fn prune_dead_locks(staging: &Path, own: &str) {
    let Ok(entries) = std::fs::read_dir(locks_dir(staging)) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".lock")) else {
            continue;
        };
        if id != own {
            // `instance_alive` removes the file when it is not held.
            let _ = instance_alive(staging, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_never_share_free_bytes() {
        let pool = std::sync::Arc::new(Reservations::default());
        // 100 free, 10 kept: room for 90.
        let a = pool.try_reserve(100, 10, 60).unwrap();
        assert!(pool.try_reserve(100, 10, 40).is_none(), "60 + 40 > 90");
        let b = pool.try_reserve(100, 10, 30).unwrap();
        assert_eq!(pool.held(), 90);
        drop(a);
        assert_eq!(pool.held(), 30);
        assert!(pool.try_reserve(100, 10, 61).is_none());
        let c = pool.try_reserve(100, 10, 60).unwrap();
        drop((b, c));
        assert_eq!(pool.held(), 0);
        assert!(
            pool.try_reserve(5, 10, 0).is_none(),
            "already below min_free"
        );
    }

    #[test]
    fn lock_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let lock = InstanceLock::acquire(dir.path()).unwrap();
        let id = lock.id().to_owned();
        assert!(instance_alive(dir.path(), &id));
        drop(lock);
        assert!(!instance_alive(dir.path(), &id));
        assert!(!instance_alive(dir.path(), "../x"));
        assert!(free_bytes(dir.path()).unwrap() > 0);
    }
}
