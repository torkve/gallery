//! `gallery user …`: user administration from the command line (DESIGN.md §12).
//!
//! The commands open `gallery.db` directly (WAL; safe while `serve` runs, because the
//! server keeps no user or session state in memory that these writes could
//! contradict) and go through the same [`gallery_auth::admin`] functions as the
//! `/admin/users` routes, so the same rules hold: the last enabled admin cannot be
//! demoted or disabled, role changes and disabling revoke sessions, every change is
//! written to the audit log (with no acting user). Invitation tokens are printed on
//! the given writer (stdout), never logged.

use std::io::Write;

use gallery_auth::admin::{self, Actor, Invitation};
use gallery_auth::{AuthError, AuthResult};
use gallery_db::Db;
use gallery_types::Timestamp;
use gallery_types::api::PageQuery;
use gallery_types::api::admin::{AdminUser, UpdateUserRequest};

use crate::cli::UserCommand;
use crate::config::Config;

/// Opens the database of `config` (creating it and applying migrations if needed —
/// but never migrating under a running server, see [`crate::instance`]).
fn open(config: &Config, now: Timestamp) -> anyhow::Result<Db> {
    crate::instance::open_for_cli(config, now, 1)
}

fn cli_actor() -> Actor {
    Actor {
        user_id: None,
        ip: None,
    }
}

fn print_invitation(out: &mut dyn Write, username: &str, inv: &Invitation) -> std::io::Result<()> {
    writeln!(
        out,
        "Invitation for {username} (valid until {}):\n\n    {}\n\nRedeem it in the web UI (first-run / invitation setup).",
        inv.expires, inv.token
    )
}

fn print_users(out: &mut dyn Write, users: &[AdminUser]) -> std::io::Result<()> {
    writeln!(
        out,
        "{:>4}  {:<24} {:<7} {:<9} {:>8} {:<8} {:<4} {:>7}",
        "ID", "USERNAME", "ROLE", "STATE", "PASSKEYS", "PASSWORD", "TOTP", "DEVICES"
    )?;
    for u in users {
        let state = match (u.enrolled, u.disabled) {
            (_, true) => "disabled",
            (false, false) => "invited",
            (true, false) => "active",
        };
        writeln!(
            out,
            "{:>4}  {:<24} {:<7} {:<9} {:>8} {:<8} {:<4} {:>7}",
            u.user.id,
            u.user.username,
            u.user.role,
            state,
            u.passkey_count,
            if u.has_password { "yes" } else { "no" },
            if u.totp_enabled { "yes" } else { "no" },
            u.device_count
        )?;
    }
    Ok(())
}

fn update(
    db: &Db,
    username: String,
    req: UpdateUserRequest,
    now: Timestamp,
) -> AuthResult<AdminUser> {
    db.write_blocking(move |tx| {
        let u = admin::find(tx, &username)?;
        let u = admin::update_user(tx, &cli_actor(), u.id, &req, now)?;
        admin::admin_user(tx, &u)
    })
}

