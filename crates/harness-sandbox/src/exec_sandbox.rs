//! **A sandbox for running a target's own code**: `harness sandbox -- <cmd>`.
//!
//! An audit workflow needs to build, test or run the code it audits to confirm
//! or reject a finding. That code is untrusted, so it runs here, and only
//! here, with:
//!
//! - **no network**: a seccomp filter refuses every socket but a Unix or
//!   netlink one, and io_uring (which can open sockets without the `socket`
//!   call). With Landlock ABI 4
//!   TCP connect and bind are refused as well, and with ABI 6 abstract Unix
//!   sockets outside the sandbox can't be reached.
//! - **reads** only under the paths it is given (the target, system and
//!   toolchain folders), so it can't read the harness's credentials or other
//!   runs' worktrees. Landlock also keeps it from reading other processes'
//!   `/proc/<pid>/environ`, since it can't ptrace out of its domain.
//! - **writes** only under its scratch folders.
//! - **resource limits**: CPU time, data size, file size and processes, and
//!   no core dumps.
//! - **no inherited file descriptors** beyond stdin, stdout and stderr, so a
//!   socket the caller had open can't be used.
//!
//! The environment is the caller's job (see `harness sandbox`): it starts
//! from nothing and adds an allowlist.
//!
//! It **fails closed**: [`prepare`] refuses unless every part can be enforced,
//! and anything that fails between fork and exec stops the command instead of
//! running it.

use std::io;
use std::path::{Path, PathBuf};

/// Limits on the sandboxed process and everything it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// CPU seconds, per process.
    pub cpu_secs: u64,
    /// Data segment and heap, per process, in bytes. Not the address space:
    /// V8 and similar runtimes reserve far more than they use.
    pub data_bytes: u64,
    /// The largest file a process may write, in bytes.
    pub file_bytes: u64,
    /// Processes it may add to the harness user's current count.
    pub extra_procs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            cpu_secs: 600,
            data_bytes: 4 << 30,
            file_bytes: 1 << 30,
            extra_procs: 512,
        }
    }
}

/// What the command may touch.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    /// Read and execute anything under these.
    pub readable: Vec<PathBuf>,
    /// Read, write, create and delete anything under these.
    pub writable: Vec<PathBuf>,
    pub limits: Limits,
    /// Leave the network on: internet sockets and TCP are allowed. Meant
    /// for installing dependencies, which needs to download; everything else
    /// (reads, writes, environment, limits) is enforced as always.
    pub network: bool,
}

/// The folders under `home` a toolchain may need to read, never `home`
/// itself: it holds the agents' logins, `~/.config/gh` and
/// `~/.cargo/credentials.toml`.
pub const HOME_READABLE: &[&str] = &[
    ".local/share/mise",
    ".local/bin",
    ".cargo/bin",
    ".cargo/registry",
    ".cargo/git",
    ".rustup",
    ".bun/bin",
    ".bun/install/cache",
    ".npm/_cacache",
    ".dotnet",
    ".nuget/packages",
    ".m2/repository",
    ".gradle/caches",
    "go/pkg/mod",
    ".cache/pip",
    ".cache/uv",
    ".cache/ms-playwright",
];

/// System folders every program needs to read.
pub const SYSTEM_READABLE: &[&str] = &[
    "/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin", "/etc", "/opt", "/proc", "/sys",
];

/// The readable set for a target at `target`: it, the system folders, the
/// toolchain folders under `home` and the shared caches named in `caches`.
/// Paths that don't exist are left out.
pub fn default_readable(target: &Path, home: Option<&Path>, caches: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![target.to_path_buf()];
    out.extend(SYSTEM_READABLE.iter().map(PathBuf::from));
    if let Some(home) = home {
        out.extend(HOME_READABLE.iter().map(|p| home.join(p)));
    }
    out.extend(caches.iter().cloned());
    out.retain(|p| p.exists());
    out.dedup();
    out
}

/// What the sandbox could enforce on this machine, for `harness sandbox
/// --check` and for saying why it refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub landlock_abi: i32,
    pub seccomp: bool,
}

impl Capabilities {
    /// Whether every part of the sandbox can be enforced.
    pub fn sufficient(&self) -> bool {
        self.landlock_abi >= 2 && self.seccomp
    }

