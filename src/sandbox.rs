//! Confinement for the agent's bash commands.
//!
//! Commands run through a helper: gauntlet re-executes itself as
//! `gauntlet __sandbox --write <dir>... [--net ...] [--limit ...] -- bash -c
//! <script>`. The helper is a fresh single-threaded process that restricts
//! itself and then execs the command, which (with everything it spawns)
//! inherits the restrictions:
//!
//! - Landlock: the whole filesystem stays readable and executable, but writes
//!   are only allowed beneath the `--write` paths. With `--net`, outgoing TCP
//!   connections are limited to the given ports (ABI 4+). On ABI 6+, signals
//!   to and abstract unix sockets of processes outside the sandbox are
//!   blocked.
//! - seccomp: system calls a coding agent has no use for (loading kernel
//!   modules, mounting, keyrings, BPF, perf, …) and the terminal ioctls that
//!   type into other terminals (`TIOCSTI`, `TIOCLINUX`) fail with EPERM.
//! - rlimits (`--limit`): CPU time, file size, processes, memory; no core dumps.
//!
//! Before that, the parent removes secret-looking variables (API keys,
//! tokens, the SSH agent socket, …) from the command's environment.
//!
//! Landlock and seccomp are Linux-only: elsewhere `kernel_abi` is `None`, so
//! `BashPolicy::landlock` is `Unavailable` and the helper refuses to run.

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
use landlock::{
    make_bitflags, path_beneath_rules, Access, AccessFs, AccessNet, NetPort, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus, Scope, ABI,
};
use crate::isolate;
#[cfg(target_os = "linux")]
use seccompiler::{BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule};

/// First argument that turns gauntlet into the sandbox helper.
pub const HELPER: &str = "__sandbox";

/// Landlock ABI the filesystem rules are written for; older kernels get the
/// subset they support (writes are restricted from ABI 1 on).
#[cfg(target_os = "linux")]
const TARGET_ABI: ABI = ABI::V5;

/// Landlock ABI that added network rules (Linux 6.7).
const NET_ABI: u32 = 4;

/// The running kernel's Landlock ABI version, or `None` if Landlock isn't
/// built in or not enabled at boot.
#[cfg(target_os = "linux")]
pub fn kernel_abi() -> Option<u32> {
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    let version = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
    (version > 0).then_some(version as u32)
}

/// Landlock is Linux-only.
#[cfg(not(target_os = "linux"))]
pub fn kernel_abi() -> Option<u32> {
    None
}

/// Restrictions on top of the writable paths (`gauntlet.agent.network`,
/// `limits`, `keep_env`).
#[derive(Debug, Clone, PartialEq)]
pub struct Hardening {
    /// Outgoing TCP: `None` is unrestricted, `Some(ports)` allows only those
    /// ports (an empty list: no TCP at all). Landlock can't tell hosts apart,
    /// so this applies to localhost too.
    pub connect: Option<Vec<u16>>,
    pub limits: Limits,
    /// Secret-looking environment variables to pass through anyway.
    pub keep_env: Vec<String>,
    /// What commands may read: `None` is everything, `Some(paths)` only
    /// beneath these (plus the writable paths), e.g. `default_readable()`
    /// and the project.
    pub readable: Option<Vec<PathBuf>>,
    /// Namespaces: empty home, private /tmp and PIDs, hidden files
    /// (`gauntlet.agent.isolate`, see `isolate.rs`).
    pub isolate: bool,
    /// File name patterns hidden in the project when isolated.
    pub hide: Vec<String>,
    /// Host allowlist for the network proxy (needs `isolate`).
    pub hosts: Option<Vec<String>>,
}

/// Resource limits (`setrlimit`) for sandboxed commands; `None` leaves one
/// as it is. They apply per process (CPU time, file size, memory) or to the
/// whole user (processes).
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// CPU seconds per process.
    pub cpu: Option<u64>,
    /// Bytes per file written.
    pub file_size: Option<u64>,
    /// Processes and threads of the user (RLIMIT_NPROC counts all of yours).
    pub processes: Option<u64>,
    /// Bytes of address space per process (breaks programs that reserve big
    /// virtual ranges, e.g. Go or the JVM, so off by default).
    pub memory: Option<u64>,
}

