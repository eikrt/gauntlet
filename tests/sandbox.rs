//! The Landlock helper, run through the real binary: writes are confined to
//! the `--write` paths, reads and execution are not.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command;

fn dirs(name: &str) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("gauntlet-sandbox-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (work, outside) = (base.join("work"), base.join("outside"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    (work.canonicalize().unwrap(), outside.canonicalize().unwrap())
}

fn sandboxed(work: &PathBuf, script: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gauntlet"))
        .args(["__sandbox", "--write"])
        .arg(work)
        .args(["--write", "/dev/null", "--", "bash", "-c", script])
        .current_dir(work)
        .output()
        .unwrap()
}

#[test]
fn writes_are_confined_to_writable_paths() {
    let (work, outside) = dirs("writes");
    std::os::unix::fs::symlink(&outside, work.join("link")).unwrap();
    let script = format!(
        "echo in > in.txt || exit 10
         echo x > {o}/a.txt 2>/dev/null && exit 11
         echo x > link/b.txt 2>/dev/null && exit 12
         bash -c 'echo x > {o}/c.txt' 2>/dev/null && exit 13
         mv in.txt {o}/ 2>/dev/null && exit 14
         cat /etc/hostname /etc/os-release > /dev/null 2>&1 || ls / > /dev/null || exit 15
         exit 0",
        o = outside.display()
    );
    let out = sandboxed(&work, &script);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(work.join("in.txt").exists());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing may land outside");
}

#[test]
fn helper_refuses_bad_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_gauntlet")).args(["__sandbox", "--"]).output().unwrap();
    assert_eq!(out.status.code(), Some(126));
}

/// Terminals (tmux, script) need to open /dev/ptmx and /dev/pts/N for
/// writing; gauntlet's default policy allows it, and without it they fail.
#[test]
fn ptys_open_only_when_allowed() {
    let (work, _) = dirs("pty");
    let open = "exec 3<>/dev/ptmx && echo opened";
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_gauntlet"))
            .args(["__sandbox", "--write"])
            .arg(&work)
            .args(["--write", "/dev/null"])
            .args(extra.iter().flat_map(|p| ["--write", p]))
            .args(["--", "bash", "-c", open])
            .current_dir(&work)
            .output()
            .unwrap()
    };
    let denied = run(&[]);
    assert_ne!(denied.status.code(), Some(0), "opening /dev/ptmx should be refused without it");
    let allowed = run(&["/dev/ptmx", "/dev/pts"]);
    assert_eq!(String::from_utf8_lossy(&allowed.stdout).trim(), "opened", "stderr: {}", String::from_utf8_lossy(&allowed.stderr));
}

/// The kernel's Landlock ABI (0 without Landlock).
fn landlock_abi() -> i64 {
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) }.max(0)
}

fn helper(work: &PathBuf, extra: &[String], script: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gauntlet"))
        .args(["__sandbox", "--write"])
        .arg(work)
        .args(["--write", "/dev/null"])
        .args(extra)
        .args(["--", "bash", "-c", script])
        .current_dir(work)
        .output()
        .unwrap()
}

/// --net limits outgoing TCP to the listed ports (localhost included).
#[test]
fn network_is_limited_to_the_allowed_ports() {
    if landlock_abi() < 4 {
        eprintln!("skipped: Landlock network rules need ABI 4");
        return;
    }
    let (work, _) = dirs("net");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected");
    let net = |spec: &str| vec!["--net".to_string(), spec.to_string()];

    let open = helper(&work, &[], &connect);
    assert_eq!(String::from_utf8_lossy(&open.stdout).trim(), "connected", "no --net: unrestricted");
    let allowed = helper(&work, &net(&format!("443,{port}")), &connect);
    assert_eq!(String::from_utf8_lossy(&allowed.stdout).trim(), "connected", "{}", String::from_utf8_lossy(&allowed.stderr));
    for spec in ["none", "443"] {
        let blocked = helper(&work, &net(spec), &connect);
        assert_ne!(blocked.status.code(), Some(0), "--net {spec} must refuse port {port}");
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("Permission denied"), "{}", String::from_utf8_lossy(&blocked.stderr));
    }
}

