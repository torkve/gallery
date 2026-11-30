//! File locations: `--path-map` prefix rewrites, splitting into library root + relative
//! path, extra roots for files outside every root, and the on-disk existence check.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use shotwell_import::MediaPath;

/// A path prefix rewrite (`--path-map FROM=TO`): Shotwell recorded `FROM/...`, the
/// file is at `TO/...` on this server. Prefixes match whole path components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMapping {
    /// Prefix as stored in Shotwell's database.
    pub from: PathBuf,
    /// Prefix on this server.
    pub to: PathBuf,
}

impl FromStr for PathMapping {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (from, to) = s
            .split_once('=')
            .ok_or_else(|| format!("path map {s:?} is not FROM=TO"))?;
        let mapping = PathMapping {
            from: PathBuf::from(from),
            to: PathBuf::from(to),
        };
        mapping.validate()?;
        Ok(mapping)
    }
}

impl PathMapping {
    /// Both sides must be absolute paths without `.`/`..` components.
    pub fn validate(&self) -> Result<(), String> {
        for p in [&self.from, &self.to] {
            if !is_clean_absolute(p) {
                return Err(format!(
                    "path map side {} must be an absolute path without '.' or '..'",
                    p.display()
                ));
            }
        }
        Ok(())
    }
}

fn is_clean_absolute(p: &Path) -> bool {
    p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// Kind of root a file was placed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootChoice {
    /// One of the configured library roots.
    Library,
    /// The file's own directory, registered as an extra (companion) root.
    Extra,
}

/// Where one Shotwell file lives on this server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPath {
    /// The path as Shotwell stored it (lossy text, for reports).
    pub original: String,
    /// After the path map (exact bytes).
    pub mapped: PathBuf,
    /// Root directory (UTF-8, absolute).
    pub root: String,
    /// Which kind of root.
    pub root_choice: RootChoice,
    /// Relative path below `root` (UTF-8; bytes that are not UTF-8 are written `\xNN`).
    pub rel: String,
    /// Last component of `rel`.
    pub file_name: String,
    /// The stored name was not valid UTF-8 (`rel` is an escaped stand-in that does not
    /// name a real file, so the item is offline).
    pub non_utf8: bool,
    /// The file exists (and is reachable under `rel`).
    pub exists: bool,
    /// Why the existence check failed with something other than "not found".
    pub stat_error: Option<String>,
}

/// Resolves Shotwell paths against the configured roots and path map.
#[derive(Debug, Clone)]
pub(crate) struct Resolver {
    roots: Vec<PathBuf>,
    map: Vec<PathMapping>,
}

impl Resolver {
    /// `roots` must be clean absolute UTF-8 paths (checked by the caller).
    pub fn new(roots: &[PathBuf], map: &[PathMapping]) -> Self {
        let mut roots = roots.to_vec();
        // Longest (most specific) first.
        roots.sort_by_key(|r| std::cmp::Reverse(r.components().count()));
        let mut map = map.to_vec();
        map.sort_by_key(|m| std::cmp::Reverse(m.from.components().count()));
        Self { roots, map }
    }

    /// Applies the most specific matching path map entry.
    pub fn map_path(&self, p: &Path) -> PathBuf {
        for m in &self.map {
            if let Ok(rest) = p.strip_prefix(&m.from) {
                return if rest.as_os_str().is_empty() {
                    m.to.clone()
                } else {
                    m.to.join(rest)
                };
            }
        }
        p.to_path_buf()
    }

