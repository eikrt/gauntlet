//! The Landlock helper, run through the real binary: writes are confined to
//! the `--write` paths, reads and execution are not.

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