impl Default for Hardening {
    /// The config's defaults: any network, default limits, nothing kept,
    /// everything readable, not isolated (hiding `.env` files once it is).
    fn default() -> Self {
        Hardening {
            connect: None,
            limits: Limits::default(),
            keep_env: Vec::new(),
            readable: None,
            isolate: false,
            hide: isolate::DEFAULT_HIDE.iter().map(|s| s.to_string()).collect(),
            hosts: None,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits { cpu: Some(3600), file_size: Some(16 << 30), processes: None, memory: None }
    }
}

impl Limits {
    fn args(&self) -> Vec<String> {
        [("cpu", self.cpu), ("file_size", self.file_size), ("processes", self.processes), ("memory", self.memory)]
            .into_iter()
            .filter_map(|(name, value)| value.map(|v| format!("{name}={v}")))
            .collect()
    }
}

/// How the agent's bash commands run.
#[derive(Debug, Clone)]
pub enum BashPolicy {
    /// Through the sandbox helper; writes only beneath `writable`.
    Landlock { exe: PathBuf, writable: Vec<PathBuf>, abi: u32, hardening: Hardening, isolation: Option<isolate::Plan> },
    /// In a rootless Podman container (`sandbox = "podman"`).
    Podman(std::sync::Arc<crate::podman::Container>),
    /// In a QEMU/KVM micro-VM (`sandbox = "vm"`); run by `agent::spawn_bash`
    /// through the VM's agent, not as a local command.
    Vm(std::sync::Arc<crate::vm::Vm>),
    /// On another machine over ssh (`/dir host:/path`); not sandboxed.
    Remote(crate::remote::Remote),
    /// `gauntlet.agent.sandbox = false`.
    Unconfined,
    /// A sandbox was asked for but can't be set up: bash is refused.
    Unavailable(String),
}

impl BashPolicy {
    /// Landlock if the kernel has it (and the network rules, if asked for),
    /// else `Unavailable` (fail closed).
    pub fn landlock(writable: Vec<PathBuf>, hardening: Hardening, isolation: Option<isolate::Plan>) -> BashPolicy {
        let Some(abi) = kernel_abi() else {
            if !cfg!(target_os = "linux") {
                return BashPolicy::Unavailable(format!(
                    "the default sandbox (Landlock) needs Linux, and this is {}, so bash is disabled \
                     (set gauntlet.agent.sandbox = \"podman\", or false to run commands unconfined)",
                    std::env::consts::OS
                ));
            }
            return BashPolicy::Unavailable(
                "Landlock isn't available on this kernel, so bash is disabled \
                 (set gauntlet.agent.sandbox = false to run commands unconfined)"
                    .into(),
            );
        };
        if hardening.readable.as_ref().is_some_and(Vec::is_empty) {
            // The helper reads "no --read" as "read everything": refuse instead.
            return BashPolicy::Unavailable("the sandbox's read allowlist is empty, so bash is disabled".into());
        }
        if isolation.is_some() {
            if let Err(why) = isolate::available() {
                return BashPolicy::Unavailable(format!("gauntlet.agent.isolate needs user namespaces, but {why}, so bash is disabled"));
            }
        }
        if hardening.connect.is_some() && abi < NET_ABI {
            return BashPolicy::Unavailable(format!(
                "gauntlet.agent.network needs Landlock ABI {NET_ABI} (Linux 6.7+), but this kernel has ABI {abi}, \
                 so bash is disabled (remove `network` to allow all network access)"
            ));
        }
        match std::env::current_exe() {
            Ok(exe) => BashPolicy::Landlock { exe, writable, abi, hardening, isolation },
            Err(e) => BashPolicy::Unavailable(format!("can't find gauntlet's own executable for the sandbox helper: {e}")),
        }
    }

    /// The command that runs `bash -c script` under this policy.
    #[cfg(test)]
    pub fn command(&self, script: &str) -> Result<Command, String> {
        self.spawn_parts(script).map(|(cmd, _)| cmd)
    }

