//! Media file access beneath library roots (DESIGN.md §4.1: `openat`-style
//! resolution, never canonicalise-then-check) and the file operations behind removal,
//! duplication and purging.
//!
//! [`LibraryFiles`] is the seam shared with the ingest package (placement into the
//! tree uses the same no-overwrite naming); [`LocalFiles`] implements it with
//! `cap-std`, which refuses absolute paths, `..` escapes and symlinks leading out of
//! the root. All methods block: call them from a blocking context, never inside a
//! database transaction.

use std::io;
use std::path::{Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

/// Largest numeric suffix tried when looking for a free file name.
const MAX_SUFFIX: u32 = 100_000;

/// A file below a root: the root's absolute path and the `/`-separated path relative
/// to it (as stored in `media.rel_path`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileLocation {
    /// Absolute root directory.
    pub root: PathBuf,
    /// Relative path below the root.
    pub rel_path: String,
}

impl FileLocation {
    /// Absolute path for messages and logs (never used to open the file).
    pub fn display_path(&self) -> PathBuf {
        self.root.join(&self.rel_path)
    }
}

/// File operations on library files.
pub trait LibraryFiles: Send + Sync + 'static {
    /// Opens a file for reading beneath its root.
    fn open(&self, loc: &FileLocation) -> io::Result<std::fs::File>;

    /// Moves a file into the server trash directory without overwriting anything there;
    /// returns its new path relative to the trash directory.
    fn move_to_trash(&self, loc: &FileLocation) -> io::Result<String>;

    /// Undoes [`LibraryFiles::move_to_trash`]: moves `trash_rel` (as returned by it)
    /// back to `loc`, never overwriting a file there.
    fn restore_from_trash(&self, trash_rel: &str, loc: &FileLocation) -> io::Result<()>;

    /// Copies a file into the same directory under a free name (`IMG_1.JPG`, …) and
    /// returns the copy's path relative to the root.
    fn copy_beside(&self, loc: &FileLocation) -> io::Result<String>;

    /// Unlinks a file.
    fn remove(&self, loc: &FileLocation) -> io::Result<()>;
}

/// [`LibraryFiles`] on the local file system.
#[derive(Debug, Clone)]
pub struct LocalFiles {
    trash_dir: PathBuf,
}

impl LocalFiles {
    /// Files are moved into `trash_dir` (created on demand).
    pub fn new(trash_dir: impl Into<PathBuf>) -> Self {
        Self {
            trash_dir: trash_dir.into(),
        }
    }
}

/// Checks a stored relative path: non-empty, relative, no `.`/`..`/empty segments.
pub fn check_rel_path(rel: &str) -> io::Result<&Path> {
    let bad = rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\0')
        || rel
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..");
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe relative path {rel:?}"),
        ));
    }
    Ok(Path::new(rel))
}

fn open_root(root: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(root, ambient_authority())
}

/// Whether `loc` is a regular file beneath its root as [`open_beneath`] reaches it
/// (symlinks are followed only while they stay beneath the root), without opening it.
/// A path that leaves the root is an error.
pub fn is_file_beneath(loc: &FileLocation) -> io::Result<bool> {
    let rel = check_rel_path(&loc.rel_path)?;
    Ok(open_root(&loc.root)?.metadata(rel)?.is_file())
}

/// Opens `loc` for reading beneath its root.
pub fn open_beneath(loc: &FileLocation) -> io::Result<std::fs::File> {
    let rel = check_rel_path(&loc.rel_path)?;
    let file = open_root(&loc.root)?.open(rel)?;
    let std = file.into_std();
    if !std.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(std)
}

/// Splits `name` into stem and extension (with its dot): `IMG.JPG` → (`IMG`, `.JPG`).
pub fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// The `n`-th candidate name: `IMG.JPG`, `IMG_1.JPG`, `IMG_2.JPG`, …
pub fn suffixed_name(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_owned();
    }
    let (stem, ext) = split_name(name);
    format!("{stem}_{n}{ext}")
}