/// Landlock scoping (ABI 6+): no signals to processes outside the sandbox.
#[test]
fn signals_cant_leave_the_sandbox() {
    if landlock_abi() < 6 {
        eprintln!("skipped: Landlock scoping needs ABI 6");
        return;
    }
    let (work, _) = dirs("signals");
    let me = std::process::id();
    let out = helper(&work, &[], &format!("kill -0 {me} 2>&1 && echo reached || echo blocked; kill -0 $$ && echo self-ok"));
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.contains("Operation not permitted")).collect::<Vec<_>>(), ["blocked", "self-ok"]);
}

/// --limit caps resources; core dumps are always off.
#[test]
fn rlimits_apply() {
    let (work, _) = dirs("limits");
    let args: Vec<String> = ["--limit", "file_size=4096", "--limit", "cpu=30"].map(String::from).into();
    let out = helper(&work, &args, "ulimit -c; ulimit -t; head -c 100000 /dev/zero > big 2>/dev/null; stat -c %s big");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect();
    assert_eq!(lines, ["0", "30", "4096"], "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

/// System paths for --read in these tests (the ones that exist here).
fn system_reads() -> Vec<String> {
    ["/usr", "/bin", "/lib", "/lib64", "/etc", "/nix", "/proc", "/dev", "/run/current-system"]
        .iter()
        .filter(|p| std::path::Path::new(p).exists())
        .flat_map(|p| ["--read".to_string(), p.to_string()])
        .collect()
}

/// --read limits reading to those paths (and the writable ones); tools
/// still run, and files elsewhere can't be read or listed.
#[test]
fn reads_are_confined_to_readable_paths() {
    let (work, outside) = dirs("reads");
    std::fs::write(work.join("mine.txt"), "mine").unwrap();
    std::fs::write(outside.join("secret.txt"), "secret").unwrap();
    let script = format!(
        "cat mine.txt; echo; cat /etc/hostname >/dev/null 2>&1 || cat /etc/os-release >/dev/null || exit 20
         command -v git >/dev/null && {{ git --version >/dev/null || exit 21; }}
         cat {o}/secret.txt 2>/dev/null && exit 22
         ls {o} 2>/dev/null && exit 23
         echo confined",
        o = outside.display()
    );
    let out = helper(&work, &system_reads(), &script);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(), ["mine", "confined"]);
    // Without --read, the same file is readable.
    let open = helper(&work, &[], &format!("cat {}/secret.txt", outside.display()));
    assert_eq!(String::from_utf8_lossy(&open.stdout), "secret");
}

/// /proc stays readable, but not the environment of processes outside the
/// sandbox (Landlock treats that like ptrace), e.g. gauntlet's own with your
/// API keys in it.
#[test]
fn other_processes_environments_stay_hidden() {
    let (work, _) = dirs("environ");
    let me = std::process::id();
    let script = format!("cat /proc/{me}/environ >/dev/null 2>&1 && echo leaked || echo hidden; cat /proc/self/environ >/dev/null && echo self-ok");
    for reads in [Vec::new(), system_reads()] {
        let out = helper(&work, &reads, &script);
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(), ["hidden", "self-ok"]);
    }
}

/// --isolate: an empty home with only --keep paths, a private /tmp, hidden
/// .env files, its own PIDs, same uid.
#[test]
fn isolation_hides_home_tmp_env_and_processes() {
    let (work, outside) = dirs("isolate");
    let home = outside.join("home");
    for dir in [".cargo/bin", ".ssh"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(home.join(".ssh/id_ed25519"), "private key").unwrap();
    std::fs::write(work.join(".env"), "API_KEY=secret").unwrap();
    std::fs::write(work.join(".env.example"), "API_KEY=").unwrap();
    let marker = std::env::temp_dir().join(format!("gauntlet-isolate-marker-{}", std::process::id()));
    std::fs::write(&marker, "x").unwrap();
    let args: Vec<String> = [
        "--isolate", "--project", work.to_str().unwrap(), "--home", home.to_str().unwrap(),
        "--keep", work.to_str().unwrap(), "--keep", home.join(".cargo/bin").to_str().unwrap(), "--hide", ".env", "--hide", ".env.*",
    ]
    .map(String::from)
    .into();
    let script = format!(
        "ls -A {h}; echo ---; ls -A {h}/.ssh 2>&1 | head -1; echo ---
         printf '[%s]' \"$(cat .env)\"; echo; cat .env.example; echo
         test -e {m} && echo tmp-shared || echo tmp-private; echo $TMPDIR
         ls /proc | grep -c '^[0-9]'; id -u; echo kept > out.txt",
        h = home.display(),
        m = marker.display()
    );
    let out = helper(&work, &args, &script);
    let _ = std::fs::remove_file(&marker);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], ".cargo", "home shows only what's kept: {stdout}");
    assert_eq!(lines[1], "---");
    assert!(lines[2].contains("No such file"), ".ssh is gone: {stdout}");
    assert_eq!(&lines[4..8], ["[]", "API_KEY=", "tmp-private", "/tmp"], "{stdout}");
    let pids: u32 = lines[8].parse().unwrap();
    assert!(pids < 10, "only its own processes: {pids}");
    assert_eq!(lines[9], unsafe { libc::getuid() }.to_string());
    // Writes to the project land on the real files; hidden ones stay untouched.
    assert_eq!(std::fs::read_to_string(work.join("out.txt")).unwrap(), "kept\n");
    assert_eq!(std::fs::read_to_string(work.join(".env")).unwrap(), "API_KEY=secret");
}