/// Runs `cmd` against the database of `config`, writing results to `out`.
pub fn run(
    config: &Config,
    cmd: UserCommand,
    now: Timestamp,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let db = open(config, now)?;
    match cmd {
        UserCommand::List => {
            let mut all = Vec::new();
            let mut cursor = None;
            loop {
                let q = PageQuery {
                    limit: Some(500),
                    cursor: cursor.take(),
                };
                let page = db.write_blocking(move |tx| admin::list_users(tx, &q))?;
                all.extend(page.items);
                match page.next {
                    Some(c) => cursor = Some(c),
                    None => break,
                }
            }
            print_users(out, &all)?;
        }
        UserCommand::Add {
            username,
            role,
            display_name,
        } => {
            let display = display_name.unwrap_or_else(|| username.clone());
            let (user, inv) = db.write_blocking(move |tx| {
                admin::create_user(tx, &cli_actor(), &username, &display, role, now)
            })?;
            writeln!(out, "Created {} ({}).", user.username, user.role)?;
            print_invitation(out, &user.username, &inv)?;
        }
        UserCommand::SetRole { username, role } => {
            let u = update(
                &db,
                username,
                UpdateUserRequest {
                    role: Some(role),
                    ..UpdateUserRequest::default()
                },
                now,
            )?;
            writeln!(
                out,
                "{} is now {} (sessions revoked).",
                u.user.username, u.user.role
            )?;
        }
        UserCommand::Disable { username } => {
            let u = update(
                &db,
                username,
                UpdateUserRequest {
                    disabled: Some(true),
                    ..UpdateUserRequest::default()
                },
                now,
            )?;
            writeln!(
                out,
                "{} is disabled (sessions revoked, devices blocked).",
                u.user.username
            )?;
        }
        UserCommand::Enable { username } => {
            let u = update(
                &db,
                username,
                UpdateUserRequest {
                    disabled: Some(false),
                    ..UpdateUserRequest::default()
                },
                now,
            )?;
            writeln!(out, "{} is enabled.", u.user.username)?;
        }
        UserCommand::Reset { username } => {
            // The same cleanup as an unpairing (reference faces and their seeds, person
            // links, upload tokens), in the transaction that revokes the devices.
            let (name, inv, paths) = db.write_blocking(move |tx| {
                let u = admin::find(tx, &username)?;
                let mut paths = Vec::new();
                for d in gallery_auth::store::devices::list(tx, u.id)? {
                    paths.extend(
                        crate::phone_people::forget_device_rows(tx, d.id, now)
                            .map_err(AuthError::from)?,
                    );
                }
                let inv = admin::reset_user(tx, &cli_actor(), u.id, now)?;
                Ok::<_, AuthError>((u.username, inv, paths))
            })?;
            let companions = crate::ingest_setup::companions_dir(config);
            crate::phone_people::remove_reference_files(&companions, &paths);
            writeln!(
                out,
                "Credentials of {name} were wiped; sessions and devices revoked."
            )?;
            print_invitation(out, &name, &inv)?;
        }
        UserCommand::Invite { username } => {
            let (name, inv) = db.write_blocking(move |tx| {
                let u = admin::find(tx, &username)?;
                let inv = admin::reinvite(tx, &cli_actor(), u.id, now)?;
                Ok::<_, AuthError>((u.username, inv))
            })?;
            print_invitation(out, &name, &inv)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use gallery_types::Role;

    use super::*;

    fn run_ok(config: &Config, cmd: UserCommand) -> String {
        let mut out = Vec::new();
        run(
            config,
            cmd,
            Timestamp::from_unix_secs(1_715_938_200),
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn token_of(output: &str) -> String {
        output
            .lines()
            .map(str::trim)
            .find(|l| l.len() == 39 && l.chars().filter(|c| *c == '-').count() == 7)
            .expect("an invitation token line")
            .to_owned()
    }

    #[test]
    fn add_list_set_role_disable_enable_reset_invite() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_tests(dir.path());
        let out = run_ok(
            &config,
            UserCommand::Add {
                username: "anna".into(),
                role: Role::Admin,
                display_name: Some("Анна".into()),
            },
        );
        let first = token_of(&out);
        let list = run_ok(&config, UserCommand::List);
        assert!(list.contains("anna") && list.contains("invited"), "{list}");

        // A pending user can get a new invitation; the old token stops working.
        let out = run_ok(
            &config,
            UserCommand::Invite {
                username: "ANNA".into(),
            },
        );
        assert_ne!(token_of(&out), first);

        run_ok(
            &config,
            UserCommand::Add {
                username: "ivan".into(),
                role: Role::Viewer,
                display_name: None,
            },
        );
        let out = run_ok(
            &config,
            UserCommand::SetRole {
                username: "ivan".into(),
                role: Role::Editor,
            },
        );
        assert!(out.contains("ivan is now editor"), "{out}");
        run_ok(
            &config,
            UserCommand::Disable {
                username: "ivan".into(),
            },
        );
        let list = run_ok(&config, UserCommand::List);
        assert!(
            list.lines()
                .any(|l| l.contains("ivan") && l.contains("disabled")),
            "{list}"
        );
        run_ok(
            &config,
            UserCommand::Enable {
                username: "ivan".into(),
            },
        );
        let out = run_ok(
            &config,
            UserCommand::Reset {
                username: "ivan".into(),
            },
        );
        token_of(&out);

        let mut sink = Vec::new();
        let unknown = run(
            &config,
            UserCommand::Disable {
                username: "nobody".into(),
            },
            Timestamp::from_unix_secs(1_715_938_200),
            &mut sink,
        );
        assert!(unknown.is_err());

        // The audit log records the CLI changes.
        let db = open(&config, Timestamp::from_unix_secs(1_715_938_201)).unwrap();
        let actions: Vec<String> = db
            .write_blocking(|tx| {
                let mut stmt = tx.prepare("SELECT action FROM audit_log ORDER BY id")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, AuthError>(rows)
            })
            .unwrap();
        for a in [
            "invitation_reissued",
            "user_created",
            "role_changed",
            "user_disabled",
            "user_enabled",
            "user_reset",
        ] {
            assert!(
                actions.iter().any(|x| x == a),
                "{a} missing from {actions:?}"
            );
        }
    }
}