fn parent_and_name(rel: &Path) -> io::Result<(Option<&Path>, &str)> {
    let name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let parent = rel.parent().filter(|p| !p.as_os_str().is_empty());
    Ok((parent, name))
}

fn join_rel(parent: Option<&Path>, name: &str) -> PathBuf {
    match parent {
        Some(p) => p.join(name),
        None => PathBuf::from(name),
    }
}

fn rel_string(p: &Path) -> io::Result<String> {
    p.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 path"))
}

/// Copies `src` (open) into `dir` as a new file named `name`; fails with
/// `AlreadyExists` instead of overwriting.
fn copy_new(src: &mut std::fs::File, dir: &Dir, name: &Path) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let dst = dir.open_with(name, &opts)?;
    let mut dst = dst.into_std();
    let result = io::copy(src, &mut dst).and_then(|_| dst.sync_all());
    if let Err(e) = result {
        drop(dst);
        let _ = dir.remove_file(name);
        return Err(e);
    }
    Ok(())
}

/// Renames `src` (beneath `src_dir`) to `dst` (beneath `dst_dir`) atomically, failing
/// with `AlreadyExists` instead of replacing an existing `dst`
/// (`renameat2(RENAME_NOREPLACE)`). The parent directories are resolved beneath their
/// roots with `cap-std`; the final rename works on the two parent directory handles
/// and plain names, so no path component outside the roots is ever followed. File
/// systems without `RENAME_NOREPLACE` fail with `Unsupported` (never a racy
/// check-then-rename).
pub fn rename_no_replace(src_dir: &Dir, src: &Path, dst_dir: &Dir, dst: &Path) -> io::Result<()> {
    let (src_parent, src_name) = parent_and_name(src)?;
    let (dst_parent, dst_name) = parent_and_name(dst)?;
    let open_parent = |dir: &Dir, parent: Option<&Path>| -> io::Result<Dir> {
        match parent {
            Some(p) => dir.open_dir(p),
            None => dir.try_clone(),
        }
    };
    let from = open_parent(src_dir, src_parent)?;
    let to = open_parent(dst_dir, dst_parent)?;
    match rustix::fs::renameat_with(
        &from,
        src_name,
        &to,
        dst_name,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::EXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the target name exists",
        )),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the file system does not support no-replace renames",
        )),
        Err(e) => Err(e.into()),
    }
}

/// Completes a link-or-copy move: unlinks the source; when that fails, the new entry
/// in `dst_dir` is removed again, so a failed move leaves no extra file behind.
fn finish_move(src_dir: &Dir, rel: &Path, dst_dir: &Dir, target: &Path) -> io::Result<()> {
    if let Err(e) = src_dir.remove_file(rel) {
        if let Err(cleanup) = dst_dir.remove_file(target) {
            tracing::error!(target = %target.display(), error = %cleanup, "cannot remove the new copy of a file that was not moved");
        }
        return Err(e);
    }
    Ok(())
}

impl LibraryFiles for LocalFiles {
    fn open(&self, loc: &FileLocation) -> io::Result<std::fs::File> {
        open_beneath(loc)
    }