    /// The command, and (for a container) the command that kills it where it
    /// really runs: killing the local `podman exec` wouldn't stop it.
    pub fn spawn_parts(&self, script: &str) -> Result<(Command, Option<Vec<String>>), String> {
        if let BashPolicy::Podman(container) = self {
            let (cmd, kill) = container.command(script)?;
            return Ok((cmd, Some(kill)));
        }
        if let BashPolicy::Remote(remote) = self {
            let (cmd, kill) = remote.command(script);
            return Ok((cmd, Some(kill)));
        }
        self.local_command(script).map(|cmd| (cmd, None))
    }

    fn local_command(&self, script: &str) -> Result<Command, String> {
        match self {
            BashPolicy::Podman(_) | BashPolicy::Remote(_) => unreachable!("handled in spawn_parts"),
            BashPolicy::Vm(_) => Err("commands in the VM go through its agent (agent::spawn_bash)".into()),
            BashPolicy::Unavailable(why) => Err(why.clone()),
            BashPolicy::Unconfined => {
                let mut cmd = Command::new("bash");
                cmd.arg("-c").arg(script);
                Ok(cmd)
            }
            BashPolicy::Landlock { exe, writable, hardening, isolation, .. } => {
                let mut cmd = Command::new(exe);
                cmd.arg(HELPER);
                if let Some(plan) = isolation {
                    cmd.arg("--isolate").arg("--project").arg(&plan.project);
                    if let Some(home) = &plan.home {
                        cmd.arg("--home").arg(home);
                    }
                    for path in &plan.keep {
                        cmd.arg("--keep").arg(path);
                    }
                    for pattern in &plan.hide {
                        cmd.arg("--hide").arg(pattern);
                    }
                    if let Some((upper, work)) = &plan.overlay {
                        cmd.arg("--upper").arg(upper).arg("--work").arg(work);
                    }
                    match &plan.net {
                        isolate::Net::Shared => {}
                        isolate::Net::Empty => {
                            cmd.args(["--netns", "none"]);
                        }
                        isolate::Net::Proxy(socket) => {
                            cmd.arg("--netns").arg(format!("proxy:{}", socket.display()));
                        }
                    }
                }
                for path in writable {
                    cmd.arg("--write").arg(path);
                }
                for path in hardening.readable.iter().flatten() {
                    cmd.arg("--read").arg(path);
                }
                if let Some(ports) = &hardening.connect {
                    let list: Vec<String> = ports.iter().map(u16::to_string).collect();
                    cmd.arg("--net").arg(if list.is_empty() { "none".to_string() } else { list.join(",") });
                }
                for limit in hardening.limits.args() {
                    cmd.arg("--limit").arg(limit);
                }
                cmd.args(["--", "bash", "-c", script]);
                for name in secret_vars(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()), &hardening.keep_env) {
                    cmd.env_remove(name);
                }
                Ok(cmd)
            }
        }
    }

    /// A file the isolated sandbox hides (`gauntlet.agent.hide`): the agent's
    /// file tools refuse it too.
    pub fn hides(&self, path: &Path) -> bool {
        match self {
            BashPolicy::Landlock { isolation: Some(plan), .. } => {
                path.starts_with(&plan.project) && path.file_name().is_some_and(|n| isolate::hidden(&n.to_string_lossy(), &plan.hide))
            }
            BashPolicy::Podman(c) => path.starts_with(&c.spec.root) && path.file_name().is_some_and(|n| isolate::hidden(&n.to_string_lossy(), &c.spec.hide)),
            BashPolicy::Vm(v) => path.starts_with(&v.spec.root) && path.file_name().is_some_and(|n| isolate::hidden(&n.to_string_lossy(), &v.spec.hide)),
            _ => false,
        }
    }

