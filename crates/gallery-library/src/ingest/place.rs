//! Moving a staged file into the library tree: atomic, never overwriting, resolved
//! beneath the root with `cap-std`.
//!
//! The primary primitive is a no-replace rename (`renameat2(RENAME_NOREPLACE)`,
//! [`crate::files::rename_no_replace`]): the file is either still in staging or
//! complete at its target, never both and never half-written. File systems without it
//! get a hard link (also atomic and no-replace; the staged name is removed after the
//! import committed); a staging directory on another file system gets a no-replace
//! copy flushed to disk.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};

use crate::files::{FileLocation, check_rel_path, open_beneath, rename_no_replace};

/// How a file was placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceMode {
    /// Renamed: the staged name is gone.
    Renamed,
    /// Hard-linked: the staged name still exists and is removed after the commit.
    Linked,
    /// Copied across file systems: the staged file still exists.
    Copied,
}

/// Identity of a staged file (`st_dev`, `st_ino`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    /// Device.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
}

/// The identity of the file at `path`.
pub fn inode_of(path: &Path) -> io::Result<Inode> {
    let m = std::fs::symlink_metadata(path)?;
    Ok(Inode {
        dev: m.dev(),
        ino: m.ino(),
    })
}

/// The identity of the regular file at `loc` (beneath its root).
pub fn inode_beneath(loc: &FileLocation) -> io::Result<Inode> {
    let m = open_beneath(loc)?.metadata()?;
    Ok(Inode {
        dev: m.dev(),
        ino: m.ino(),
    })
}

fn open_dir(path: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(path, ambient_authority())
}

/// Splits an absolute staged path into its directory and file name.
fn split_staged(staged: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let dir = staged
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "staged path has no parent"))?;
    let name = staged
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "staged path has no name"))?;
    Ok((dir.to_path_buf(), PathBuf::from(name)))
}

/// Whether anything (file, directory, dangling link) exists at `rel` beneath `root`.
pub fn exists_beneath(root: &Path, rel: &str) -> io::Result<bool> {
    let rel = check_rel_path(rel)?;
    let dir = open_dir(root)?;
    match dir.symlink_metadata(rel) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        // A parent that is not a directory, or a path escaping the root: unusable.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(true),
        Err(e) => Err(e),
    }
}

fn sync_parent(root: &Dir, rel: &Path) -> io::Result<()> {
    let dir = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => root.open_dir(p)?,
        None => root.try_clone()?,
    };
    // `cap-std` directory handles may be `O_PATH`; fsync needs a readable descriptor.
    let fd = rustix::fs::openat(
        &dir,
        ".",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    rustix::fs::fsync(&fd)?;
    Ok(())
}

/// Moves `staged` to `rel` beneath `root`, creating directories as needed. Fails with
/// `AlreadyExists` when the target name is taken (nothing is replaced). The target's
/// directory is flushed before returning, so a committed row does not point at a link
/// that was not made durable (a failing flush is logged).
pub fn place(staged: &Path, root: &Path, rel: &str) -> io::Result<PlaceMode> {
    let rel = check_rel_path(rel)?;
    let (sdir, sname) = split_staged(staged)?;
    let staging = open_dir(&sdir)?;
    let lib = open_dir(root)?;
    if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        lib.create_dir_all(parent)?;
    }
    let mode = match rename_no_replace(&staging, &sname, &lib, rel) {
        Ok(()) => PlaceMode::Renamed,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_new(&staging, &sname, &lib, rel)?;
            PlaceMode::Copied
        }
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            match staging.hard_link(&sname, &lib, rel) {
                Ok(()) => PlaceMode::Linked,
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                    copy_new(&staging, &sname, &lib, rel)?;
                    PlaceMode::Copied
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    // The file is in place: a failed flush must not make the caller treat it as not
    // moved (that would orphan it); it is logged and the commit proceeds.
    if let Err(e) = sync_parent(&lib, rel) {
        tracing::warn!(path = %rel.display(), error = %e, "cannot flush the directory of a placed file");
    }
    Ok(mode)
}

/// A fresh placement-temporary name (`.gallery-tmp-<16 hex>`, which reconcile skips
/// and sweeps when stale).
fn temp_name() -> io::Result<String> {
    let mut raw = [0u8; 8];
    getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
    let suffix: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(".gallery-tmp-{suffix}"))
}

/// Whether a file in `staging_dir` can be moved to the directory `rel_dir` beneath
/// `root` by a rename or a hard link, i.e. without copying its bytes. Decided by
/// trying it with an empty probe file (removed again either way), because comparing
/// `st_dev` is wrong for bind mounts: two bind mounts of one file system share the
/// device number, yet the kernel refuses renames between them with `EXDEV`. The
/// target directory is created (placement needs it anyway). `rel_dir` may be empty
/// (the root itself).
pub fn rename_capable(staging_dir: &Path, root: &Path, rel_dir: &str) -> io::Result<bool> {
    let lib = open_dir(root)?;
    let dir_rel = if rel_dir.is_empty() {
        None
    } else {
        let p = check_rel_path(rel_dir)?;
        lib.create_dir_all(p)?;
        Some(p)
    };
    let staging = open_dir(staging_dir)?;
    let name = PathBuf::from(temp_name()?);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    drop(staging.open_with(&name, &opts)?);
    let target = match dir_rel {
        Some(p) => p.join(&name),
        None => name.clone(),
    };
    let moved = |r: io::Result<()>| -> io::Result<bool> {
        match r {
            Ok(()) => {
                let _ = lib.remove_file(&target);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => Ok(false),
            Err(e) => Err(e),
        }
    };
    let result = match rename_no_replace(&staging, &name, &lib, &target) {
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            moved(staging.hard_link(&name, &lib, &target))
        }
        other => moved(other),
    };
    // Gone after a successful rename; present after a link or a refusal.
    let _ = staging.remove_file(&name);
    result
}