/// --netns none: only loopback inside, so the host's listeners are out of reach.
#[test]
fn isolation_without_network_reaches_nothing() {
    let (work, _) = dirs("netns");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let args: Vec<String> = ["--isolate", "--project", work.to_str().unwrap(), "--netns", "none"].map(String::from).into();
    let out = helper(&work, &args, &format!("(exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo reached || echo isolated; cat /proc/net/dev | tail -n +3 | cut -d: -f1 | tr -d ' '"));
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(), ["isolated", "lo"], "{}", String::from_utf8_lossy(&out.stderr));
}

/// --netns proxy:<socket>: HTTPS_PROXY points at a loopback port inside that
/// is forwarded to the socket outside (here a stand-in for gauntlet's proxy).
#[test]
fn isolation_forwards_the_proxy() {
    use std::io::{Read, Write};
    let (work, outside) = dirs("proxy");
    let socket = outside.join("proxy.sock");
    let server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for mut stream in server.incoming().flatten() {
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = write!(stream, "from-proxy:{}", String::from_utf8_lossy(&buf[..n]).trim());
        }
    });
    let args: Vec<String> = ["--isolate", "--project", work.to_str().unwrap(), "--netns", &format!("proxy:{}", socket.display())].map(String::from).into();
    let script = "hp=${HTTPS_PROXY#http://}; exec 3<>/dev/tcp/${hp%:*}/${hp##*:}; echo hello >&3; timeout 5 head -c 16 <&3; echo; echo $NO_PROXY";
    let out = helper(&work, &args, script);
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(), ["from-proxy:hello", "localhost,127.0.0.1"], "{}", String::from_utf8_lossy(&out.stderr));
}

/// --upper/--work: bash writes land in the overlay's upper dir, in the
/// format gauntlet's /diff and /apply read (files, and a 0/0 character
/// device for a deletion); the project itself is untouched.
#[test]
fn review_overlay_catches_bash_writes() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let (work, outside) = dirs("overlay");
    std::fs::write(work.join("keep.txt"), "original").unwrap();
    std::fs::write(work.join("gone.txt"), "delete me").unwrap();
    let (upper, scratch) = (outside.join("ov/upper"), outside.join("ov/work"));
    std::fs::create_dir_all(&upper).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let args: Vec<String> = [
        "--isolate", "--project", work.to_str().unwrap(), "--keep", outside.join("ov").to_str().unwrap(),
        "--upper", upper.to_str().unwrap(), "--work", scratch.to_str().unwrap(),
    ]
    .map(String::from)
    .into();
    let script = "echo changed > keep.txt; echo new > added.txt; rm gone.txt; mkdir -p d && echo x > d/f; cat keep.txt; ls";
    let out = helper(&work, &args, script);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "changed\nadded.txt\nd\nkeep.txt\n", "bash sees the merged view");
    // The project is untouched...
    assert_eq!(std::fs::read_to_string(work.join("keep.txt")).unwrap(), "original");
    assert!(work.join("gone.txt").exists() && !work.join("added.txt").exists());
    // ...and upper holds the changes.
    assert_eq!(std::fs::read_to_string(upper.join("keep.txt")).unwrap(), "changed\n");
    assert_eq!(std::fs::read_to_string(upper.join("added.txt")).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(upper.join("d/f")).unwrap(), "x\n");
    let whiteout = std::fs::symlink_metadata(upper.join("gone.txt")).unwrap();
    assert!(whiteout.file_type().is_char_device() && whiteout.rdev() == 0, "a deletion is a 0/0 whiteout");
}