    /// One line for the UI.
    pub fn describe(&self) -> String {
        match self {
            BashPolicy::Landlock { writable, abi, hardening, isolation, .. } => {
                let dirs: Vec<String> = writable.iter().map(|p| p.display().to_string()).collect();
                let net = match &hardening.connect {
                    None => "any network".to_string(),
                    Some(ports) if ports.is_empty() => "no TCP connections".to_string(),
                    Some(ports) => format!("TCP only to ports {}", ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ")),
                };
                let net = match isolation.as_ref().map(|p| &p.net) {
                    Some(isolate::Net::Proxy(_)) => format!("HTTP(S) only to {}", hardening.hosts.as_deref().unwrap_or_default().join(", ")),
                    Some(isolate::Net::Empty) => "no network".to_string(),
                    _ => net,
                };
                let isolated = if isolation.is_some() { "; isolated (empty home, private /tmp and PIDs, hidden .env files)" } else { "" };
                let reads = match &hardening.readable {
                    None => "reads anywhere".to_string(),
                    Some(_) => "reads only the project, system dirs and toolchains".to_string(),
                };
                format!(
                    "bash sandboxed with Landlock (ABI {abi}) and seccomp: writes only in {}; {reads}; {net}; secrets removed from its environment{isolated}",
                    dirs.join(", ")
                )
            }
            BashPolicy::Podman(c) => format!(
                "bash runs in a rootless Podman container ({}): only the project{} is shared; {}",
                c.spec.settings.image,
                if c.spec.mounts.is_empty() { "" } else { " and the writable dirs" },
                if c.spec.no_network { "no network" } else { "network as podman sets it up" }
            ),
            BashPolicy::Vm(v) => format!(
                "bash runs in a QEMU/KVM micro-VM ({}, {} CPUs; its own kernel): only the project and the read-only Nix store are shared; {}",
                v.spec.settings.memory,
                v.spec.settings.cpus,
                match &v.spec.net {
                    crate::vm::Net::None => "no network".to_string(),
                    crate::vm::Net::All => "network through QEMU".to_string(),
                    crate::vm::Net::Proxy(_) => "HTTP(S) only through gauntlet's proxy (QEMU blocks the rest)".to_string(),
                }
            ),
            BashPolicy::Remote(r) => format!("bash and the file tools run on {} over ssh, NOT sandboxed: commands run there as the ssh user", r.host),
            BashPolicy::Unconfined => "bash is NOT sandboxed (gauntlet.agent.sandbox = false)".into(),
            BashPolicy::Unavailable(why) => why.clone(),
        }
    }
}

/// What `reads = "project"` lets commands read besides the project and the
/// writable paths: system directories, and the parts of the home directory
/// that toolchains need but that don't hold credentials (e.g. `~/.cargo/bin`
/// and its registry, but not `~/.cargo/credentials.toml`; npm's cache, not
/// `~/.npmrc`). Only the ones that exist, canonicalized and deduplicated.
pub fn default_readable(home: Option<&Path>) -> Vec<PathBuf> {
    const SYSTEM: &[&str] = &[
        "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/opt", "/nix", "/gnu", "/proc", "/sys", "/dev",
        "/run/current-system", "/run/booted-system", "/run/wrappers", "/run/opengl-driver", "/run/systemd/resolve",
    ];
    const HOME: &[&str] = &[
        ".cargo/bin", ".cargo/registry", ".cargo/git", ".cargo/config.toml", ".cargo/config", ".rustup",
        ".gitconfig", ".config/git", ".nix-profile", ".local/state/nix", ".local/bin",
        ".npm/_cacache", ".nvm", ".bun/bin", ".deno/bin", ".pyenv", ".rbenv", "go/bin", "go/pkg",
        ".m2/repository", ".gradle/caches", ".gradle/wrapper", ".sdkman/candidates",
    ];
    let home_paths = home.into_iter().flat_map(|h| HOME.iter().map(move |p| h.join(p)));
    let mut paths: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).chain(home_paths).filter_map(|p| p.canonicalize().ok()).collect();
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    paths
}

/// Environment variables that look like secrets (API keys, tokens,
/// passwords, credentials) or hand out access (the SSH and GPG agents, the
/// X11 cookie, the D-Bus session bus with its keyring), minus `keep`.
pub fn secret_vars(names: impl IntoIterator<Item = String>, keep: &[String]) -> Vec<String> {
    names.into_iter().filter(|n| is_secret(n) && !keep.iter().any(|k| k == n)).collect()
}

