//! The `gallery` command line (DESIGN.md §12).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use gallery_types::Role;

use crate::config::Config;

/// Home photo server.
#[derive(Debug, Parser)]
#[command(name = "gallery", version, about)]
pub struct Cli {
    /// Configuration file.
    #[arg(
        long,
        short,
        global = true,
        env = "GALLERY_CONFIG",
        default_value = "/etc/gallery/gallery.toml"
    )]
    pub config: PathBuf,
    /// Command.
    #[command(subcommand)]
    pub command: Command,
}

/// Top-level commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the HTTP server.
    Serve,
    /// Import a Shotwell library (reads a copy of photo.db; never writes to it).
    ImportShotwell {
        /// Path of the photo.db copy (default: `import.shotwell_db`).
        #[arg(long)]
        db: Option<PathBuf>,
        /// Print the full report without touching gallery.db.
        #[arg(long)]
        dry_run: bool,
        /// Path prefix rewrite `FROM=TO` (repeatable).
        #[arg(long = "path-map", value_name = "FROM=TO")]
        path_map: Vec<String>,
        /// IANA zone the Shotwell library was kept in (default:
        /// `import.shotwell_timezone`; required one way or the other).
        #[arg(long)]
        timezone: Option<String>,
        /// Also write the full report as JSON to this file.
        #[arg(long, value_name = "FILE")]
        report: Option<PathBuf>,
    },
    /// Import files or directories into the library.
    Import {
        /// Files or directories.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Manage users.
    User {
        /// Subcommand.
        #[command(subcommand)]
        command: UserCommand,
    },
    /// Manage face-recognition models.
    Models {
        /// Subcommand.
        #[command(subcommand)]
        command: ModelsCommand,
    },
    /// Take an online database snapshot now.
    Backup {
        /// Destination directory (default: `backup.dir`).
        #[arg(long)]
        dest: Option<PathBuf>,
    },
    /// Inspect and control background jobs.
    Jobs {
        /// Subcommand.
        #[command(subcommand)]
        command: JobsCommand,
    },
    /// Manage library roots (e.g. after moving the library).
    Root {
        /// Subcommand.
        #[command(subcommand)]
        command: RootCommand,
    },
    /// Import people exported from a macOS Photos library (experimental).
    ApplePeople {
        /// Subcommand.
        #[command(subcommand)]
        command: ApplePeopleCommand,
    },
    /// Generate docs/API.md and docs/api-examples/ from the DTOs.
    GenApiDocs {
        /// Output directory.
        #[arg(long, default_value = "docs")]
        out: PathBuf,
    },
    /// Sandboxed media worker (spawned by the server; speaks the worker protocol on
    /// stdin/stdout).
    #[command(hide = true)]
    MediaWorker,
}

/// `gallery user …`.
#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// List users.
    List,
    /// Create a user and print an invitation token.
    Add {
        /// Login name.
        username: String,
        /// Role.
        #[arg(long, default_value = "viewer")]
        role: Role,
        /// Display name (default: the username).
        #[arg(long)]
        display_name: Option<String>,
    },
    /// Change a user's role.
    SetRole {
        /// Login name.
        username: String,
        /// New role.
        role: Role,
    },
    /// Disable a user (revokes sessions; devices stop working while disabled).
    Disable {
        /// Login name.
        username: String,
    },
    /// Re-enable a user.
    Enable {
        /// Login name.
        username: String,
    },
    /// Wipe a user's credentials (passkeys, password, TOTP, recovery codes), revoke
    /// sessions and devices, and print a new invitation token. Recovers a user — even
    /// the only admin — who lost every factor.
    Reset {
        /// Login name.
        username: String,
    },
    /// Print a new invitation token for a user who has not enrolled yet.
    Invite {
        /// Login name.
        username: String,
    },
}