/// Copies `src` to `dst` across file systems without ever exposing a partial file at
/// `dst`: the bytes go to a dot-named temporary beside it (skipped by reconcile),
/// are flushed, and then take the final name with a no-replace rename (or a hard link
/// where that is unsupported).
fn copy_new(src_dir: &Dir, src: &Path, dst_dir: &Dir, dst: &Path) -> io::Result<()> {
    let tmp_name = temp_name()?;
    let tmp = match dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => p.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    let mut input = src_dir.open(src)?.into_std();
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut out = dst_dir.open_with(&tmp, &opts)?.into_std();
    let result = io::copy(&mut input, &mut out).and_then(|_| out.sync_all());
    drop(out);
    let result = result.and_then(|()| match rename_no_replace(dst_dir, &tmp, dst_dir, dst) {
        Err(e) if e.kind() == io::ErrorKind::Unsupported => dst_dir.hard_link(&tmp, dst_dir, dst),
        other => other,
    });
    let _ = dst_dir.remove_file(&tmp);
    result
}

/// Undoes [`place`] after a failed or duplicate commit: a renamed file goes back to its
/// staged name (no-replace), a linked or copied one is removed from the tree.
pub fn unplace(staged: &Path, root: &Path, rel: &str, mode: PlaceMode) -> io::Result<()> {
    let rel = check_rel_path(rel)?;
    let lib = open_dir(root)?;
    match mode {
        PlaceMode::Renamed => {
            let (sdir, sname) = split_staged(staged)?;
            let staging = open_dir(&sdir)?;
            rename_no_replace(&lib, rel, &staging, &sname)
        }
        PlaceMode::Linked | PlaceMode::Copied => lib.remove_file(rel),
    }
}

/// Removes the staged name left behind by a link or copy placement (a missing file is
/// fine: recovery may have removed it already).
pub fn remove_staged(staged: &Path) -> io::Result<()> {
    match std::fs::remove_file(staged) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_never_overwrites_and_unplace_restores() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(root.join("2024/05")).unwrap();
        std::fs::write(root.join("2024/05/IMG.JPG"), b"old").unwrap();
        let staged = staging.join("up-1");
        std::fs::write(&staged, b"new").unwrap();
        let ino = inode_of(&staged).unwrap();

        let err = place(&staged, &root, "2024/05/IMG.JPG").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(root.join("2024/05/IMG.JPG")).unwrap(), b"old");

        let mode = place(&staged, &root, "2024/05/IMG_1.JPG").unwrap();
        assert_eq!(mode, PlaceMode::Renamed);
        assert!(!staged.exists());
        let loc = FileLocation {
            root: root.clone(),
            rel_path: "2024/05/IMG_1.JPG".into(),
        };
        assert_eq!(inode_beneath(&loc).unwrap(), ino);
        assert!(exists_beneath(&root, "2024/05/IMG_1.JPG").unwrap());
        assert!(!exists_beneath(&root, "2024/05/IMG_2.JPG").unwrap());

        unplace(&staged, &root, "2024/05/IMG_1.JPG", mode).unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"new");
        assert!(!root.join("2024/05/IMG_1.JPG").exists());

        // New directories are created beneath the root; escapes are refused.
        place(&staged, &root, "2025/01/02/a.jpg").unwrap();
        assert!(root.join("2025/01/02/a.jpg").exists());
        assert!(place(&staged, &root, "../escape.jpg").is_err());
    }

    #[test]
    fn rename_capability_is_probed() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        assert!(rename_capable(&staging, &root, "2024/05/17").unwrap());
        assert!(rename_capable(&staging, &root, "").unwrap());
        assert!(root.join("2024/05/17").is_dir(), "target directory created");
        // The probe leaves nothing behind on either side.
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(root.join("2024/05/17")).unwrap().count(),
            0
        );
        assert!(rename_capable(&staging, &root, "../x").is_err());

        // Another file system (tmpfs) when one is at hand: not rename-capable, and
        // placement copies.
        let Some(other) = other_fs_tempdir(dir.path()) else {
            eprintln!("no second file system available; cross-device case skipped");
            return;
        };
        let other_staging = other.path().to_path_buf();
        assert!(!rename_capable(&other_staging, &root, "2024").unwrap());
        assert_eq!(std::fs::read_dir(&other_staging).unwrap().count(), 0);
        let staged = other_staging.join("up-1");
        std::fs::write(&staged, b"bytes").unwrap();
        assert_eq!(
            place(&staged, &root, "2024/a.jpg").unwrap(),
            PlaceMode::Copied
        );
        assert_eq!(std::fs::read(root.join("2024/a.jpg")).unwrap(), b"bytes");
    }

    /// A temporary directory on another file system than `here` (`/dev/shm`), if any.
    fn other_fs_tempdir(here: &Path) -> Option<tempfile::TempDir> {
        let shm = Path::new("/dev/shm");
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        if dev(shm)? == dev(here)? {
            return None;
        }
        tempfile::tempdir_in(shm).ok()
    }
}
