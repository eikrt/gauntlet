//! The Podman backend (`gauntlet.agent.sandbox = "podman"`): bash runs in a
//! rootless container instead of under the Landlock helper.
//!
//! One long-lived container per configuration (created on the first command,
//! removed when gauntlet drops it or exits): the image you choose, your uid
//! inside (`--userns=keep-id`), only the project (and `writable` dirs)
//! mounted, at the same paths. Files matching `hide` get `/dev/null` mounted
//! over them. Commands run with `podman exec`; each records its PID inside
//! so stopping it kills it in the container too, not just the `podman exec`
//! client. Nothing from your environment is passed in.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use std::path::PathBuf;

/// `gauntlet.agent.podman = { image, args }`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub image: String,
    /// Extra `podman run` arguments (e.g. `--cpus=2`).
    pub args: Vec<String>,
}

pub const DEFAULT_IMAGE: &str = "docker.io/library/buildpack-deps:stable";

impl Default for Settings {
    fn default() -> Self {
        Settings { image: DEFAULT_IMAGE.into(), args: Vec::new() }
    }
}

/// What a container is made from.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub settings: Settings,
    pub root: PathBuf,
    /// Extra writable dirs to mount (besides the root).
    pub mounts: Vec<PathBuf>,
    pub hide: Vec<String>,
    /// `network = "none"`.
    pub no_network: bool,
    /// `podman run --ulimit` / `--memory` from `gauntlet.agent.limits`.
    pub limits: Vec<String>,
}