    /// Why not, in a sentence for a person or an agent.
    pub fn problem(&self) -> Option<String> {
        if self.landlock_abi <= 0 {
            Some("the kernel has no Landlock, so reads and writes can't be confined".into())
        } else if self.landlock_abi < 2 {
            Some(format!(
                "the kernel's Landlock is v{} and the sandbox needs v2 (Linux 5.19 or later)",
                self.landlock_abi
            ))
        } else if !self.seccomp {
            Some("seccomp filters aren't available, so the network can't be cut off".into())
        } else {
            None
        }
    }

    /// One line on what is enforced, with the network on or off.
    pub fn describe(&self, network: bool) -> String {
        let mut parts = vec![
            if network {
                "NETWORK ON (--network): internet sockets allowed".to_string()
            } else {
                "no sockets but Unix and netlink (seccomp)".to_string()
            },
            format!(
                "reads and writes confined (Landlock v{})",
                self.landlock_abi
            ),
        ];
        if self.landlock_abi >= 4 && !network {
            parts.push("TCP connect/bind refused (Landlock)".into());
        }
        if self.landlock_abi >= 6 {
            parts.push("outside abstract Unix sockets refused (Landlock)".into());
        }
        parts.push("CPU, memory, file size and process limits".into());
        parts.join("; ")
    }
}