fn is_secret(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "KEY", "KEYS", "APIKEY", "TOKEN", "TOKENS", "SECRET", "SECRETS", "PASSWORD", "PASSWD", "PASS", "PASSPHRASE",
        "CREDENTIAL", "CREDENTIALS", "CREDS", "AUTH", "COOKIE", "PAT",
    ];
    const SUFFIXES: &[&str] = &["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD"];
    const NAMES: &[&str] = &["SSH_AUTH_SOCK", "GPG_AGENT_INFO", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS", "KRB5CCNAME"];
    let upper = name.to_ascii_uppercase();
    NAMES.contains(&upper.as_str())
        || upper.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| WORDS.contains(&w))
        || SUFFIXES.iter().any(|s| upper.ends_with(s))
}

/// What the helper was asked to do.
#[derive(Debug, Default, PartialEq)]
struct Request {
    writable: Vec<PathBuf>,
    /// Empty: everything is readable.
    readable: Vec<PathBuf>,
    connect: Option<Vec<u16>>,
    limits: Vec<(String, u64)>,
    /// Namespace isolation (`--isolate` and its options).
    isolate: Option<isolate::Plan>,
}

const USAGE: &str = "usage: gauntlet __sandbox [--write <path>]... [--read <path>]... [--net none|<port>,...] \
                     [--limit <name>=<n>]... [--isolate --project <dir> [--home <dir>] [--keep <path>]... \
                     [--hide <pattern>]... [--netns none|proxy:<socket>]] -- <program> [args...]";

/// `gauntlet __sandbox [--write <path>]... [--net ...] [--limit ...] -- <program> [args...]`:
/// restrict this process, then exec the program.
pub fn helper(args: &[String]) -> ! {
    let (request, command) = match parse(args) {
        Ok(parsed) => parsed,
        Err(e) => fail(&e),
    };
    let Some((program, program_args)) = command.split_first() else { fail("no program given") };
    if let Some(plan) = &request.isolate {
        // Namespaces first (this process is still single-threaded), then fork:
        // only the child gets here past `fork`.
        let proxy = isolate::enter(plan).unwrap_or_else(|e| fail(&e));
        let env = proxy.as_ref().map(isolate::proxy_env).unwrap_or_default();
        isolate::fork(proxy).unwrap_or_else(|e| fail(&e));
        std::env::set_var("TMPDIR", "/tmp");
        for (key, value) in env {
            std::env::set_var(key, value);
        }
    }
    if let Err(e) = restrict(&request) {
        fail(&e);
    }
    let err = Command::new(program).args(program_args).exec();
    fail(&format!("can't run {program}: {err}"))
}

fn parse(args: &[String]) -> Result<(Request, Vec<String>), String> {
    let mut request = Request::default();
    let mut rest = args.iter();
    loop {
        match rest.next().map(String::as_str) {
            Some("--write") => request.writable.push(PathBuf::from(rest.next().ok_or("--write needs a path")?)),
            Some("--read") => request.readable.push(PathBuf::from(rest.next().ok_or("--read needs a path")?)),
            Some("--net") => {
                let spec = rest.next().ok_or("--net needs `none` or ports")?;
                let ports = if spec == "none" {
                    Vec::new()
                } else {
                    spec.split(',').map(|p| p.parse::<u16>().map_err(|_| format!("--net: bad port {p}"))).collect::<Result<_, _>>()?
                };
                request.connect = Some(ports);
            }
            Some("--isolate") => {
                request.isolate.get_or_insert_with(isolate::Plan::default);
            }
            Some(flag @ ("--project" | "--home" | "--keep" | "--hide" | "--netns" | "--upper" | "--work")) => {
                let value = rest.next().ok_or(format!("{flag} needs a value"))?;
                let plan = request.isolate.as_mut().ok_or(format!("{flag} needs --isolate first"))?;
                match flag {
                    "--project" => plan.project = PathBuf::from(value),
                    "--home" => plan.home = Some(PathBuf::from(value)),
                    "--keep" => plan.keep.push(PathBuf::from(value)),
                    "--hide" => plan.hide.push(value.clone()),
                    "--upper" => plan.overlay.get_or_insert_with(Default::default).0 = PathBuf::from(value),
                    "--work" => plan.overlay.get_or_insert_with(Default::default).1 = PathBuf::from(value),
                    _ => {
                        plan.net = match value.strip_prefix("proxy:") {
                            Some(socket) => isolate::Net::Proxy(PathBuf::from(socket)),
                            None if value == "none" => isolate::Net::Empty,
                            None => return Err(format!("--netns: expected none or proxy:<socket>, got {value}")),
                        }
                    }
                }
            }
            Some("--limit") => {
                let spec = rest.next().ok_or("--limit needs name=value")?;
                let (name, value) = spec.split_once('=').ok_or("--limit needs name=value")?;
                let value = value.parse::<u64>().map_err(|_| format!("--limit: bad value {value}"))?;
                request.limits.push((name.to_string(), value));
            }
            Some("--") => break,
            _ => return Err(USAGE.into()),
        }
    }
    Ok((request, rest.cloned().collect()))
}