#[derive(Debug)]
pub struct Container {
    pub spec: Spec,
    pub name: String,
    started: Mutex<bool>,
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// `podman` is on PATH.
pub fn available() -> Result<(), String> {
    match Command::new("podman").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status() {
        Ok(s) if s.success() => Ok(()),
        _ => Err("podman isn't installed (on NixOS: virtualisation.podman.enable = true; elsewhere your distribution's podman package)".into()),
    }
}

impl Container {
    pub fn new(spec: Spec) -> Container {
        let name = format!("gauntlet-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst));
        Container { spec, name, started: Mutex::new(false) }
    }

    /// Start the container if it isn't running (first command, or after it
    /// stopped). Also removes containers left behind by gauntlets that died.
    fn ensure(&self) -> Result<(), String> {
        let mut started = self.started.lock().unwrap();
        if *started && self.running() {
            return Ok(());
        }
        remove_stale();
        let _ = Command::new("podman").args(["rm", "-f", "-t", "0", &self.name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let out = Command::new("podman").args(self.run_args()).stdin(Stdio::null()).output().map_err(|e| format!("can't run podman: {e}"))?;
        if !out.status.success() {
            return Err(format!("podman couldn't start the container: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        *started = true;
        Ok(())
    }

    /// Whether the container has been started (false while another
    /// command is starting it).
    pub fn is_started(&self) -> bool {
        self.started.try_lock().is_ok_and(|s| *s)
    }

    pub fn image(&self) -> &str {
        &self.spec.settings.image
    }

    fn running(&self) -> bool {
        Command::new("podman")
            .args(["container", "exists", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// The `podman run` arguments.
    pub fn run_args(&self) -> Vec<String> {
        let s = &self.spec;
        let root = s.root.display().to_string();
        let mut args: Vec<String> = vec![
            "run".into(), "-d".into(), "--rm".into(), "--name".into(), self.name.clone(),
            "--label".into(), format!("gauntlet.pid={}", std::process::id()),
            "--userns=keep-id".into(), "--init".into(),
            "-e".into(), "HOME=/tmp".into(), "-e".into(), "TERM=dumb".into(),
            "-v".into(), format!("{root}:{root}"), "-w".into(), root.clone(),
        ];
        for dir in &s.mounts {
            let dir = dir.display().to_string();
            args.extend(["-v".into(), format!("{dir}:{dir}")]);
        }
        for file in crate::isolate::files_to_hide(&s.root, &s.hide) {
            args.extend(["-v".into(), format!("/dev/null:{}:ro", file.display())]);
        }
        if s.no_network {
            args.push("--network=none".into());
        }
        args.extend(s.limits.iter().cloned());
        args.extend(s.settings.args.iter().cloned());
        args.extend([s.settings.image.clone(), "sleep".into(), "infinity".into()]);
        args
    }

    /// The command that runs `script` in the container, and the one that
    /// kills it there.
    pub fn command(&self, script: &str) -> Result<(Command, Vec<String>), String> {
        self.ensure()?;
        let token = format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst));
        let pidfile = format!("/tmp/.gauntlet-{token}.pid");
        // A new session (when there's a setsid with -w, which waits: without
        // it, setsid forks and podman exec would return at once) whose leader
        // records its PID, so the kill reaches everything the command started.
        let wrapper = format!(
            r#"if setsid -w true 2>/dev/null; then exec setsid -w bash -c 'echo $$ > {pidfile}; exec bash -c "$1"' _ "$1"; else echo $$ > {pidfile}; exec bash -c "$1"; fi"#
        );
        let mut cmd = Command::new("podman");
        cmd.args(["exec", "-i", "-w", &self.spec.root.display().to_string(), &self.name, "bash", "-c", &wrapper, "_", script]);
        let kill = vec![
            "podman".into(), "exec".into(), self.name.clone(), "bash".into(), "-c".into(),
            format!("p=$(cat {pidfile} 2>/dev/null) && {{ kill -KILL -- -$p 2>/dev/null || kill -KILL $p; }}; rm -f {pidfile}"),
        ];
        Ok((cmd, kill))
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if *self.started.lock().unwrap() {
            let _ = Command::new("podman").args(["rm", "-f", "-t", "0", &self.name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

/// Remove containers of gauntlet processes that are gone.
fn remove_stale() {
    let Ok(out) = Command::new("podman")
        .args(["ps", "-a", "--filter", "label=gauntlet.pid", "--format", "{{.Names}} {{.Labels}}"])
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((name, labels)) = line.split_once(' ') else { continue };
        let pid = labels.split("gauntlet.pid:").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|p| p.parse::<i32>().ok());
        if let Some(pid) = pid {
            if pid != std::process::id() as i32 && unsafe { libc::kill(pid, 0) } != 0 {
                let _ = Command::new("podman").args(["rm", "-f", "-t", "0", name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(root: &std::path::Path) -> Spec {
        Spec {
            settings: Settings { image: "docker.io/library/debian:stable-slim".into(), args: vec![] },
            root: root.to_path_buf(),
            mounts: vec![],
            hide: vec![".env".into()],
            no_network: true,
            limits: vec!["--ulimit=cpu=60:60".into()],
        }
    }

    #[test]
    fn run_args_mount_only_the_project_and_hide_secrets() {
        let root = std::env::temp_dir().join(format!("gauntlet-podman-args-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".env"), "K=v").unwrap();
        let c = Container::new(spec(&root));
        let args = c.run_args().join(" ");
        let r = root.display();
        assert!(args.contains(&format!("-v {r}:{r} -w {r}")), "{args}");
        assert!(args.contains(&format!("-v /dev/null:{r}/.env:ro")), "{args}");
        assert!(args.contains("--userns=keep-id") && args.contains("--network=none") && args.contains("--ulimit=cpu=60:60"), "{args}");
        assert!(args.ends_with("docker.io/library/debian:stable-slim sleep infinity"), "{args}");
        assert!(!args.contains(&std::env::var("HOME").unwrap_or_default()) || std::env::var("HOME").unwrap_or_default().is_empty(), "the host home isn't mounted: {args}");
    }

    /// Starting the container (here: an image that can't be pulled) happens
    /// on the command's thread: spawn_bash returns at once, and the failure
    /// arrives as the command's result.
    #[test]
    fn the_container_starts_off_the_callers_thread() {
        if available().is_err() {
            eprintln!("skipped: podman isn't installed");
            return;
        }
        let root = std::env::temp_dir().join(format!("gauntlet-podman-start-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut s = spec(&root.canonicalize().unwrap());
        s.settings.image = "localhost:1/gauntlet-no-such-image:none".into();
        let policy = crate::sandbox::BashPolicy::Podman(std::sync::Arc::new(Container::new(s)));
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        let t = std::time::Instant::now();
        crate::agent::spawn_bash("echo hi", &policy, &root, std::time::Duration::from_secs(60), move |o| tx2.send(o).unwrap(), move |r| tx.send(r).unwrap()).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(200), "returned before podman ran: {:?}", t.elapsed());
        let first = rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(first.contains("starting the podman container") && first.contains("gauntlet-no-such-image"), "{first}");
        let done = rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(done.starts_with("error: podman couldn't start the container"), "{done}");
    }

    /// Against real Podman (skipped without it, or without the test image
    /// pulled): the project is shared, the home isn't, .env reads as empty,
    /// there's no network, and stopping a command kills it in the container.
    #[test]
    fn a_real_container() {
        if available().is_err() {
            eprintln!("skipped: podman isn't installed");
            return;
        }
        let have = Command::new("podman").args(["image", "exists", "docker.io/library/debian:stable-slim"]).status().is_ok_and(|s| s.success());
        if !have {
            eprintln!("skipped: podman pull docker.io/library/debian:stable-slim first");
            return;
        }
        let root = std::env::temp_dir().join(format!("gauntlet-podman-{}", std::process::id())).canonicalize().unwrap_or_else(|_| {
            let p = std::env::temp_dir().join(format!("gauntlet-podman-{}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            p.canonicalize().unwrap()
        });
        std::fs::write(root.join(".env"), "K=secret").unwrap();
        let c = Container::new(spec(&root));
        let run = |script: &str| {
            let (mut cmd, _) = c.command(script).unwrap();
            let out = cmd.output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let home = std::env::var("HOME").unwrap_or_default();
        let out = run(&format!(
            "echo made > made.txt; printf '[%s]' \"$(cat .env)\"; echo; test -e {home} && echo home-visible || echo home-hidden; (exec 3<>/dev/tcp/1.1.1.1/80) 2>/dev/null && echo net || echo no-net; id -u"
        ));
        assert_eq!(out.lines().collect::<Vec<_>>(), ["[]", "home-hidden", "no-net", &unsafe { libc::getuid() }.to_string()], "{out}");
        assert_eq!(std::fs::read_to_string(root.join("made.txt")).unwrap(), "made\n");
        // Kill: a long command stops inside the container, the container stays.
        let (mut cmd, kill) = c.command("while true; do date +%s%N > tick; sleep 0.2; done").unwrap();
        let mut child = cmd.spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(800));
        Command::new(&kill[0]).args(&kill[1..]).status().unwrap();
        let _ = child.wait();
        let tick = || std::fs::read_to_string(root.join("tick")).unwrap_or_default();
        let before = tick();
        std::thread::sleep(std::time::Duration::from_millis(700));
        assert!(!before.is_empty() && tick() == before, "the loop stopped inside the container");
        assert_eq!(run("echo still-up"), "still-up");
        let name = c.name.clone();
        drop(c);
        assert!(!Command::new("podman").args(["container", "exists", &name]).status().unwrap().success(), "removed on drop");
    }
}