/// What this kernel supports.
#[cfg(target_os = "linux")]
pub fn capabilities() -> Capabilities {
    // `PR_GET_SECCOMP` answers EINVAL when the kernel has no seccomp.
    // SAFETY: a query with no pointers.
    let seccomp = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) } >= 0;
    Capabilities {
        landlock_abi: crate::fs_guard::landlock_abi(),
        seccomp,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn capabilities() -> Capabilities {
    Capabilities {
        landlock_abi: 0,
        seccomp: false,
    }
}

// ── seccomp ──────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod filter {
    //! The seccomp program: a short classic-BPF filter on `seccomp_data`.

    const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
    const RET_K: u16 = 0x06; // BPF_RET | BPF_K

    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG0: u32 = 16; // args[0], low 32 bits on little-endian

    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    const RET_ERRNO: u32 = 0x0005_0000;

    const AF_UNIX: u32 = 1;
    const AF_NETLINK: u32 = 16;

    #[cfg(target_arch = "x86_64")]
    mod arch {
        pub const AUDIT_ARCH: u32 = 0xC000_003E;
        pub const SOCKET: u32 = 41;
        /// x32 system calls carry this bit; refused outright so they can't
        /// go around the numbers below.
        pub const X32_BIT: Option<u32> = Some(0x4000_0000);
    }
    #[cfg(target_arch = "aarch64")]
    mod arch {
        pub const AUDIT_ARCH: u32 = 0xC000_00B7;
        pub const SOCKET: u32 = 198;
        pub const X32_BIT: Option<u32> = None;
    }
    const IO_URING_SETUP: u32 = 425;
    const IO_URING_ENTER: u32 = 426;
    const IO_URING_REGISTER: u32 = 427;

    fn op(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    /// The program. Kills a process of another architecture (whose numbers
    /// mean other calls), refuses x32 calls, io_uring and every socket but a
    /// Unix or netlink one with `EACCES`, and allows the rest. An allowlist,
    /// so vsock, TIPC and whatever families come later are refused too.
    /// Netlink stays for the C library's `getaddrinfo` and `getifaddrs`.
    ///
    /// With `network`, sockets of every family are allowed; io_uring stays
    /// refused, since it is not needed for that and is a large attack surface.
    pub fn program(network: bool) -> Vec<libc::sock_filter> {
        let deny = RET_ERRNO | libc::EACCES as u32;
        let mut p = vec![
            op(LD_W_ABS, 0, 0, OFF_ARCH),
            op(JEQ_K, 1, 0, arch::AUDIT_ARCH),
            op(RET_K, 0, 0, RET_KILL_PROCESS),
            op(LD_W_ABS, 0, 0, OFF_NR),
        ];
        if let Some(bit) = arch::X32_BIT {
            // Jump over the next instruction to a deny placed right after it.
            p.push(op(JGE_K, 0, 1, bit));
            p.push(op(RET_K, 0, 0, deny));
        }
        if network {
            //   i+0 JEQ setup    -> deny
            //   i+1 JEQ enter    -> deny
            //   i+2 JEQ register -> deny
            //   i+3 RET allow
            //   i+4 RET deny
            p.extend([
                op(JEQ_K, 3, 0, IO_URING_SETUP),
                op(JEQ_K, 2, 0, IO_URING_ENTER),
                op(JEQ_K, 1, 0, IO_URING_REGISTER),
                op(RET_K, 0, 0, RET_ALLOW),
                op(RET_K, 0, 0, deny),
            ]);
            return p;
        }
        // From here: [socket?] [uring x3] allow | arg check... | deny
        //   i+0 JEQ socket   -> i+5
        //   i+1 JEQ setup    -> deny
        //   i+2 JEQ enter    -> deny
        //   i+3 JEQ register -> deny
        //   i+4 RET allow
        //   i+5 LD arg0
        //   i+6 JEQ AF_UNIX    -> allow
        //   i+7 JEQ AF_NETLINK -> allow, else deny
        //   i+8 RET allow
        //   i+9 RET deny
        p.extend([
            op(JEQ_K, 4, 0, arch::SOCKET),
            op(JEQ_K, 7, 0, IO_URING_SETUP),
            op(JEQ_K, 6, 0, IO_URING_ENTER),
            op(JEQ_K, 5, 0, IO_URING_REGISTER),
            op(RET_K, 0, 0, RET_ALLOW),
            op(LD_W_ABS, 0, 0, OFF_ARG0),
            op(JEQ_K, 1, 0, AF_UNIX),
            op(JEQ_K, 0, 1, AF_NETLINK),
            op(RET_K, 0, 0, RET_ALLOW),
            op(RET_K, 0, 0, deny),
        ]);
        p
    }
}

// ── Preparing and applying ───────────────────────────────────────────────────

/// A sandbox built ahead of `fork`, ready to apply in the child.
#[cfg(target_os = "linux")]
pub struct Prepared {
    ruleset: std::os::fd::OwnedFd,
    filter: Box<[libc::sock_filter]>,
    rlimits: [(libc::__rlimit_resource_t, u64); 5],
    pub capabilities: Capabilities,
}

/// Build the sandbox for `policy`, or say why it can't be enforced here.
#[cfg(target_os = "linux")]
pub fn prepare(policy: &Policy) -> Result<Prepared, String> {
    use landlock::{
        Access, AccessFs, AccessNet, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
        Scope, ABI,
    };
    let caps = capabilities();
    if let Some(problem) = caps.problem() {
        return Err(problem);
    }
    // v3 adds truncation; later file-system rights cover device ioctls, which
    // would need a rule per terminal a tool opens.
    let fs = ABI::V3;
    let build = || -> Result<Option<std::os::fd::OwnedFd>, landlock::RulesetError> {
        let mut attr = Ruleset::default().handle_access(AccessFs::from_all(fs))?;
        if caps.landlock_abi >= 4 && !policy.network {
            // Handled with no rule allowing any port: every TCP connect and
            // bind is refused.
            attr = attr.handle_access(AccessNet::from_all(ABI::V4))?;
        }
        if caps.landlock_abi >= 6 {
            attr = attr.scope(Scope::AbstractUnixSocket)?;
        }
        let mut ruleset = attr.create()?;
        for path in &policy.readable {
            if let Ok(fd) = PathFd::new(path) {
                ruleset = ruleset.add_rule(PathBeneath::new(fd, AccessFs::from_read(fs)))?;
            }
        }
        // Devices: /dev/null and friends are written by nearly everything.
        if let Ok(fd) = PathFd::new("/dev") {
            ruleset = ruleset.add_rule(PathBeneath::new(
                fd,
                AccessFs::from_read(fs) | AccessFs::WriteFile,
            ))?;
        }
        for path in &policy.writable {
            if let Ok(fd) = PathFd::new(path) {
                ruleset = ruleset.add_rule(PathBeneath::new(fd, AccessFs::from_all(fs)))?;
            }
        }
        Ok(ruleset.into())
    };
    let ruleset = match build() {
        Ok(Some(fd)) => fd,
        Ok(None) => return Err("the kernel refused the Landlock ruleset".into()),
        Err(e) => return Err(format!("building the Landlock ruleset failed: {e}")),
    };
    let l = policy.limits;
    let procs = user_process_count().saturating_add(l.extra_procs);
    // Never above the caller's own hard limit: raising one needs privilege,
    // and the attempt would make the sandbox refuse to run.
    let clamp = |resource: libc::__rlimit_resource_t, value: u64| {
        let mut cur = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: writes into a local struct.
        if unsafe { libc::getrlimit(resource, &mut cur) } == 0 {
            (resource, value.min(cur.rlim_max))
        } else {
            (resource, value)
        }
    };
    Ok(Prepared {
        ruleset,
        filter: filter::program(policy.network).into_boxed_slice(),
        rlimits: [
            clamp(libc::RLIMIT_CPU, l.cpu_secs),
            clamp(libc::RLIMIT_DATA, l.data_bytes),
            clamp(libc::RLIMIT_FSIZE, l.file_bytes),
            clamp(libc::RLIMIT_NPROC, procs),
            (libc::RLIMIT_CORE, 0),
        ],
        capabilities: caps,
    })
}

/// How many processes the current user runs: `RLIMIT_NPROC` counts them
/// all, so the limit is this plus the sandbox's own allowance.
#[cfg(target_os = "linux")]
fn user_process_count() -> u64 {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: no arguments, cannot fail.
    let uid = unsafe { libc::getuid() };
    std::fs::read_dir("/proc")
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                })
                .filter(|e| e.metadata().is_ok_and(|m| m.uid() == uid))
                .count() as u64
        })
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
impl Prepared {
    /// Apply it to `cmd`: from `exec` on, the child and everything it starts
    /// are sandboxed. The child also gets a session of its own, so a caller
    /// can end everything it started with one signal to its process group.
    pub fn apply_to(self, cmd: &mut std::process::Command) {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let Prepared {
            ruleset,
            filter,
            rlimits,
            ..
        } = self;
        // SAFETY: runs in the child between fork and exec. It reads values
        // prepared before the fork and makes system calls; it allocates
        // nothing and takes no locks, so it is async-signal-safe. Any failure
        // returns an error, which stops the exec: the command never runs
        // half-sandboxed.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                for (resource, value) in rlimits {
                    let lim = libc::rlimit {
                        rlim_cur: value,
                        rlim_max: value,
                    };
                    if libc::setrlimit(resource, &lim) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // Every descriptor past stderr closes at exec: the ruleset's,
                // and any socket the caller happened to leave open.
                const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let prog = libc::sock_fprog {
                    len: filter.len() as libc::c_ushort,
                    filter: filter.as_ptr() as *mut libc::sock_filter,
                };
                const SECCOMP_MODE_FILTER: libc::c_ulong = 2;
                if libc::prctl(
                    libc::PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &prog as *const libc::sock_fprog,
                    0,
                    0,
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

// ── Running a command ────────────────────────────────────────────────────────

/// Variables the command gets from the caller's environment as they are:
/// none holds a secret, and without them programs misbehave or can't find
/// their toolchain.
pub const ENV_PASSED: &[&str] = &[
    "PATH",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TERM",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "JAVA_HOME",
    "GOROOT",
    "DOTNET_ROOT",
    "PNPM_HOME",
    "PLAYWRIGHT_BROWSERS_PATH",
    "MISE_DATA_DIR",
    "MISE_CONFIG_DIR",
    "MISE_GLOBAL_CONFIG_FILE",
    "MISE_INSTALLS_DIR",
    "CHROME_PATH",
];

/// Passed as well with `--network`: a host that reaches the internet
/// through a proxy needs them to download anything.
pub const ENV_PASSED_WITH_NETWORK: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// Readable as well with `--network`: where `/etc/resolv.conf` points on a
/// host running systemd-resolved.
pub const NETWORK_READABLE: &[&str] = &["/run/systemd/resolve"];

/// Variables naming a folder of installed tools or downloaded packages,
/// which the command may read (never write): what lets an offline build use
/// dependencies fetched before it. A cache that also holds credentials, like
/// `CARGO_HOME`, isn't here.
pub const READABLE_ENV: &[&str] = &[
    "RUSTUP_HOME",
    "JAVA_HOME",
    "GOROOT",
    "GOMODCACHE",
    "DOTNET_ROOT",
    "NUGET_PACKAGES",
    "PNPM_HOME",
    "PNPM_STORE_DIR",
    "npm_config_store_dir",
    "pnpm_config_store_dir",
    "BUN_INSTALL_CACHE_DIR",
    "YARN_CACHE_FOLDER",
    "UV_CACHE_DIR",
    "PIP_CACHE_DIR",
    "PLAYWRIGHT_BROWSERS_PATH",
    "MISE_DATA_DIR",
    "MISE_CONFIG_DIR",
    "MISE_INSTALLS_DIR",
];

/// A command to run in the sandbox.
#[derive(Debug, Clone)]
pub struct Request {
    pub program: std::ffi::OsString,
    pub args: Vec<std::ffi::OsString>,
    /// The checkout the command works on: its working directory, readable.
    pub target: PathBuf,
    /// Its own folder: `HOME`, `TMPDIR` and `CARGO_TARGET_DIR` point here,
    /// and it is writable.
    pub scratch: PathBuf,
    /// More folders it may read.
    pub read: Vec<PathBuf>,
    /// More folders it may write, such as a copy of the checkout.
    pub write: Vec<PathBuf>,
    /// `NAME` passes the caller's value; `NAME=VALUE` sets one.
    pub env: Vec<String>,
    /// Wall-clock time before the command and everything it started is
    /// killed.
    pub timeout: std::time::Duration,
    pub limits: Limits,
    /// See [`Policy::network`].
    pub network: bool,
}

/// How a sandboxed command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Exited(i32),
    Signalled(i32),
    TimedOut,
}

impl Outcome {
    /// The exit code a shell would show: 128 + the signal, 124 for a
    /// timeout as `timeout(1)` does.
    pub fn code(self) -> i32 {
        match self {
            Outcome::Exited(c) => c,
            Outcome::Signalled(s) => 128 + s,
            Outcome::TimedOut => 124,
        }
    }
}

/// The environment the command gets: nothing from the caller but
/// [`ENV_PASSED`] and what `extra` names.
///
/// `HOME` becomes the scratch folder, so a toolchain that finds itself under
/// the real home (rustup, mise) is pointed there explicitly.
pub fn environment(
    scratch: &Path,
    home: Option<&Path>,
    network: bool,
    extra: &[String],
    lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(String, std::ffi::OsString)> {
    let mut env: Vec<(String, std::ffi::OsString)> = ENV_PASSED
        .iter()
        .filter_map(|k| lookup(k).map(|v| (k.to_string(), v)))
        .collect();
    if network {
        env.extend(
            ENV_PASSED_WITH_NETWORK
                .iter()
                .filter_map(|k| lookup(k).map(|v| (k.to_string(), v))),
        );
    }
    if let Some(home) = home {
        for (var, dir) in [
            ("RUSTUP_HOME", ".rustup"),
            ("MISE_DATA_DIR", ".local/share/mise"),
        ] {
            let dir = home.join(dir);
            if lookup(var).is_none() && dir.is_dir() {
                env.push((var.to_string(), dir.into_os_string()));
            }
        }
    }
    let mut set = |k: &str, v: std::ffi::OsString| {
        env.retain(|(name, _)| name != k);
        env.push((k.to_string(), v));
    };
    set("HOME", scratch.as_os_str().into());
    set("TMPDIR", scratch.join("tmp").into_os_string());
    set(
        "CARGO_TARGET_DIR",
        scratch.join("cargo-target").into_os_string(),
    );
    set("XDG_CACHE_HOME", scratch.join("cache").into_os_string());
    set("MISE_OFFLINE", "1".into());
    set("HARNESS_SANDBOX", "1".into());
    for item in extra {
        match item.split_once('=') {
            Some((k, v)) => set(k, v.into()),
            None => {
                if let Some(v) = lookup(item) {
                    set(item, v);
                }
            }
        }
    }
    env
}

/// Run `req` sandboxed, with its stdio inherited, and wait for it.
#[cfg(target_os = "linux")]
pub fn run(req: &Request) -> Result<Outcome, String> {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Instant;

    for dir in [req.scratch.clone(), req.scratch.join("tmp")] {
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let lookup = |k: &str| std::env::var_os(k);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let caches: Vec<PathBuf> = READABLE_ENV
        .iter()
        .filter_map(|k| lookup(k))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .collect();
    let mut readable = default_readable(&req.target, home.as_deref(), &caches);
    readable.extend(req.read.iter().cloned());
    let mut writable = vec![req.scratch.clone()];
    writable.extend(req.write.iter().cloned());
    if req.network {
        // On a systemd host /etc/resolv.conf links into /run, and Landlock
        // checks the link's target: without this, names don't resolve.
        readable.extend(
            NETWORK_READABLE
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.exists()),
        );
    }
    let policy = Policy {
        readable,
        writable,
        limits: req.limits,
        network: req.network,
    };
    let prepared = prepare(&policy)?;

    let mut cmd = std::process::Command::new(&req.program);
    cmd.args(&req.args)
        .current_dir(&req.target)
        .env_clear()
        .envs(environment(
            &req.scratch,
            home.as_deref(),
            req.network,
            &req.env,
            &lookup,
        ));
    prepared.apply_to(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("starting {}: {e}", req.program.to_string_lossy()))?;
    let pgid = child.id() as libc::pid_t;
    let deadline = Instant::now() + req.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                // The child leads its own session, so this reaches everything
                // it started that hasn't left the group.
                // SAFETY: a signal to a process group we created.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                let _ = child.wait();
                return Ok(Outcome::TimedOut);
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => return Err(format!("waiting for the command: {e}")),
        }
    };
    // Whatever it left running in the background goes too.
    // SAFETY: as above.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    Ok(match (status.code(), status.signal()) {
        (Some(c), _) => Outcome::Exited(c),
        (None, Some(s)) => Outcome::Signalled(s),
        (None, None) => Outcome::Exited(1),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn run(_req: &Request) -> Result<Outcome, String> {
    Err("the sandbox needs Linux (Landlock and seccomp)".into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;

    /// These need the kernel's help; where it can't give it the tests say so
    /// and pass, as the sandbox itself would refuse.
    fn enforced() -> bool {
        let caps = capabilities();
        if !caps.sufficient() {
            eprintln!("skipping: {}", caps.problem().unwrap_or_default());
        }
        caps.sufficient()
    }

    fn sh(policy: &Policy, script: &str) -> (bool, String) {
        let prepared = prepare(policy).expect("prepare");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        prepared.apply_to(&mut cmd);
        let out = cmd.output().expect("spawn");
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn policy(target: &Path, scratch: &Path) -> Policy {
        let mut readable = default_readable(target, None, &[]);
        readable.push(scratch.to_path_buf());
        Policy {
            readable,
            writable: vec![scratch.to_path_buf()],
            limits: Limits::default(),
            network: false,
        }
    }

    #[test]
    fn writes_go_only_to_scratch_and_reads_only_to_what_is_allowed() {
        if !enforced() {
            return;
        }
        let target = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let secret = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("src.txt"), "code").unwrap();
        std::fs::write(secret.path().join("token"), "hunter2").unwrap();
        let p = policy(target.path(), scratch.path());
        let script = format!(
            "cat {t}/src.txt && echo ok > {s}/out && \
             (echo no > {t}/written 2>/dev/null && echo WROTE-TARGET || true) && \
             (cat {x}/token 2>/dev/null && echo READ-SECRET || true)",
            t = target.path().display(),
            s = scratch.path().display(),
            x = secret.path().display(),
        );
        let (ok, out) = sh(&p, &script);
        assert!(ok, "{out}");
        assert!(out.contains("code"), "the target is readable: {out}");
        assert!(scratch.path().join("out").exists(), "scratch is writable");
        assert!(!out.contains("WROTE-TARGET"), "{out}");
        assert!(
            !out.contains("READ-SECRET") && !out.contains("hunter2"),
            "{out}"
        );
    }

    #[test]
    fn internet_sockets_are_refused_and_unix_ones_work() {
        if !enforced() {
            return;
        }
        let target = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let p = policy(target.path(), scratch.path());
        // python3 is in the image; skip quietly where it isn't.
        if Command::new("python3").arg("-V").output().is_err() {
            eprintln!("skipping: no python3");
            return;
        }
        let script = r#"python3 - <<'PY'
import socket
for fam, name in ((socket.AF_INET, "inet"), (socket.AF_INET6, "inet6")):
    try:
        socket.socket(fam, socket.SOCK_STREAM)
        print(name, "OPEN")
    except OSError as e:
        print(name, "refused", e.errno)
a, b = socket.socketpair()
a.send(b"x"); print("unix", b.recv(1).decode())
PY"#;
        let (ok, out) = sh(&p, script);
        assert!(ok, "{out}");
        assert!(out.contains("inet refused 13"), "{out}");
        assert!(out.contains("inet6 refused 13"), "{out}");
        assert!(out.contains("unix x"), "{out}");
        assert!(!out.contains("OPEN"), "{out}");
    }

    #[test]
    fn limits_apply_and_no_core_is_written() {
        if !enforced() {
            return;
        }
        let target = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut p = policy(target.path(), scratch.path());
        p.limits.file_bytes = 4096;
        let script = format!(
            "ulimit -c; head -c 100000 /dev/zero > {}/big 2>/dev/null; echo size=$(wc -c < {}/big)",
            scratch.path().display(),
            scratch.path().display()
        );
        let (_, out) = sh(&p, &script);
        assert!(out.starts_with('0'), "no core dumps: {out}");
        assert!(out.contains("size=4096"), "file size capped: {out}");
    }

    /// Runs the filter the way the kernel would, on one system call.
    fn verdict(arch: u32, nr: u32, arg0: u32) -> u32 {
        verdict_with(false, arch, nr, arg0)
    }

    fn verdict_with(network: bool, arch: u32, nr: u32, arg0: u32) -> u32 {
        let p = filter::program(network);
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let ins = p[pc];
            match ins.code {
                0x20 => {
                    acc = match ins.k {
                        0 => nr,
                        4 => arch,
                        16 => arg0,
                        k => panic!("load of offset {k}"),
                    };
                    pc += 1;
                }
                0x15 | 0x35 => {
                    let hit = if ins.code == 0x15 {
                        acc == ins.k
                    } else {
                        acc >= ins.k
                    };
                    pc += 1 + if hit { ins.jt } else { ins.jf } as usize;
                }
                0x06 => return ins.k,
                c => panic!("opcode {c:#x}"),
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_filter_refuses_what_it_should() {
        const ARCH: u32 = 0xC000_003E;
        const ALLOW: u32 = 0x7fff_0000;
        let eacces = 0x0005_0000 | libc::EACCES as u32;
        let socket = libc::SYS_socket as u32;
        assert_eq!(verdict(ARCH, socket, libc::AF_UNIX as u32), ALLOW);
        assert_eq!(verdict(ARCH, socket, libc::AF_NETLINK as u32), ALLOW);
        for family in [
            libc::AF_INET,
            libc::AF_INET6,
            libc::AF_PACKET,
            libc::AF_VSOCK,
            44,
        ] {
            assert_eq!(
                verdict(ARCH, socket, family as u32),
                eacces,
                "family {family}"
            );
        }
        for nr in [425, 426, 427] {
            assert_eq!(verdict(ARCH, nr, 0), eacces, "io_uring {nr}");
        }
        assert_eq!(verdict(ARCH, libc::SYS_read as u32, 0), ALLOW);
        assert_eq!(verdict(ARCH, libc::SYS_connect as u32, 0), ALLOW);
        assert_eq!(verdict(ARCH, 0x4000_0000 | socket, 2), eacces, "x32");
        assert_eq!(
            verdict(0x4000_0003, socket, 2),
            0x8000_0000,
            "i386 is killed"
        );
    }

    #[test]
    fn the_home_folder_itself_is_never_readable() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".cargo/bin")).unwrap();
        std::fs::create_dir_all(home.path().join(".config/gh")).unwrap();
        let target = tempfile::tempdir().unwrap();
        let r = default_readable(target.path(), Some(home.path()), &[]);
        assert!(r.contains(&home.path().join(".cargo/bin")));
        assert!(!r.contains(&home.path().to_path_buf()));
        assert!(!r.iter().any(|p| p.ends_with(".config/gh")));
    }

    #[test]
    fn a_kernel_without_enough_landlock_is_refused_with_a_reason() {
        let old = Capabilities {
            landlock_abi: 1,
            seccomp: true,
        };
        assert!(!old.sufficient());
        assert!(old.problem().unwrap().contains("v2"));
        let none = Capabilities {
            landlock_abi: 0,
            seccomp: true,
        };
        assert!(none.problem().unwrap().contains("no Landlock"));
        let full = Capabilities {
            landlock_abi: 6,
            seccomp: true,
        };
        assert!(full.problem().is_none());
        assert!(full.describe(false).contains("abstract Unix"));
        assert!(full.describe(false).contains("TCP connect/bind refused"));
        let on = full.describe(true);
        assert!(on.starts_with("NETWORK ON") && !on.contains("TCP connect/bind refused"));
    }

    #[test]
    fn the_environment_starts_empty() {
        let vars = |k: &str| match k {
            "PATH" => Some("/usr/bin".into()),
            "ANTHROPIC_API_KEY" => Some("sk-secret".into()),
            "GITHUB_TOKEN" => Some("ghp".into()),
            "FOO" => Some("bar".into()),
            _ => None,
        };
        let env = environment(
            Path::new("/s"),
            None,
            false,
            &["FOO".into(), "X=1".into()],
            &vars,
        );
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("PATH"), Some("/usr/bin".into()));
        assert_eq!(get("HOME"), Some("/s".into()));
        assert_eq!(get("TMPDIR"), Some("/s/tmp".into()));
        assert_eq!(get("FOO"), Some("bar".into()), "named with --env");
        assert_eq!(get("X"), Some("1".into()));
        assert!(get("ANTHROPIC_API_KEY").is_none());
        assert!(get("GITHUB_TOKEN").is_none());
    }

    #[test]
    fn run_passes_the_exit_code_and_times_out() {
        if !enforced() {
            return;
        }
        let target = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let req = |script: &str, secs: u64| Request {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            target: target.path().to_path_buf(),
            scratch: scratch.path().join("s"),
            read: vec![],
            write: vec![],
            env: vec![],
            timeout: std::time::Duration::from_secs(secs),
            limits: Limits::default(),
            network: false,
        };
        assert_eq!(super::run(&req("exit 7", 30)).unwrap(), Outcome::Exited(7));
        assert_eq!(
            super::run(&req(
                "test \"$HOME\" = \"$PWD\" && exit 1; touch \"$TMPDIR/x\"",
                30
            ))
            .unwrap(),
            Outcome::Exited(0),
            "HOME is the scratch folder and TMPDIR is writable"
        );
        let started = std::time::Instant::now();
        assert_eq!(
            super::run(&req("sleep 30 & sleep 30", 1)).unwrap(),
            Outcome::TimedOut
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn with_network_sockets_are_allowed_and_io_uring_is_not() {
        const ARCH: u32 = 0xC000_003E;
        const ALLOW: u32 = 0x7fff_0000;
        let eacces = 0x0005_0000 | libc::EACCES as u32;
        let socket = libc::SYS_socket as u32;
        for family in [libc::AF_INET, libc::AF_INET6, libc::AF_UNIX] {
            assert_eq!(verdict_with(true, ARCH, socket, family as u32), ALLOW);
        }
        for nr in [425, 426, 427] {
            assert_eq!(verdict_with(true, ARCH, nr, 0), eacces, "io_uring {nr}");
        }
        assert_eq!(
            verdict_with(true, ARCH, 0x4000_0000 | socket, 2),
            eacces,
            "x32"
        );
        assert_eq!(verdict_with(true, 0x4000_0003, socket, 2), 0x8000_0000);
    }

    #[test]
    fn proxies_pass_only_with_network() {
        let vars = |k: &str| match k {
            "HTTPS_PROXY" => Some("http://proxy:3128".into()),
            _ => None,
        };
        let has = |network| {
            environment(Path::new("/s"), None, network, &[], &vars)
                .iter()
                .any(|(n, _)| n == "HTTPS_PROXY")
        };
        assert!(has(true));
        assert!(!has(false));
    }

    #[test]
    fn with_network_an_internet_socket_opens_but_secrets_stay_unreadable() {
        if !enforced() {
            return;
        }
        let target = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let secret = tempfile::tempdir().unwrap();
        std::fs::write(secret.path().join("token"), "hunter2").unwrap();
        let mut p = policy(target.path(), scratch.path());
        p.network = true;
        if Command::new("python3").arg("-V").output().is_err() {
            eprintln!("skipping: no python3");
            return;
        }
        let script = format!(
            "python3 -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_STREAM); print(\"inet OPEN\")'; \
             (cat {}/token 2>/dev/null && echo READ-SECRET || true)",
            secret.path().display()
        );
        let (ok, out) = sh(&p, &script);
        assert!(ok, "{out}");
        assert!(out.contains("inet OPEN"), "{out}");
        assert!(
            !out.contains("hunter2") && !out.contains("READ-SECRET"),
            "{out}"
        );
    }
}