#[cfg(target_os = "linux")]
fn restrict(request: &Request) -> Result<(), String> {
    landlock(request)?;
    // Landlock set no_new_privs, which seccomp needs.
    seccomp()?;
    rlimits(&request.limits)
}

/// Fail closed: there's nothing to confine the command with.
#[cfg(not(target_os = "linux"))]
fn restrict(_request: &Request) -> Result<(), String> {
    Err(format!("the sandbox helper needs Linux (Landlock), and this is {}", std::env::consts::OS))
}

/// Read and execute everywhere (or only beneath `--read`); full access only
/// beneath `writable`; optionally TCP connect only to some ports; scoped signals and abstract
/// unix sockets where the kernel supports them.
#[cfg(target_os = "linux")]
fn landlock(request: &Request) -> Result<(), String> {
    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .and_then(|r| r.scope(make_bitflags!(Scope::{AbstractUnixSocket | Signal})))
        .map_err(|e| format!("landlock: {e}"))?;
    if request.connect.is_some() {
        ruleset = ruleset.handle_access(AccessNet::ConnectTcp).map_err(|e| format!("landlock: {e}"))?;
    }
    let ports = request.connect.iter().flatten().map(|p| Ok::<_, landlock::RulesetError>(NetPort::new(*p, AccessNet::ConnectTcp)));
    // Without --read, everything is readable. Paths that don't exist (inside
    // the namespaces, e.g. a TMPDIR under the replaced /tmp) are skipped.
    let all = [PathBuf::from("/")];
    let exists = |paths: &[PathBuf]| paths.iter().filter(|p| p.exists()).cloned().collect::<Vec<_>>();
    let readable = if request.readable.is_empty() { all.to_vec() } else { exists(&request.readable) };
    let writable = exists(&request.writable);
    let status = ruleset
        .create()
        .and_then(|r| r.add_rules(path_beneath_rules(&readable, AccessFs::from_read(TARGET_ABI))))
        .and_then(|r| r.add_rules(path_beneath_rules(&writable, AccessFs::from_all(TARGET_ABI))))
        .and_then(|r| r.add_rules(ports))
        .and_then(|r| r.restrict_self())
        .map_err(|e| format!("landlock: {e}"))?;
    // Fail closed: never run the command unconfined by accident.
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err("landlock: the kernel didn't enforce the ruleset".into());
    }
    Ok(())
}

/// The seccomp filter: everything is allowed except these, which fail with
/// EPERM. None of them is needed to build, test or run ordinary programs.
#[cfg(target_os = "linux")]
fn seccomp_filter() -> Result<Option<BpfProgram>, String> {
    let Ok(arch) = std::env::consts::ARCH.try_into() else { return Ok(None) };
    let blocked = [
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_bpf,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_perf_event_open,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_reboot,
        libc::SYS_open_by_handle_at,
        libc::SYS_userfaultfd,
    ];
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = blocked.into_iter().map(|n| (n as i64, Vec::new())).collect();
    // ioctl(fd, TIOCSTI / TIOCLINUX, ...): typing into a terminal, possibly
    // another one of yours (the sandbox can open ptys).
    let ioctl = |request: libc::c_ulong| -> Result<SeccompRule, String> {
        let condition = SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, request as u64).map_err(|e| e.to_string())?;
        SeccompRule::new(vec![condition]).map_err(|e| e.to_string())
    };
    rules.insert(libc::SYS_ioctl as i64, vec![ioctl(libc::TIOCSTI)?, ioctl(libc::TIOCLINUX as libc::c_ulong)?]);
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(libc::EPERM as u32), arch)
        .map_err(|e| format!("seccomp: {e}"))?;
    BpfProgram::try_from(filter).map(Some).map_err(|e| format!("seccomp: {e}"))
}