/// `gallery models …`.
#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    /// Download the configured models (or `--model` ids) and verify their pinned
    /// SHA-256. The only network access of face recognition.
    Fetch {
        /// Target directory (default: `faces.models_dir`).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Catalogue id to fetch instead of the configured models (repeatable).
        #[arg(long)]
        model: Vec<String>,
    },
    /// Check the configured models' files against their pinned SHA-256.
    Verify {
        /// Directory (default: `faces.models_dir`).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// List the model catalogue with licences and local state.
    List {
        /// Directory (default: `faces.models_dir`).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

/// `gallery jobs …`.
#[derive(Debug, Subcommand)]
pub enum JobsCommand {
    /// Summary per kind, or the jobs matching the filters.
    List {
        /// Filter by state.
        #[arg(long)]
        state: Option<String>,
        /// Filter by kind.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Re-queue failed jobs (all of a kind, or one id; one id may also be cancelled).
    Retry {
        /// Job id.
        #[arg(long, conflicts_with = "kind")]
        id: Option<i64>,
        /// Kind.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Cancel a queued job.
    Cancel {
        /// Job id.
        id: i64,
    },
    /// Run the library-tree reconcile now (picked up by a running server within a
    /// minute).
    Reconcile,
}

/// `gallery root …`.
#[derive(Debug, Subcommand)]
pub enum RootCommand {
    /// List registered roots.
    List,
    /// Re-point a root (and the roots nested below it) to a new path after the files
    /// were moved, so they are not re-imported. Stop the server first.
    Move {
        /// Path the root is registered under now.
        old: PathBuf,
        /// Path the files are at now.
        new: PathBuf,
    },
}

/// `gallery apple-people …`.
#[derive(Debug, Subcommand)]
pub enum ApplePeopleCommand {
    /// EXPERIMENTAL: map person names and face regions from the JSON written by
    /// `ios/tools/ApplePeopleExport` onto this library (docs/APPLE-PEOPLE.md).
    Import {
        /// The export file (`format: gallery-apple-people/v0-experimental`).
        export: PathBuf,
        /// Report what would happen without writing.
        #[arg(long)]
        dry_run: bool,
        /// Also match assets by a unique original file name.
        #[arg(long)]
        match_filename: bool,
        /// The export's face centre y counts from the top (default: from the bottom).
        #[arg(long)]
        y_origin_top: bool,
    },
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("GALLERY_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Colour only on a terminal: journald, files and the media worker's pipe (whose
    // lines the server forwards into its own log) get plain text.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .try_init();
}

/// Loads the configuration and runs `f` with stdout; errors end the process with
/// status 1 (`gallery <name>: …` on stderr).
fn with_config(
    path: &std::path::Path,
    name: &str,
    f: impl FnOnce(&Config, &mut dyn std::io::Write) -> anyhow::Result<()>,
) -> ExitCode {
    let config = match Config::load(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gallery: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut stdout = std::io::stdout().lock();
    match f(&config, &mut stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gallery {name}: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Parses arguments and runs the command.
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    init_tracing();
    match cli.command {
        Command::GenApiDocs { out } => match crate::docs::write(&out) {
            Ok(files) => {
                eprintln!("wrote {files} files to {}", out.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("gallery gen-api-docs: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Serve => {
            let config = match Config::load(&cli.config) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("gallery: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("gallery: cannot start runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match runtime.block_on(crate::serve::serve(config)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("gallery serve: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::ImportShotwell {
            db,
            dry_run,
            path_map,
            timezone,
            report,
        } => with_config(&cli.config, "import-shotwell", |config, out| {
            let args = crate::shotwell_cli::ImportArgs {
                db,
                dry_run,
                path_map,
                timezone,
                report,
            };
            crate::shotwell_cli::run(config, &args, gallery_types::Timestamp::now(), out)
                .map(|_| ())
        }),
        Command::Import { paths } => with_config(&cli.config, "import", |config, out| {
            let failed = crate::ops_cli::import(config, &paths, out)?;
            if failed > 0 {
                anyhow::bail!("{failed} file(s) not imported");
            }
            Ok(())
        }),
        Command::User { command } => {
            let config = match Config::load(&cli.config) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("gallery: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut stdout = std::io::stdout().lock();
            match crate::user_cli::run(
                &config,
                command,
                gallery_types::Timestamp::now(),
                &mut stdout,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("gallery user: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Models { command } => with_config(&cli.config, "models", |config, out| {
            crate::faces_setup::run_models(config, command, out)
        }),
        Command::Backup { dest } => with_config(&cli.config, "backup", |config, out| {
            crate::ops_cli::backup(config, dest, out)
        }),
        Command::Jobs { command } => with_config(&cli.config, "jobs", |config, out| {
            crate::ops_cli::jobs(config, command, out)
        }),
        Command::Root { command } => with_config(&cli.config, "root", |config, out| {
            crate::ops_cli::root(config, command, out)
        }),
        Command::ApplePeople { command } => {
            with_config(&cli.config, "apple-people", |config, out| {
                crate::faces_setup::run_apple_people(config, command, out)
            })
        }
        Command::MediaWorker => gallery_media::worker::main(),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_subcommands() {
        let cli = Cli::try_parse_from([
            "gallery",
            "--config",
            "/tmp/g.toml",
            "import-shotwell",
            "--dry-run",
            "--path-map",
            "/home/u/Pictures=/srv/photos",
            "--timezone",
            "Europe/Moscow",
            "--report",
            "/tmp/r.json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::ImportShotwell { ref timezone, ref report, .. }
                if timezone.as_deref() == Some("Europe/Moscow") && report.is_some()
        ));
        assert!(
            matches!(cli.command, Command::ImportShotwell { dry_run: true, ref path_map, .. } if path_map.len() == 1)
        );
        let cli =
            Cli::try_parse_from(["gallery", "user", "add", "ivan", "--role", "editor"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::User {
                command: UserCommand::Add {
                    role: Role::Editor,
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from(["gallery", "user", "add", "ivan", "--role", "root"]).is_err());
        assert!(Cli::try_parse_from(["gallery", "import"]).is_err());
    }
}
