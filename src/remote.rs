//! A working directory on another machine (`/dir [user@]host:/path`): the
//! agent's file tools and bash go through `ssh` there.
//!
//! Every operation is one `ssh` command over a shared connection (a control
//! master), which makes them cheap after the first. They run with `BatchMode`,
//! so ssh never asks for anything on the TUI's terminal. When a host needs a
//! password (or a key passphrase, a one-time code, or a host key to be
//! accepted), `login` asks once with the TUI suspended and leaves a master
//! connection behind that the later commands use; `logout` closes those when
//! gauntlet exits.
//!
//! Nothing here is sandboxed: gauntlet's sandboxes confine local commands,
//! and a command on the remote host runs as the ssh user. Paths are kept
//! inside the remote root lexically (`..` can't leave it), but symlinks on
//! the remote side aren't followed up, so this is a convenience, not a
//! boundary.

use std::io::{Error, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Exit code of our remote snippets for "no such file".
const MISSING: i32 = 44;
/// How long a `login` connection outlives its last use.
const LOGIN_KEEP: &str = "4h";

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A directory on an ssh host.
#[derive(Debug, Clone, PartialEq)]
pub struct Remote {
    /// `host` or `user@host`, as given to ssh (so `~/.ssh/config` aliases work).
    pub host: String,
    /// Absolute path there.
    pub root: PathBuf,
}

/// Quote `s` for a POSIX shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Split `[user@]host:path`; `None` when `arg` is a local path. A first
/// component with a colon is only a host when it looks like one, and
/// anything starting with `/`, `.` or `~` is local.
pub fn parse(arg: &str) -> Option<(String, String)> {
    let (host, path) = arg.split_once(':')?;
    let name_ok = |s: &str| !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    let ok = match host.split_once('@') {
        Some((user, host)) => name_ok(user) && name_ok(host),
        None => name_ok(host) && !host.starts_with('.'),
    };
    ok.then(|| (host.to_string(), path.to_string()))
}

/// Lexically normalize `path` under `root`; `None` if it leaves the root.
pub fn normalize(root: &Path, path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in root.join(path).components() {
        match part {
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.starts_with(root).then_some(out)
}

#[cfg(not(test))]
fn program() -> std::ffi::OsString {
    "ssh".into()
}

/// Tests have no ssh server: a script that takes ssh's arguments and runs
/// the command with the local shell instead. `GAUNTLET_TEST_SSH=<program>`
/// (with `GAUNTLET_TEST_SSH_HOST`) runs them through a real ssh.
#[cfg(test)]
fn program() -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    static FAKE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(real) = std::env::var_os("GAUNTLET_TEST_SSH") {
        return real;
    }
    FAKE.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("gauntlet-fake-ssh-{}", std::process::id()));
        std::fs::write(&path, "#!/bin/sh\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift 2\nexec sh -c \"$1\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    })
    .clone()
    .into()
}

/// ssh with the shared connection's socket; the caller adds the rest.
fn shared() -> Command {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map_or_else(std::env::temp_dir, PathBuf::from);
    let mut cmd = Command::new(program());
    cmd.arg("-o").arg(format!("ControlPath={}", dir.join("gauntlet-ssh-%C").display()));
    cmd
}

fn ssh(host: &str) -> Command {
    let mut cmd = shared();
    cmd.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ControlMaster=auto", "-o", "ControlPersist=120"]);
    cmd.arg("--").arg(host);
    cmd
}

/// Hosts with a master connection from `login`.
static LOGINS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Log in to `host` interactively: ssh asks on the terminal (which must be
/// the user's, not the TUI's) for whatever it needs, then goes to the
/// background as the master connection for the commands that follow. It
/// stays until `logout`, or for `LOGIN_KEEP` idle if gauntlet dies first.
pub fn login(host: &str) -> Result<(), String> {
    let status = shared()
        .args(["-f", "-N", "-o", "ControlMaster=yes", "-o", &format!("ControlPersist={LOGIN_KEEP}"), "-o", "ConnectTimeout=20"])
        .arg("--")
        .arg(host)
        .status()
        .map_err(|e| format!("can't run ssh: {e}"))?;
    if !status.success() {
        return Err(format!("ssh couldn't log in to {host}"));
    }
    let mut logins = LOGINS.lock().unwrap();
    if !logins.iter().any(|h| h == host) {
        logins.push(host.to_string());
    }
    Ok(())
}

/// Close the connections `login` opened.
pub fn logout() {
    for host in LOGINS.lock().unwrap().drain(..) {
        let _ = shared().args(["-O", "exit", "--", &host]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

/// Why `Remote::connect` failed.
#[derive(Debug)]
pub enum ConnectError {
    /// ssh needs something typed (a password, a passphrase, a host key
    /// accepted): `login` can get it.
    Login(String),
    Other(String),
}

/// Run `script` with bash on `host` (stdin: `input`, or nothing).
fn run(host: &str, script: &str, input: Option<&[u8]>) -> std::io::Result<Output> {
    let mut child = ssh(host)
        // One argument, run by the login shell: `exec bash -c '…'` reads the
        // same in sh, bash, zsh and fish.
        .arg(format!("exec bash -c {}", quote(script)))
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::new(e.kind(), format!("can't run ssh: {e}")))?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // A failed write shows up as the command's exit status.
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output()?;
    // 255 is ssh's own failure (no connection, no authentication).
    if out.status.code() == Some(255) {
        let why = last_line(&out.stderr);
        // With a password login this means the shared connection is gone.
        let kind = if needs_login(&why) { ErrorKind::PermissionDenied } else { ErrorKind::Other };
        return Err(Error::new(kind, format!("ssh {host}: {why}")));
    }
    Ok(out)
}

/// ssh gave up because it wasn't allowed to ask.
fn needs_login(stderr: &str) -> bool {
    stderr.contains("Permission denied") || stderr.contains("Host key verification failed")
}

fn last_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim().to_string()
}

/// A failed remote snippet as an io error.
fn failure(out: &Output) -> Error {
    match out.status.code() {
        Some(MISSING) => Error::new(ErrorKind::NotFound, "no such file or directory"),
        _ => Error::other(last_line(&out.stderr)),
    }
}

impl Remote {
    /// Check that `path` (relative to the remote home when not absolute) is
    /// a directory on `host`, and resolve it.
    pub fn connect(host: &str, path: &str) -> Result<Remote, ConnectError> {
        // Quoting would stop the remote shell expanding `~`; relative paths
        // start at the home directory anyway.
        let path = path.strip_prefix("~/").unwrap_or(if path == "~" { "" } else { path });
        let script = if path.is_empty() { "cd && pwd -P".to_string() } else { format!("cd -- {} && pwd -P", quote(path)) };
        let out = run(host, &script, None).map_err(|e| match e.kind() {
            ErrorKind::PermissionDenied => ConnectError::Login(e.to_string()),
            _ => ConnectError::Other(e.to_string()),
        })?;
        if !out.status.success() {
            return Err(ConnectError::Other(format!("{host}: {}", last_line(&out.stderr))));
        }
        let root = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if !root.is_absolute() {
            return Err(ConnectError::Other(format!("{host}: unexpected answer to pwd")));
        }
        Ok(Remote { host: host.to_string(), root })
    }

    /// `host:/path`, for the UI.
    pub fn label(&self) -> String {
        format!("{}:{}", self.host, self.root.display())
    }

    fn sh(&self, script: &str, input: Option<&[u8]>) -> std::io::Result<Output> {
        run(&self.host, script, input)
    }

    pub fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        let p = quote(&path.to_string_lossy());
        let out = self.sh(&format!("[ -e {p} ] || exit {MISSING}; exec cat -- {p}"), None)?;
        if out.status.success() { Ok(out.stdout) } else { Err(failure(&out)) }
    }

    /// Write through a temp file in the same directory, so a dropped
    /// connection can't leave half a file.
    pub fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let p = quote(&path.to_string_lossy());
        let script = format!(
            "set -e; d=$(dirname -- {p}); mkdir -p -- \"$d\"; t=$(mktemp \"$d/.gauntlet.XXXXXX\"); \
             trap 'rm -f -- \"$t\"' EXIT; cat > \"$t\"; \
             if [ -e {p} ]; then chmod --reference={p} \"$t\" 2>/dev/null || true; else chmod 644 \"$t\"; fi; mv -f -- \"$t\" {p}"
        );
        let out = self.sh(&script, Some(bytes))?;
        if out.status.success() { Ok(()) } else { Err(failure(&out)) }
    }

    pub fn remove(&self, path: &Path) -> std::io::Result<()> {
        let out = self.sh(&format!("rm -f -- {}", quote(&path.to_string_lossy())), None)?;
        if out.status.success() { Ok(()) } else { Err(failure(&out)) }
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.sh(&format!("[ -d {} ]", quote(&path.to_string_lossy())), None).is_ok_and(|o| o.status.success())
    }

    /// Entries of `dir`: (name, is a directory).
    pub fn list(&self, dir: &Path) -> std::io::Result<Vec<(String, bool)>> {
        let out = self.sh(&format!("cd -- {} && exec ls -1Ap", quote(&dir.to_string_lossy())), None)?;
        if !out.status.success() {
            return Err(failure(&out));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| match l.strip_suffix('/') {
                Some(name) => (name.to_string(), true),
                None => (l.to_string(), false),
            })
            .collect())
    }

    /// The command that runs `script` with bash in the remote root, and the
    /// one that kills it there (killing the local ssh wouldn't: without a
    /// terminal the remote command just keeps going).
    pub fn command(&self, script: &str) -> (Command, Vec<String>) {
        let token = format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst));
        let pidfile = format!("/tmp/.gauntlet-{token}.pid");
        // As in the podman wrapper: a new session whose leader records its
        // PID, so the kill reaches everything the command started.
        let wrapper = format!(
            "cd -- {root} || exit 125\n\
             export PAGER=cat GIT_PAGER=cat NO_COLOR=1\n\
             if setsid -w true 2>/dev/null; then setsid -w bash -c 'echo $$ > {pidfile}; exec bash -c \"$1\"' _ \"$1\"; \
             else bash -c 'echo $$ > {pidfile}; exec bash -c \"$1\"' _ \"$1\"; fi\n\
             s=$?; rm -f {pidfile}; exit $s",
            root = quote(&self.root.to_string_lossy()),
        );
        let mut cmd = ssh(&self.host);
        cmd.arg(format!("exec bash -c {} _ {}", quote(&wrapper), quote(script)));
        let kill = format!("p=$(cat {pidfile} 2>/dev/null) && {{ kill -KILL -- -$p 2>/dev/null || kill -KILL $p; }}; rm -f {pidfile}");
        let mut argv: Vec<String> = ssh(&self.host).get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        argv.insert(0, program().to_string_lossy().into_owned());
        argv.push(format!("exec bash -c {}", quote(&kill)));
        (cmd, argv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_arguments_are_told_from_local_paths() {
        assert_eq!(parse("box:/srv/app"), Some(("box".into(), "/srv/app".into())));
        assert_eq!(parse("me@box.example.org:proj"), Some(("me@box.example.org".into(), "proj".into())));
        assert_eq!(parse("box:"), Some(("box".into(), String::new())));
        for local in ["/srv/app", "./a:b", "../x:y", "~/a:b", "plain", "-oProxyCommand=x:/", "a b:/c", "@box:/x", "me@:/x"] {
            assert_eq!(parse(local), None, "{local}");
        }
    }

    #[test]
    fn remote_paths_stay_under_the_root() {
        let root = Path::new("/srv/app");
        assert_eq!(normalize(root, "src/./main.rs"), Some(PathBuf::from("/srv/app/src/main.rs")));
        assert_eq!(normalize(root, "src/../Cargo.toml"), Some(PathBuf::from("/srv/app/Cargo.toml")));
        assert_eq!(normalize(root, "/srv/app/x"), Some(PathBuf::from("/srv/app/x")));
        assert_eq!(normalize(root, "../other"), None);
        assert_eq!(normalize(root, "/etc/passwd"), None);
        assert_eq!(normalize(root, "a/../../../etc"), None);
    }

    fn remote(name: &str) -> Remote {
        let dir = std::env::temp_dir().join(format!("gauntlet-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("it's a dir")).unwrap();
        let host = std::env::var("GAUNTLET_TEST_SSH_HOST").unwrap_or_else(|_| "box".into());
        Remote::connect(&host, &dir.to_string_lossy()).unwrap()
    }

    #[test]
    fn files_are_read_written_listed_and_removed() {
        let r = remote("files");
        assert!(Remote::connect(&r.host, &r.root.join("nope").to_string_lossy()).is_err());
        let file = r.root.join("it's a dir/new dir/a $file.txt");
        assert_eq!(r.read(&file).unwrap_err().kind(), ErrorKind::NotFound);
        r.write(&file, b"one\ntwo\n").unwrap();
        assert_eq!(r.read(&file).unwrap(), b"one\ntwo\n");
        r.write(&file, b"three").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"three");
        assert!(r.is_dir(&r.root.join("it's a dir")) && !r.is_dir(&file));
        assert_eq!(r.list(&r.root.join("it's a dir")).unwrap(), [("new dir".to_string(), true)]);
        assert_eq!(r.list(file.parent().unwrap()).unwrap(), [("a $file.txt".to_string(), false)], "no temp file left behind");
        r.remove(&file).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn the_file_tools_and_bash_work_through_it() {
        use crate::agent::{spawn_bash, Mode, Prepared, Workspace};
        use crate::sandbox::BashPolicy;
        use serde_json::json;
        use std::sync::mpsc;
        use std::time::Duration;
        let r = remote("tools");
        std::fs::write(r.root.join("a.txt"), "hello\n").unwrap();
        let mut w = Workspace::new(r.root.clone(), BashPolicy::Remote(r.clone()));
        let call = |w: &mut Workspace, tool: &str, args: serde_json::Value| w.prepare(tool, &args.to_string(), Mode::Auto).unwrap();
        let Prepared::Done { result, ok: false, .. } = call(&mut w, "read", json!({"path": "../x"})) else { panic!() };
        assert!(result.contains("outside the working directory"), "{result}");
        let Prepared::Done { result, ok: true, .. } = call(&mut w, "read", json!({"path": "."})) else { panic!() };
        assert_eq!(result, "a.txt\nit's a dir/");
        let edit = json!({"path": "a.txt", "old_string": "hello", "new_string": "bye"});
        let Prepared::Done { ok: false, .. } = call(&mut w, "edit", edit.clone()) else { panic!("an edit needs a read first") };
        let Prepared::Done { result, ok: true, .. } = call(&mut w, "read", json!({"path": "a.txt"})) else { panic!() };
        assert!(result.contains("hello"), "{result}");
        let Prepared::Change(change) = call(&mut w, "edit", edit) else { panic!() };
        w.apply(&change).unwrap();
        assert_eq!(std::fs::read_to_string(r.root.join("a.txt")).unwrap(), "bye\n");
        let Prepared::Change(change) = call(&mut w, "write", json!({"path": "sub/b.txt", "content": "new"})) else { panic!() };
        w.apply(&change).unwrap();
        assert!(w.undo().unwrap().contains("removed"));
        assert!(!r.root.join("sub/b.txt").exists());
        assert!(w.undo().unwrap().contains("restored"));
        assert_eq!(std::fs::read_to_string(r.root.join("a.txt")).unwrap(), "hello\n");

        // bash runs in the remote root, with quotes intact.
        let (tx, rx) = mpsc::channel();
        let script = "pwd; echo \"it's $NO_COLOR\"; cat a.txt >&2; exit 3";
        spawn_bash(script, &w.bash, &w.root, Duration::from_secs(20), |_| {}, move |out| tx.send(out).unwrap()).unwrap();
        let out = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(out, format!("exit code 3\n{}\nit's 1\nhello", r.root.display()));

        // Killing it stops the command where it runs, not just the local ssh.
        let (tx, rx) = mpsc::channel();
        let script = "echo started; sleep 31.4159; touch survived";
        let handle = spawn_bash(script, &w.bash, &w.root, Duration::from_secs(60), |_| {}, move |out| tx.send(out).unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        handle.kill();
        let out = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(out.starts_with("cancelled by the user"), "{out}");
        std::thread::sleep(Duration::from_millis(300));
        let running = Command::new("pgrep").args(["-f", "^sleep 31.4159"]).output().unwrap();
        assert!(running.stdout.is_empty(), "the remote command is still running");
        assert!(!r.root.join("survived").exists());
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
