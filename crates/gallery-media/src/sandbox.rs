//! Sandbox the media worker applies to itself (DESIGN.md §3.3), inherited by the
//! ffmpeg/ffprobe processes it spawns:
//!
//! * `RLIMIT_AS`, `RLIMIT_CPU` (soft; the hard limit is a few seconds higher so the
//!   process gets `SIGXCPU` first), `RLIMIT_CORE = 0`, `RLIMIT_NOFILE`;
//! * `PR_SET_NO_NEW_PRIVS`;
//! * Landlock: read-only on the configured inputs, read + execute on the system
//!   directories ffmpeg needs (not `/etc`: only the few files listed in [`ETC_FILES`]
//!   are readable there), full access only beneath the output dir; no TCP bind or
//!   connect (Landlock ABI ≥ 4); abstract-socket and signal scoping (ABI ≥ 6);
//!   connecting to UNIX sockets in the file system (ABI ≥ 9). The newest ABI the
//!   crate knows is requested best-effort;
//! * seccomp: a deny-list returning `EPERM` for `socket()` in every family (no
//!   network and no D-Bus/Docker sockets, also on kernels without Landlock
//!   networking), for `clone()` creating namespaces, and for kernel-attack-surface
//!   syscalls (ptrace, bpf, mount and the new mount API, io_uring, …); `clone3` gets
//!   `ENOSYS` (its flags live in memory where seccomp cannot inspect them; libc then
//!   falls back to `clone`).
//!
//! Each layer degrades gracefully: what the kernel lacks is reported in
//! [`SandboxReport::warnings`] and logged, never fatal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What to restrict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    /// Read-only trees (library roots, staging, development files).
    pub read_paths: Vec<PathBuf>,
    /// The only writable tree.
    pub write_dir: PathBuf,
    /// `RLIMIT_AS` in MiB.
    pub memory_mb: Option<u64>,
    /// `RLIMIT_CPU` in seconds. The worker retires itself after using half of it, so
    /// the limit only ever ends a runaway request.
    pub cpu_secs: Option<u64>,
    /// `RLIMIT_NOFILE`.
    pub max_open_files: Option<u64>,
    /// Apply Landlock.
    pub landlock: bool,
    /// Apply the seccomp filter.
    pub seccomp: bool,
}

impl SandboxPolicy {
    /// Everything on, with the given paths and limits.
    pub fn new(
        read_paths: Vec<PathBuf>,
        write_dir: PathBuf,
        memory_mb: u64,
        cpu_secs: u64,
    ) -> Self {
        Self {
            read_paths,
            write_dir,
            memory_mb: Some(memory_mb),
            cpu_secs: Some(cpu_secs),
            max_open_files: Some(256),
            landlock: true,
            seccomp: true,
        }
    }
}

/// Landlock enforcement achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LandlockState {
    /// Every requested restriction is enforced.
    Full,
    /// Some restrictions are missing on this kernel (e.g. networking before ABI 4).
    Partial,
    /// Landlock is unavailable.
    #[default]
    None,
    /// Disabled by the policy.
    Disabled,
}

/// What [`apply`] achieved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SandboxReport {
    /// Landlock state.
    pub landlock: LandlockState,
    /// Seccomp filter installed.
    pub seccomp: bool,
    /// Resource limits set.
    pub rlimits: bool,
    /// `no_new_privs` set.
    pub no_new_privs: bool,
    /// Missing protections.
    pub warnings: Vec<String>,
}

/// System locations ffmpeg and the dynamic loader need (read + execute).
const SYSTEM_PATHS: &[&str] = &["/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin"];

/// The only files under `/etc` the worker and its ffmpeg/ffprobe children may read
/// (read-only), measured with `strace -f -e trace=openat` on ffmpeg/ffprobe probes and
/// transcodes: the dynamic loader's cache and preload list, the configuration probes
/// of libgcrypt / GnuTLS / libselinux that ffmpeg's libraries make at start-up, and
/// the local time zone. Everything else there — `gallery.toml`, a TLS key, a
/// `pepper_file`, `/etc/shadow`-style secrets — stays unreadable to a compromised
/// decoder. Missing files are skipped.
const ETC_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.preload",
    "/etc/gcrypt/fips_enabled",
    "/etc/gcrypt/hwf.deny",
    "/etc/gnutls/config",
    "/etc/selinux/config",
    "/etc/localtime",
];

/// Applies `policy` to the calling process. `exec_paths` are extra executables (the
/// resolved ffmpeg/ffprobe) whose directories need read + execute access.
pub fn apply(policy: &SandboxPolicy, exec_paths: &[PathBuf]) -> SandboxReport {
    let mut r = SandboxReport::default();
    r.rlimits = set_rlimits(policy, &mut r.warnings);
    match rustix::thread::set_no_new_privs(true) {
        Ok(()) => r.no_new_privs = true,
        Err(e) => r.warnings.push(format!("no_new_privs: {e}")),
    }
    r.landlock = if policy.landlock {
        landlock_restrict(policy, exec_paths, &mut r.warnings)
    } else {
        LandlockState::Disabled
    };
    if policy.seccomp {
        match seccomp_filter() {
            Ok(()) => r.seccomp = true,
            Err(e) => r.warnings.push(format!("seccomp: {e}")),
        }
    }
    for w in &r.warnings {
        tracing::warn!("media worker sandbox: {w}");
    }
    r
}