#[cfg(target_os = "linux")]
fn seccomp() -> Result<(), String> {
    match seccomp_filter()? {
        Some(program) => seccompiler::apply_filter(&program).map_err(|e| format!("seccomp: {e}")),
        // An architecture seccompiler doesn't know: Landlock still applies.
        None => Ok(()),
    }
}

/// Lower the limits (never raise them) and turn off core dumps.
#[cfg(target_os = "linux")]
fn rlimits(limits: &[(String, u64)]) -> Result<(), String> {
    let set = |resource, value: u64| -> Result<(), String> {
        let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if unsafe { libc::getrlimit(resource, &mut current) } != 0 {
            return Err(format!("getrlimit: {}", std::io::Error::last_os_error()));
        }
        // Only ever lower: the hard limit to `value`, the soft one to at most that.
        let hard = (value as libc::rlim_t).min(current.rlim_max);
        let new = libc::rlimit { rlim_cur: current.rlim_cur.min(hard), rlim_max: hard };
        if unsafe { libc::setrlimit(resource, &new) } != 0 {
            return Err(format!("setrlimit: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    };
    set(libc::RLIMIT_CORE, 0)?;
    for (name, value) in limits {
        let resource = match name.as_str() {
            "cpu" => libc::RLIMIT_CPU,
            "file_size" => libc::RLIMIT_FSIZE,
            "processes" => libc::RLIMIT_NPROC,
            "memory" => libc::RLIMIT_AS,
            other => return Err(format!("--limit: unknown limit {other} (cpu, file_size, processes, memory)")),
        };
        set(resource, *value)?;
    }
    Ok(())
}

fn fail(message: &str) -> ! {
    eprintln!("gauntlet sandbox: {message}");
    std::process::exit(126)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_recognised_by_name() {
        let names = [
            "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "PGPASSWORD",
            "NPM_TOKEN", "HF_TOKEN", "GOOGLE_APPLICATION_CREDENTIALS", "SSH_AUTH_SOCK", "DOCKER_AUTH_CONFIG", "XAUTHORITY",
            "DBUS_SESSION_BUS_ADDRESS", "my_db_password",
        ];
        for name in names {
            assert!(is_secret(name), "{name} should be removed");
        }
        let fine = ["PATH", "HOME", "LANG", "TERM", "GIT_AUTHOR_NAME", "CARGO_HOME", "RUSTUP_TOOLCHAIN", "NIX_PATH", "TMPDIR", "SHELL"];
        for name in fine {
            assert!(!is_secret(name), "{name} should stay");
        }
        let all = ["PATH", "GITHUB_TOKEN", "NPM_TOKEN"].map(String::from);
        assert_eq!(secret_vars(all, &["NPM_TOKEN".to_string()]), ["GITHUB_TOKEN"]);
    }

    #[test]
    fn command_passes_the_hardening_to_the_helper_and_drops_secrets() {
        let hardening = Hardening { connect: Some(vec![80, 443]), limits: Limits { cpu: Some(60), ..Limits::default() }, keep_env: vec![], ..Hardening::default() };
        let policy = BashPolicy::Landlock { exe: "/gauntlet".into(), writable: vec!["/w".into()], abi: 7, hardening, isolation: None };
        // An env var set for this test process: the command must remove it.
        std::env::set_var("GAUNTLET_TEST_SANDBOX_TOKEN", "x");
        let cmd = policy.command("true").unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            ["__sandbox", "--write", "/w", "--net", "80,443", "--limit", "cpu=60", "--limit", "file_size=17179869184", "--", "bash", "-c", "true"]
        );
        assert!(cmd.get_envs().any(|(k, v)| k == "GAUNTLET_TEST_SANDBOX_TOKEN" && v.is_none()));
        let none = BashPolicy::Landlock { exe: "/g".into(), writable: vec![], abi: 7, hardening: Hardening { connect: Some(vec![]), ..Hardening::default() }, isolation: None };
        assert!(none.command("true").unwrap().get_args().any(|a| a == "none"));
        let reads = BashPolicy::Landlock { exe: "/g".into(), writable: vec![], abi: 7, hardening: Hardening { readable: Some(vec!["/usr".into(), "/p".into()]), ..Hardening::default() }, isolation: None };
        let args: Vec<_> = reads.command("true").unwrap().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[1..5], ["--read", "/usr", "--read", "/p"]);
    }

    #[test]
    fn default_reads_skip_credentials_and_the_rest_of_home() {
        let home = std::env::temp_dir().join(format!("gauntlet-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for dir in [".cargo/bin", ".cargo/registry", ".ssh", ".config/git", ".config/secrets", ".rustup"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        for file in [".cargo/credentials.toml", ".gitconfig", ".npmrc", ".ssh/id_ed25519"] {
            std::fs::write(home.join(file), "x").unwrap();
        }
        let home = home.canonicalize().unwrap();
        let paths = default_readable(Some(&home));
        let in_home: Vec<String> = paths.iter().filter_map(|p| p.strip_prefix(&home).ok()).map(|p| p.display().to_string()).collect();
        assert_eq!(in_home, [".cargo/bin", ".cargo/registry", ".rustup", ".gitconfig", ".config/git"]);
        // System dirs that exist are there, canonical and once each.
        assert!(paths.contains(&PathBuf::from("/etc")));
        assert!(!paths.contains(&home));
        let mut unique = paths.clone();
        unique.dedup();
        assert_eq!(unique.len(), paths.len());
    }

    #[test]
    fn helper_arguments_parse() {
        let args: Vec<String> = ["--write", "/a", "--net", "443,8080", "--limit", "cpu=5", "--", "bash", "-c", "x"].map(String::from).into();
        let (request, command) = parse(&args).unwrap();
        assert_eq!(request, Request { writable: vec!["/a".into()], readable: vec![], connect: Some(vec![443, 8080]), limits: vec![("cpu".into(), 5)], isolate: None });
        assert_eq!(command, ["bash", "-c", "x"]);
        assert!(parse(&["--net".to_string(), "http".to_string()]).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_seccomp_filter_builds() {
        assert!(seccomp_filter().unwrap().is_some_and(|p| !p.is_empty()));
    }

    /// In a forked child (the filter is built before the fork, so the child
    /// only makes system calls): keyctl and TIOCSTI fail with EPERM, an
    /// ordinary ioctl doesn't.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_seccomp_filter_blocks_keyrings_and_terminal_injection() {
        let program = seccomp_filter().unwrap().expect("a supported architecture");
        let errno = || std::io::Error::last_os_error().raw_os_error();
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                if seccompiler::apply_filter(&program).is_err() {
                    libc::_exit(10);
                }
                // keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0)
                if libc::syscall(libc::SYS_keyctl, 0, -3, 0) != -1 || errno() != Some(libc::EPERM) {
                    libc::_exit(11);
                }
                let c = b'x';
                if libc::ioctl(0, libc::TIOCSTI, &c) != -1 || errno() != Some(libc::EPERM) {
                    libc::_exit(12);
                }
                let mut size: libc::winsize = std::mem::zeroed();
                if libc::ioctl(0, libc::TIOCGWINSZ, &mut size) == -1 && errno() == Some(libc::EPERM) {
                    libc::_exit(13);
                }
                libc::_exit(0);
            }
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert!(libc::WIFEXITED(status), "child crashed: {status}");
            assert_eq!(libc::WEXITSTATUS(status), 0, "10 apply, 11 keyctl, 12 TIOCSTI, 13 ordinary ioctl");
        }
    }
}