    fn move_to_trash(&self, loc: &FileLocation) -> io::Result<String> {
        let rel = check_rel_path(&loc.rel_path)?;
        let src_dir = open_root(&loc.root)?;
        std::fs::create_dir_all(&self.trash_dir)?;
        let trash = open_root(&self.trash_dir)?;
        let (parent, name) = parent_and_name(rel)?;
        if let Some(p) = parent {
            trash.create_dir_all(p)?;
        }
        for n in 0..MAX_SUFFIX {
            let target = join_rel(parent, &suffixed_name(name, n));
            // A hard link never replaces an existing file, so a name collision is
            // detected atomically; then the original name is unlinked.
            match src_dir.hard_link(rel, &trash, &target) {
                Ok(()) => {
                    finish_move(&src_dir, rel, &trash, &target)?;
                    return rel_string(&target);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                    let mut src = src_dir.open(rel)?.into_std();
                    match copy_new(&mut src, &trash, &target) {
                        Ok(()) => {
                            finish_move(&src_dir, rel, &trash, &target)?;
                            return rel_string(&target);
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => {
                    // File systems without hard links: an atomic no-replace rename
                    // (`renameat2(RENAME_NOREPLACE)`), so two removals racing for the
                    // same trash name cannot overwrite each other.
                    if src_dir.symlink_metadata(rel).is_err() {
                        return Err(e);
                    }
                    match rename_no_replace(&src_dir, rel, &trash, &target) {
                        Ok(()) => return rel_string(&target),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free name in the trash directory",
        ))
    }

    fn restore_from_trash(&self, trash_rel: &str, loc: &FileLocation) -> io::Result<()> {
        let from = check_rel_path(trash_rel)?;
        let to = check_rel_path(&loc.rel_path)?;
        let trash = open_root(&self.trash_dir)?;
        let dst = open_root(&loc.root)?;
        // As in `move_to_trash`, a failure to unlink the trash entry removes the new
        // library entry again, so a failed restore leaves the file only in the trash.
        match trash.hard_link(from, &dst, to) {
            Ok(()) => finish_move(&trash, from, &dst, to),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                let mut src = trash.open(from)?.into_std();
                copy_new(&mut src, &dst, to)?;
                finish_move(&trash, from, &dst, to)
            }
            Err(e) => {
                // No hard links (or `protected_hardlinks`): an atomic no-replace
                // rename, as `move_to_trash` does.
                if trash.symlink_metadata(from).is_err() {
                    return Err(e);
                }
                rename_no_replace(&trash, from, &dst, to)
            }
        }
    }

    fn copy_beside(&self, loc: &FileLocation) -> io::Result<String> {
        let rel = check_rel_path(&loc.rel_path)?;
        let dir = open_root(&loc.root)?;
        let (parent, name) = parent_and_name(rel)?;
        let mut src = dir.open(rel)?.into_std();
        for n in 1..MAX_SUFFIX {
            let target = join_rel(parent, &suffixed_name(name, n));
            match copy_new(&mut src, &dir, &target) {
                Ok(()) => return rel_string(&target),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free name for the copy",
        ))
    }

    fn remove(&self, loc: &FileLocation) -> io::Result<()> {
        let rel = check_rel_path(&loc.rel_path)?;
        open_root(&loc.root)?.remove_file(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn setup() -> (tempfile::TempDir, FileLocation, LocalFiles) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(root.join("2024/05")).unwrap();
        std::fs::write(root.join("2024/05/IMG.JPG"), b"jpeg").unwrap();
        let files = LocalFiles::new(dir.path().join("trash"));
        (
            dir,
            FileLocation {
                root,
                rel_path: "2024/05/IMG.JPG".into(),
            },
            files,
        )
    }

    #[test]
    fn names() {
        assert_eq!(suffixed_name("IMG.JPG", 0), "IMG.JPG");
        assert_eq!(suffixed_name("IMG.JPG", 2), "IMG_2.JPG");
        assert_eq!(suffixed_name(".hidden", 1), ".hidden_1");
        assert_eq!(suffixed_name("a.tar.gz", 1), "a.tar_1.gz");
    }

    #[test]
    fn rejects_traversal() {
        let (dir, loc, files) = setup();
        std::fs::write(dir.path().join("secret"), b"x").unwrap();
        for bad in [
            "../secret",
            "/etc/passwd",
            "2024/../../secret",
            "",
            "a//b",
            "./x",
        ] {
            let l = FileLocation {
                rel_path: bad.into(),
                ..loc.clone()
            };
            assert!(files.open(&l).is_err(), "{bad}");
        }
        // A symlink inside the root pointing outside is not followed out.
        std::os::unix::fs::symlink(dir.path().join("secret"), loc.root.join("link")).unwrap();
        let l = FileLocation {
            rel_path: "link".into(),
            ..loc.clone()
        };
        assert!(files.open(&l).is_err());
        let mut s = String::new();
        files.open(&loc).unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "jpeg");
    }

    #[test]
    fn no_replace_rename_never_overwrites() {
        // The fallback primitive of `move_to_trash` / `restore_from_trash` (used when
        // hard links fail), exercised directly.
        let (dir, loc, _files) = setup();
        std::fs::create_dir_all(dir.path().join("trash/2024/05")).unwrap();
        std::fs::write(dir.path().join("trash/2024/05/IMG.JPG"), b"other").unwrap();
        let src = open_root(&loc.root).unwrap();
        let trash = open_root(&dir.path().join("trash")).unwrap();
        let rel = Path::new("2024/05/IMG.JPG");
        let err = rename_no_replace(&src, rel, &trash, rel).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(dir.path().join("trash/2024/05/IMG.JPG")).unwrap(),
            b"other",
            "existing target untouched"
        );
        assert!(loc.root.join("2024/05/IMG.JPG").exists(), "source kept");
        let free = Path::new("2024/05/IMG_1.JPG");
        rename_no_replace(&src, rel, &trash, free).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("trash/2024/05/IMG_1.JPG")).unwrap(),
            b"jpeg"
        );
        assert!(!loc.root.join("2024/05/IMG.JPG").exists());
        // Paths escaping the roots are refused.
        assert!(rename_no_replace(&trash, free, &src, Path::new("../x.jpg")).is_err());
    }

    #[test]
    fn copy_and_trash_never_overwrite() {
        let (dir, loc, files) = setup();
        assert_eq!(files.copy_beside(&loc).unwrap(), "2024/05/IMG_1.JPG");
        assert_eq!(files.copy_beside(&loc).unwrap(), "2024/05/IMG_2.JPG");
        assert_eq!(files.move_to_trash(&loc).unwrap(), "2024/05/IMG.JPG");
        assert!(!loc.root.join("2024/05/IMG.JPG").exists());
        let again = FileLocation {
            rel_path: "2024/05/IMG_1.JPG".into(),
            ..loc.clone()
        };
        std::fs::rename(
            loc.root.join("2024/05/IMG_1.JPG"),
            loc.root.join("2024/05/IMG.JPG"),
        )
        .unwrap();
        let _ = again;
        assert_eq!(files.move_to_trash(&loc).unwrap(), "2024/05/IMG_1.JPG");
        assert_eq!(
            std::fs::read(dir.path().join("trash/2024/05/IMG.JPG")).unwrap(),
            b"jpeg"
        );
        files
            .remove(&FileLocation {
                rel_path: "2024/05/IMG_2.JPG".into(),
                ..loc.clone()
            })
            .unwrap();
        assert!(!loc.root.join("2024/05/IMG_2.JPG").exists());
    }

    #[test]
    fn failed_restore_leaves_no_library_copy() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, loc, files) = setup();
        assert_eq!(files.move_to_trash(&loc).unwrap(), "2024/05/IMG.JPG");
        // A read-only trash directory: linking out of it works, unlinking does not.
        let trash_dir = dir.path().join("trash/2024/05");
        std::fs::set_permissions(&trash_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = trash_dir.join("probe");
        let enforced = std::fs::write(&probe, b"").is_err();
        let _ = std::fs::remove_file(&probe);
        let r = files.restore_from_trash("2024/05/IMG.JPG", &loc);
        std::fs::set_permissions(&trash_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            // Root ignores directory permissions; nothing to observe.
            return;
        }
        assert!(r.is_err());
        assert!(!loc.root.join("2024/05/IMG.JPG").exists());
        assert_eq!(std::fs::read(trash_dir.join("IMG.JPG")).unwrap(), b"jpeg");
        // A retry once the trash is writable again succeeds.
        files.restore_from_trash("2024/05/IMG.JPG", &loc).unwrap();
        assert_eq!(
            std::fs::read(loc.root.join("2024/05/IMG.JPG")).unwrap(),
            b"jpeg"
        );
        assert!(!trash_dir.join("IMG.JPG").exists());
    }
}
