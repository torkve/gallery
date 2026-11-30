//! Showing the first-run setup token to the operator (DESIGN.md §10 "Bootstrap").
//!
//! The token creates the first admin, so it must reach the person starting the server
//! and nobody else, and it must not stay in a log:
//!
//! * when the process has a **controlling terminal** (`gallery serve` started by hand,
//!   `docker run -it`), it is written once to `/dev/tty` — not to stdout, which may be
//!   redirected into a log file;
//! * otherwise (systemd, where stdout is the journal readable by the `adm` /
//!   `systemd-journal` groups) it is written to `<data_dir>/setup-token`, created with
//!   mode 0600, and only that path is logged. The file is readable only by the service
//!   user, who can write `gallery.db` and therefore is admin already, so it exposes
//!   nothing new. It is removed at the next start once setup is complete.
//!
//! Either way the token expires after
//! [`gallery_auth::service::SETUP_TOKEN_TTL`]; a restart issues a new one.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The file the token is written to when there is no terminal.
pub fn token_file(data_dir: &Path) -> PathBuf {
    data_dir.join("setup-token")
}

fn message(token: &str) -> String {
    let minutes = gallery_auth::service::SETUP_TOKEN_TTL.as_secs() / 60;
    format!(
        "\nFirst-run setup: no admin exists yet. Open the web UI and use this one-time setup token \
         (valid for {minutes} minutes; restart the server for a new one):\n\n    {token}\n\n"
    )
}

/// Shows `token` to the operator: on the controlling terminal if there is one, else in
/// a 0600 file under `data_dir` whose path is logged.
pub fn deliver(token: &str, data_dir: &Path) {
    let path = token_file(data_dir);
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty")
        && tty.write_all(message(token).as_bytes()).is_ok()
    {
        remove(&path);
        tracing::info!("first-run setup: the setup token was shown on the controlling terminal");
        return;
    }
    match write_private(&path, &message(token)) {
        Ok(()) => tracing::warn!(
            path = %path.display(),
            "first-run setup: no admin exists yet; the one-time setup token is in this file \
             (mode 0600, readable by the service user only)"
        ),
        Err(e) => tracing::error!(
            path = %path.display(),
            error = %e,
            "first-run setup: cannot write the setup token file; run `gallery user add <name> \
             --role admin` to create the first admin with an invitation instead"
        ),
    }
}

/// Setup is complete: removes a token file left by an earlier start.
pub fn clear(data_dir: &Path) {
    remove(&token_file(data_dir));
}

fn remove(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "removing the setup token file failed");
    }
}

/// Writes `text` to a new file at `path` with mode 0600 (independent of the umask),
/// replacing an earlier one. `create_new` (`O_CREAT | O_EXCL`) never follows a
/// symlink planted at the path.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn token_file_is_private_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = token_file(dir.path());
        write_private(&path, "one").unwrap();
        write_private(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        clear(dir.path());
        assert!(!path.exists());
        clear(dir.path());
    }

    #[test]
    fn token_file_never_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        let path = token_file(dir.path());
        std::os::unix::fs::symlink(&target, &path).unwrap();
        // The link itself is replaced, the target never written.
        write_private(&path, "x").unwrap();
        assert!(!target.exists());
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
