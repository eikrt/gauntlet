//! Landlock confinement for the agent's bash commands.
//!
//! Commands run through a helper: gauntlet re-executes itself as
//! `gauntlet __sandbox --write <dir>... -- bash -c <script>`. The helper is a
//! fresh single-threaded process that restricts itself with Landlock and then
//! execs the command, which (with everything it spawns) inherits the
//! restriction. The whole filesystem stays readable and executable; writes
//! are only allowed beneath the `--write` paths. Network access isn't
//! restricted.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use landlock::{
    path_beneath_rules, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, ABI,
};

/// First argument that turns gauntlet into the sandbox helper.
pub const HELPER: &str = "__sandbox";

/// Landlock ABI the rules are written for; older kernels get the subset
/// they support (writes are restricted from ABI 1 on).
const TARGET_ABI: ABI = ABI::V5;

/// The running kernel's Landlock ABI version, or `None` if Landlock isn't
/// built in or not enabled at boot.
pub fn kernel_abi() -> Option<u32> {
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    let version = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
    (version > 0).then_some(version as u32)
}

/// How the agent's bash commands run.
#[derive(Debug, Clone)]
pub enum BashPolicy {
    /// Through the Landlock helper; writes only beneath `writable`.
    Landlock { exe: PathBuf, writable: Vec<PathBuf>, abi: u32 },
    /// `gauntlet.agent.sandbox = false`.
    Unconfined,
    /// A sandbox was asked for but can't be set up: bash is refused.
    Unavailable(String),
}

impl BashPolicy {
    /// Landlock if the kernel has it, else `Unavailable` (fail closed).
    pub fn landlock(writable: Vec<PathBuf>) -> BashPolicy {
        let Some(abi) = kernel_abi() else {
            return BashPolicy::Unavailable(
                "Landlock isn't available on this kernel, so bash is disabled \
                 (set gauntlet.agent.sandbox = false to run commands unconfined)"
                    .into(),
            );
        };
        match std::env::current_exe() {
            Ok(exe) => BashPolicy::Landlock { exe, writable, abi },
            Err(e) => BashPolicy::Unavailable(format!("can't find gauntlet's own executable for the sandbox helper: {e}")),
        }
    }

    /// The command that runs `bash -c script` under this policy.
    pub fn command(&self, script: &str) -> Result<Command, String> {
        match self {
            BashPolicy::Unavailable(why) => Err(why.clone()),
            BashPolicy::Unconfined => {
                let mut cmd = Command::new("bash");
                cmd.arg("-c").arg(script);
                Ok(cmd)
            }
            BashPolicy::Landlock { exe, writable, .. } => {
                let mut cmd = Command::new(exe);
                cmd.arg(HELPER);
                for path in writable {
                    cmd.arg("--write").arg(path);
                }
                cmd.args(["--", "bash", "-c", script]);
                Ok(cmd)
            }
        }
    }

    /// One line for the UI.
    pub fn describe(&self) -> String {
        match self {
            BashPolicy::Landlock { writable, abi, .. } => {
                let dirs: Vec<String> = writable.iter().map(|p| p.display().to_string()).collect();
                format!("bash sandboxed with Landlock (ABI {abi}): writes only in {}", dirs.join(", "))
            }
            BashPolicy::Unconfined => "bash is NOT sandboxed (gauntlet.agent.sandbox = false)".into(),
            BashPolicy::Unavailable(why) => why.clone(),
        }
    }
}

/// `gauntlet __sandbox [--write <path>]... -- <program> [args...]`:
/// restrict this process with Landlock, then exec the program.
pub fn helper(args: &[String]) -> ! {
    let mut writable = Vec::new();
    let mut rest = args.iter();
    loop {
        match rest.next().map(String::as_str) {
            Some("--write") => match rest.next() {
                Some(path) => writable.push(PathBuf::from(path)),
                None => fail("--write needs a path"),
            },
            Some("--") => break,
            _ => fail("usage: gauntlet __sandbox [--write <path>]... -- <program> [args...]"),
        }
    }
    let command: Vec<&String> = rest.collect();
    let Some((program, program_args)) = command.split_first() else { fail("no program given") };
    if let Err(e) = restrict(&writable) {
        fail(&e);
    }
    let err = Command::new(program).args(program_args).exec();
    fail(&format!("can't run {program}: {err}"))
}

/// Read and execute everywhere; full access only beneath `writable`.
fn restrict(writable: &[PathBuf]) -> Result<(), String> {
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .and_then(|r| r.create())
        .and_then(|r| r.add_rules(path_beneath_rules([Path::new("/")], AccessFs::from_read(TARGET_ABI))))
        .and_then(|r| r.add_rules(path_beneath_rules(writable, AccessFs::from_all(TARGET_ABI))))
        .and_then(|r| r.restrict_self())
        .map_err(|e| format!("landlock: {e}"))?;
    // Fail closed: never run the command unconfined by accident.
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err("landlock: the kernel didn't enforce the ruleset".into());
    }
    Ok(())
}

fn fail(message: &str) -> ! {
    eprintln!("gauntlet sandbox: {message}");
    std::process::exit(126)
}