fn set_rlimits(policy: &SandboxPolicy, warnings: &mut Vec<String>) -> bool {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let mut ok = true;
    let mut set = |res: Resource, name: &str, cur: u64, max: u64| {
        if let Err(e) = setrlimit(
            res,
            Rlimit {
                current: Some(cur),
                maximum: Some(max),
            },
        ) {
            warnings.push(format!("{name}: {e}"));
            ok = false;
        }
    };
    if let Some(mb) = policy.memory_mb {
        let b = mb.saturating_mul(1 << 20);
        set(Resource::As, "RLIMIT_AS", b, b);
    }
    if let Some(s) = policy.cpu_secs {
        set(Resource::Cpu, "RLIMIT_CPU", s, s.saturating_add(5));
    }
    set(Resource::Core, "RLIMIT_CORE", 0, 0);
    if let Some(n) = policy.max_open_files {
        set(Resource::Nofile, "RLIMIT_NOFILE", n, n);
    }
    ok
}

fn landlock_restrict(
    policy: &SandboxPolicy,
    exec_paths: &[PathBuf],
    warnings: &mut Vec<String>,
) -> LandlockState {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        Scope, path_beneath_rules,
    };
    let abi = ABI::V10;
    let read_exec = AccessFs::from_read(abi);
    let read_only = read_exec & !AccessFs::Execute;
    let all = AccessFs::from_all(abi);
    let mut exec_dirs: Vec<PathBuf> = SYSTEM_PATHS.iter().map(PathBuf::from).collect();
    // Both the configured and the symlink-resolved location of each binary.
    let candidates = exec_paths
        .iter()
        .flat_map(|p| [Some(p.clone()), std::fs::canonicalize(p).ok()])
        .flatten();
    for p in candidates {
        if let Some(d) = p.parent()
            && !SYSTEM_PATHS.iter().any(|s| d.starts_with(s))
            && !exec_dirs.iter().any(|e| e == d)
        {
            exec_dirs.push(d.to_path_buf());
        }
    }
    let result = (|| -> Result<_, landlock::RulesetError> {
        Ruleset::default()
            .handle_access(all)?
            .handle_access(AccessNet::from_all(abi))?
            .scope(Scope::from_all(abi))?
            .create()?
            .add_rules(path_beneath_rules(&exec_dirs, read_exec))?
            .add_rules(path_beneath_rules(&policy.read_paths, read_only))?
            .add_rules(path_beneath_rules(ETC_FILES, read_only))?
            .add_rules(path_beneath_rules(
                [Path::new("/dev/null"), Path::new("/dev/zero")],
                AccessFs::ReadFile | AccessFs::WriteFile,
            ))?
            .add_rules(path_beneath_rules(
                [
                    Path::new("/dev/urandom"),
                    Path::new("/sys/devices/system/cpu"),
                ],
                read_only,
            ))?
            .add_rules(path_beneath_rules([&policy.write_dir], all))?
            .restrict_self()
    })();
    match result {
        Ok(status) => match status.ruleset {
            RulesetStatus::FullyEnforced => LandlockState::Full,
            RulesetStatus::PartiallyEnforced => {
                warnings.push("landlock only partially enforced by this kernel".into());
                LandlockState::Partial
            }
            _ => {
                warnings.push("landlock not supported by this kernel".into());
                LandlockState::None
            }
        },
        Err(e) => {
            warnings.push(format!("landlock: {e}"));
            LandlockState::None
        }
    }
}

fn seccomp_filter() -> Result<(), String> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| e.to_string())?;
    let err = |e: seccompiler::BackendError| e.to_string();
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    // `clone` creating any namespace. Each flag is its own rule (rules are OR-ed).
    let ns_flags = [
        libc::CLONE_NEWNS,
        libc::CLONE_NEWUTS,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWCGROUP,
    ];
    let mut clone_rules = Vec::new();
    for flag in ns_flags {
        let bit = u64::from(flag.cast_unsigned());
        let cond =
            SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(bit), bit)
                .map_err(err)?;
        clone_rules.push(SeccompRule::new(vec![cond]).map_err(err)?);
    }
    rules.insert(libc::SYS_clone, clone_rules);
    let denied: &[i64] = &[
        libc::SYS_socket,
        libc::SYS_ptrace,
        libc::SYS_pidfd_getfd,
        libc::SYS_kcmp,
        libc::SYS_personality,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_move_mount,
        libc::SYS_open_tree,
        libc::SYS_mount_setattr,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_reboot,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_syslog,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_fanotify_init,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_iopl,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_ioperm,
    ];
    for nr in denied {
        rules.insert(*nr, Vec::new());
    }
    let build =
        |rules: BTreeMap<i64, Vec<SeccompRule>>, errno: i32| -> Result<BpfProgram, String> {
            SeccompFilter::new(
                rules,
                SeccompAction::Allow,
                SeccompAction::Errno(errno.cast_unsigned()),
                arch,
            )
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(err)
        };
    let deny = build(rules, libc::EPERM)?;
    let no_clone3 = build(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        libc::ENOSYS,
    )?;
    // The ENOSYS filter first: if the second one fails, clone3 is merely unavailable.
    seccompiler::apply_filter_all_threads(&no_clone3).map_err(|e| e.to_string())?;
    seccompiler::apply_filter_all_threads(&deny).map_err(|e| e.to_string())
}