    /// Resolves one file and checks whether it exists. `Err` when the stored path is
    /// unusable (not absolute, `..`, no file name).
    pub fn resolve(&self, p: &MediaPath) -> Result<ResolvedPath, String> {
        let original = p.display_lossy();
        if !is_clean_absolute(p.as_path()) {
            return Err("path is not absolute or contains '.' / '..'".to_owned());
        }
        let mapped = self.map_path(p.as_path());
        let (root, root_choice, rel_path) = match self
            .roots
            .iter()
            .find_map(|r| mapped.strip_prefix(r).ok().map(|rest| (r, rest)))
        {
            Some((root, rest)) if !rest.as_os_str().is_empty() => {
                (root.clone(), RootChoice::Library, rest.to_path_buf())
            }
            _ => {
                let parent = mapped
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .ok_or_else(|| "path has no parent directory".to_owned())?;
                let name = mapped
                    .file_name()
                    .ok_or_else(|| "path has no file name".to_owned())?;
                (parent.to_path_buf(), RootChoice::Extra, PathBuf::from(name))
            }
        };
        let (root_text, root_lossy) = escape_path(&root);
        let (rel, rel_lossy) = escape_path(&rel_path);
        let rel = rel.trim_start_matches('/').to_owned();
        if rel.is_empty() {
            return Err("path has no file name".to_owned());
        }
        let file_name = rel.rsplit('/').next().unwrap_or(&rel).to_owned();
        let non_utf8 = root_lossy || rel_lossy || !p.is_utf8;
        // Checked beneath the root, as the server later opens it: a symlink leaving
        // the root is not an online file.
        let loc = crate::files::FileLocation {
            root: root.clone(),
            rel_path: rel.clone(),
        };
        let (exists, stat_error) = match crate::files::is_file_beneath(&loc) {
            Ok(file) => (file, (!file).then(|| "not a regular file".to_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, None),
            Err(e) if non_utf8 => (false, Some(e.to_string())),
            Err(e) => (
                false,
                Some(format!("not readable beneath {root_text}: {e}")),
            ),
        };
        Ok(ResolvedPath {
            original,
            mapped,
            root: root_text,
            root_choice,
            rel,
            file_name,
            non_utf8,
            exists: exists && !non_utf8,
            stat_error,
        })
    }
}

/// The path as UTF-8 text, invalid bytes written as `\xNN`; `true` when anything had
/// to be escaped.
fn escape_path(p: &Path) -> (String, bool) {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = p.as_os_str().as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut lossy = false;
        for chunk in bytes.utf8_chunks() {
            out.push_str(chunk.valid());
            for b in chunk.invalid() {
                lossy = true;
                out.push_str(&format!("\\x{b:02X}"));
            }
        }
        (out, lossy)
    }
    #[cfg(not(unix))]
    {
        match p.to_str() {
            Some(s) => (s.to_owned(), false),
            None => (p.to_string_lossy().into_owned(), true),
        }
    }
}

/// Collects the extra roots a set of resolved paths needs.
pub(crate) fn extra_roots<'a>(paths: impl Iterator<Item = &'a ResolvedPath>) -> Vec<String> {
    paths
        .filter(|p| p.root_choice == RootChoice::Extra)
        .map(|p| p.root.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Drops every directory that lies inside another one of the set.
pub(crate) fn minimal_roots(dirs: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // Sorted input: an ancestor sorts before its descendants.
    for d in dirs {
        if !out.iter().any(|r| Path::new(&d).starts_with(r)) {
            out.push(d);
        }
    }
    out
}

/// Re-splits a path outside the library roots against the extra root that contains it.
pub(crate) fn rebase_extra(p: &mut ResolvedPath, roots: &[String]) {
    if p.root_choice != RootChoice::Extra || p.non_utf8 {
        return;
    }
    let Some(text) = p.mapped.to_str() else {
        return;
    };
    let full = Path::new(text);
    if let Some((root, rest)) = roots
        .iter()
        .find_map(|r| full.strip_prefix(r).ok().map(|rest| (r, rest)))
        && let Some(rel) = rest.to_str().filter(|s| !s.is_empty())
    {
        p.root = root.clone();
        p.rel = rel.to_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp(s: &str) -> MediaPath {
        MediaPath::from_bytes(s.as_bytes())
    }

    #[test]
    fn mapping_parses_and_rejects() {
        let m: PathMapping = "/home/u/Pictures=/srv/photos".parse().unwrap();
        assert_eq!(m.from, PathBuf::from("/home/u/Pictures"));
        assert_eq!(m.to, PathBuf::from("/srv/photos"));
        assert!("nope".parse::<PathMapping>().is_err());
        assert!("rel=/abs".parse::<PathMapping>().is_err());
        assert!("/a=/b/../c".parse::<PathMapping>().is_err());
    }

    #[test]
    fn most_specific_map_and_root_win() {
        let r = Resolver::new(
            &[PathBuf::from("/srv"), PathBuf::from("/srv/photos")],
            &[
                "/home/u=/srv/other".parse().unwrap(),
                "/home/u/Pictures=/srv/photos".parse().unwrap(),
            ],
        );
        let p = r.resolve(&mp("/home/u/Pictures/2020/a.jpg")).unwrap();
        assert_eq!(p.mapped, PathBuf::from("/srv/photos/2020/a.jpg"));
        assert_eq!(
            (p.root.as_str(), p.rel.as_str()),
            ("/srv/photos", "2020/a.jpg")
        );
        assert_eq!(p.root_choice, RootChoice::Library);
        assert_eq!(p.file_name, "a.jpg");
        // Component-wise prefixes: /home/user is not below /home/u.
        let q = r.resolve(&mp("/home/user/x.jpg")).unwrap();
        assert_eq!(q.root_choice, RootChoice::Extra);
        assert_eq!((q.root.as_str(), q.rel.as_str()), ("/home/user", "x.jpg"));
        assert!(!q.exists);
    }

    #[test]
    fn nested_extra_roots_collapse() {
        let roots = minimal_roots(vec!["/a".into(), "/a/x".into(), "/ab".into()]);
        assert_eq!(roots, vec!["/a".to_owned(), "/ab".to_owned()]);
        let r = Resolver::new(&[PathBuf::from("/srv/photos")], &[]);
        let mut p = r.resolve(&mp("/a/x/1.jpg")).unwrap();
        assert_eq!((p.root.as_str(), p.rel.as_str()), ("/a/x", "1.jpg"));
        rebase_extra(&mut p, &roots);
        assert_eq!((p.root.as_str(), p.rel.as_str()), ("/a", "x/1.jpg"));
    }

    #[test]
    fn files_are_checked_beneath_their_root() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("photos");
        std::fs::create_dir_all(root.join("2020")).unwrap();
        std::fs::write(root.join("2020/a.jpg"), b"x").unwrap();
        std::fs::write(base.join("outside.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(base.join("outside.jpg"), root.join("2020/link.jpg")).unwrap();
        std::os::unix::fs::symlink("a.jpg", root.join("2020/inner.jpg")).unwrap();
        let r = Resolver::new(std::slice::from_ref(&root), &[]);
        let at = |name: &str| {
            r.resolve(&mp(&format!("{}/2020/{name}", root.display())))
                .unwrap()
        };
        assert!(at("a.jpg").exists);
        assert!(at("inner.jpg").exists, "a symlink within the root");
        let escaped = at("link.jpg");
        assert!(
            !escaped.exists && escaped.stat_error.is_some(),
            "{escaped:?}"
        );
        let missing = at("gone.jpg");
        assert!(!missing.exists && missing.stat_error.is_none());
    }

    #[test]
    fn unusable_and_non_utf8_paths() {
        let r = Resolver::new(&[PathBuf::from("/srv/photos")], &[]);
        assert!(r.resolve(&mp("relative.jpg")).is_err());
        assert!(r.resolve(&mp("/srv/photos/../etc/passwd")).is_err());
        assert!(
            r.resolve(&mp("/srv/photos"))
                .is_ok_and(|p| p.root_choice == RootChoice::Extra)
        );
        let bad = MediaPath::from_bytes(b"/srv/photos/misc/bad-\xff.jpg");
        let p = r.resolve(&bad).unwrap();
        assert!(p.non_utf8 && !p.exists);
        assert_eq!(p.rel, "misc/bad-\\xFF.jpg");
    }
}
