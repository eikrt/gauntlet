//! Namespace isolation for the sandbox helper (`gauntlet.agent.isolate`).
//!
//! Before Landlock and seccomp, the helper (still a single-threaded process)
//! moves into new user, mount and PID namespaces (and a network namespace
//! when `network` is "none" or a host allowlist), and changes what the
//! command sees:
//!
//! - `$HOME` becomes an empty tmpfs, with only the `keep` paths (the project,
//!   writable dirs, toolchains) mounted back in;
//! - `/tmp` becomes a fresh, private tmpfs (and `TMPDIR` points at it);
//! - files in the project matching the `hide` patterns (`.env`, `.env.*`)
//!   read as empty (`/dev/null` is mounted over them);
//! - the command runs as PID 1 of its own PID namespace with a fresh `/proc`,
//!   so other processes are invisible;
//! - with a network namespace there's only loopback. For a host allowlist,
//!   the helper's parent half forwards `127.0.0.1:<port>` to gauntlet's
//!   proxy socket (`proxy.rs`) and the command gets `HTTP(S)_PROXY` for it.
//!
//! Mounts are done before forking; the child mounts its `/proc` and goes on
//! to Landlock, seccomp and exec, while the parent waits for it (relaying
//! proxy connections) and exits with its status.
//!
//! All of this is Linux-only: elsewhere `available` says so and `enter`/`fork`
//! fail.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::ffi::CString;
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// What to isolate, from the helper's arguments.
#[derive(Debug, Default, PartialEq, Clone)]
pub struct Plan {
    /// The project: searched for files to hide.
    pub project: PathBuf,
    /// Replaced by an empty tmpfs (with `keep` paths mounted back).
    pub home: Option<PathBuf>,
    /// Paths kept visible inside the replaced home and /tmp.
    pub keep: Vec<PathBuf>,
    /// File name patterns to hide in the project (`*` wildcards).
    pub hide: Vec<String>,
    pub net: Net,
    /// The review overlay: (upper, work). Mounted over the project, so
    /// writes land in `upper`.
    pub overlay: Option<(PathBuf, PathBuf)>,
}

#[derive(Debug, Default, PartialEq, Clone)]
pub enum Net {
    /// The host's network (Landlock port rules may still apply).
    #[default]
    Shared,
    /// Only loopback.
    Empty,
    /// Only loopback, plus a forwarded HTTP(S) proxy (gauntlet's socket).
    Proxy(PathBuf),
}

/// Whether this kernel lets unprivileged users create user namespaces
/// (checked from the sysctls; the helper still fails closed if it can't).
pub fn available() -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err(format!("namespaces are Linux-only, and this is {}", std::env::consts::OS));
    }
    let read = |p: &str| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
    if read("/proc/sys/user/max_user_namespaces").is_some_and(|n| n == "0") {
        return Err("user namespaces are disabled (user.max_user_namespaces = 0)".into());
    }
    if read("/proc/sys/kernel/unprivileged_userns_clone").is_some_and(|n| n == "0") {
        return Err("unprivileged user namespaces are disabled (kernel.unprivileged_userns_clone = 0)".into());
    }
    if read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").is_some_and(|n| n == "1") {
        return Err("AppArmor restricts unprivileged user namespaces (kernel.apparmor_restrict_unprivileged_userns = 1)".into());
    }
    Ok(())
}

/// The defaults for `gauntlet.agent.hide`.
pub const DEFAULT_HIDE: &[&str] = &[".env", ".env.*"];

/// `name` matches one of the hide patterns (`*` matches any run of
/// characters). Templates (`.example`, `.sample`, `.template`) never match.
pub fn hidden(name: &str, patterns: &[String]) -> bool {
    if [".example", ".sample", ".template"].iter().any(|s| name.ends_with(s)) {
        return false;
    }
    patterns.iter().any(|p| glob(p.as_bytes(), name.as_bytes()))
}

fn glob(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| glob(rest, &name[i..])),
        Some((c, rest)) => name.first() == Some(c) && glob(rest, &name[1..]),
    }
}

/// Files under `root` to hide, skipping VCS, dependency and build folders
/// (and anything deeper than 8 levels) so big projects stay fast.
pub fn files_to_hide(root: &Path, patterns: &[String]) -> Vec<PathBuf> {
    const SKIP: &[&str] = &[".git", "node_modules", "target", ".venv", "venv", "__pycache__", "dist", "build", ".gauntlet", "vendor"];
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if depth < 8 && !SKIP.contains(&name.as_str()) {
                    stack.push((entry.path(), depth + 1));
                }
            } else if kind.is_file() && hidden(&name, patterns) {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Enter the namespaces and set up the mounts. Returns the proxy listener
/// (bound to loopback inside the new network namespace) when there is one.
#[cfg(target_os = "linux")]
pub fn enter(plan: &Plan) -> Result<Option<Proxy>, String> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let hide = files_to_hide(&plan.project, &plan.hide);
    // The proxy socket's directory, opened before the mounts can hide it: the
    // forwarder connects to the socket relative to it.
    let proxy_dir = match &plan.net {
        Net::Proxy(socket) => {
            let dir = socket.parent().ok_or("the proxy socket has no directory")?;
            let name = socket.file_name().ok_or("the proxy socket has no name")?.to_owned();
            Some((open_path(dir)?, PathBuf::from(name)))
        }
        _ => None,
    };
    // The working directory, to re-enter once the mounts are in place (the
    // process would otherwise stay in the original directory underneath them).
    let cwd = std::env::current_dir().map_err(|e| format!("working directory: {e}"))?;
    // The PID namespace comes later (`fork`): after unsharing it, a process
    // can't create threads, which the proxy forwarder needs.
    let mut flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS;
    if plan.net != Net::Shared {
        flags |= libc::CLONE_NEWNET;
    }
    if unsafe { libc::unshare(flags) } != 0 {
        return Err(format!("can't create namespaces (unshare): {}", std::io::Error::last_os_error()));
    }
    // Same uid and gid inside, so files keep their owners.
    write("/proc/self/setgroups", "deny")?;
    write("/proc/self/uid_map", &format!("{uid} {uid} 1"))?;
    write("/proc/self/gid_map", &format!("{gid} {gid} 1"))?;
    // Our mounts stay ours.
    mount(None, Path::new("/"), None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    // Everything to keep, opened in the new mount namespace (binds can't take
    // mounts from another one) before the tmpfs mounts hide it.
    let mut keep: Vec<(PathBuf, OwnedFd)> = Vec::new();
    // The project is always kept.
    for path in std::iter::once(&plan.project).chain(plan.keep.iter().filter(|p| **p != plan.project)) {
        if let Ok(fd) = open_path(path) {
            keep.push((path.clone(), fd));
        }
    }

    let tmp = Path::new("/tmp");
    let mut areas: Vec<(&Path, &str)> = vec![(tmp, "mode=1777")];
    if let Some(home) = plan.home.as_deref().filter(|h| h.is_dir() && *h != Path::new("/")) {
        areas.push((home, "mode=0755"));
    }
    for (area, options) in areas {
        if !area.is_dir() {
            continue;
        }
        mount(Some("tmpfs"), area, Some("tmpfs"), libc::MS_NOSUID | libc::MS_NODEV, Some(options))?;
        // Bind the kept paths that live in this area back, outermost first.
        let mut inside: Vec<&(PathBuf, OwnedFd)> = keep.iter().filter(|(p, _)| p.starts_with(area)).collect();
        inside.sort_by_key(|(p, _)| p.components().count());
        for (path, fd) in inside {
            let is_dir = std::fs::metadata(format!("/proc/self/fd/{}", fd.as_raw_fd())).map(|m| m.is_dir()).unwrap_or(true);
            if path != area {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                let made = if is_dir { std::fs::create_dir_all(path) } else { std::fs::File::create(path).map(|_| ()) };
                made.map_err(|e| format!("can't make {}: {e}", path.display()))?;
            }
            let source = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
            mount(Some(&source.to_string_lossy()), path, None, libc::MS_BIND | libc::MS_REC, None)?;
        }
    }
    if let Some((upper, work)) = &plan.overlay {
        let paths = [&plan.project, upper, work];
        if paths.iter().any(|p| p.to_string_lossy().contains([',', ':'])) {
            return Err("the review overlay can't use paths with , or : in them".into());
        }
        let options = format!("lowerdir={},upperdir={},workdir={},userxattr", plan.project.display(), upper.display(), work.display());
        mount(Some("overlay"), &plan.project, Some("overlay"), 0, Some(&options))?;
    }
    for file in hide {
        mount(Some("/dev/null"), &file, None, libc::MS_BIND, None)?;
    }
    std::env::set_current_dir(&cwd).map_err(|e| format!("can't re-enter {}: {e}", cwd.display()))?;

    match &plan.net {
        Net::Shared => Ok(None),
        Net::Empty => loopback_up().map(|_| None),
        Net::Proxy(_) => {
            loopback_up()?;
            let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("proxy listener: {e}"))?;
            let (dir, name) = proxy_dir.expect("opened above");
            Ok(Some(Proxy { listener, dir, name }))
        }
    }
}

/// The loopback listener inside the network namespace, and where gauntlet's
/// proxy socket is: `name` inside the directory `dir`.
pub struct Proxy {
    pub listener: TcpListener,
    dir: OwnedFd,
    name: PathBuf,
}

/// Start the proxy forwarder (a process of its own, which dies with this one),
/// enter the PID namespace, and fork: the child (its PID 1) mounts its own
/// /proc and returns to finish restricting itself and exec the command. The
/// parent waits and exits with the child's status; it never returns.
#[cfg(target_os = "linux")]
pub fn fork(proxy: Option<Proxy>) -> Result<(), String> {
    let mut forwarder = None;
    if let Some(proxy) = proxy {
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(format!("fork: {}", std::io::Error::last_os_error()));
        }
        if pid == 0 {
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
            forward(proxy);
        }
        forwarder = Some(pid);
    }
    if unsafe { libc::unshare(libc::CLONE_NEWPID) } != 0 {
        return Err(format!("can't create a PID namespace: {}", std::io::Error::last_os_error()));
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", std::io::Error::last_os_error()));
    }
    if pid == 0 {
        mount(Some("proc"), Path::new("/proc"), Some("proc"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None)?;
        return Ok(());
    }
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            std::process::exit(126);
        }
    }
    let code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) };
    if let Some(forwarder) = forwarder {
        unsafe { libc::kill(forwarder, libc::SIGKILL) };
    }
    std::process::exit(code)
}

/// The forwarder: connections to the loopback listener go to gauntlet's proxy
/// socket. Runs until killed.
#[cfg(not(target_os = "linux"))]
pub fn enter(_plan: &Plan) -> Result<Option<Proxy>, String> {
    available().map(|_| None)
}

#[cfg(not(target_os = "linux"))]
pub fn fork(_proxy: Option<Proxy>) -> Result<(), String> {
    available()
}

#[cfg(target_os = "linux")]
fn forward(proxy: Proxy) -> ! {
    // Connect relative to the socket's directory, whatever is mounted over it.
    if unsafe { libc::fchdir(proxy.dir.as_raw_fd()) } != 0 {
        std::process::exit(126);
    }
    let socket = proxy.name;
    for client in proxy.listener.incoming().flatten() {
        let socket = socket.clone();
        std::thread::spawn(move || {
            if let Ok(upstream) = UnixStream::connect(&socket) {
                relay(client, upstream);
            }
        });
    }
    std::process::exit(0)
}

/// The proxy address the command should use (see `fork`).
pub fn proxy_env(proxy: &Proxy) -> Vec<(&'static str, String)> {
    let url = format!("http://{}", proxy.listener.local_addr().map(|a| a.to_string()).unwrap_or_default());
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .map(|k| (k, url.clone()))
        .chain([("NO_PROXY", "localhost,127.0.0.1".to_string()), ("no_proxy", "localhost,127.0.0.1".to_string())])
        .collect()
}

#[cfg(target_os = "linux")]
fn relay(client: std::net::TcpStream, upstream: UnixStream) {
    let (Ok(mut client_read), Ok(mut upstream_write)) = (client.try_clone(), upstream.try_clone()) else { return };
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut client_read, &mut upstream_write);
        let _ = upstream_write.shutdown(std::net::Shutdown::Write);
    });
    let (mut upstream_read, mut client_write) = (upstream, client);
    let _ = std::io::copy(&mut upstream_read, &mut client_write);
    let _ = client_write.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
}

#[cfg(target_os = "linux")]
fn open_path(path: &Path) -> Result<OwnedFd, String> {
    let c = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!("open {}: {}", path.display(), std::io::Error::last_os_error()));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn write(path: &str, content: &str) -> Result<(), String> {
    std::fs::write(path, content).map_err(|e| format!("{path}: {e}"))
}

#[cfg(target_os = "linux")]
fn mount(source: Option<&str>, target: &Path, fstype: Option<&str>, flags: libc::c_ulong, data: Option<&str>) -> Result<(), String> {
    let c = |s: &str| CString::new(s).map_err(|e| e.to_string());
    let source = source.map(c).transpose()?;
    let target_c = CString::new(target.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let fstype = fstype.map(c).transpose()?;
    let data = data.map(c).transpose()?;
    let ptr = |o: &Option<CString>| o.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    let rc = unsafe { libc::mount(ptr(&source), target_c.as_ptr(), ptr(&fstype), flags, ptr(&data) as *const libc::c_void) };
    if rc != 0 {
        return Err(format!("mount {}: {}", target.display(), std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Bring up `lo` in the new network namespace.
#[cfg(target_os = "linux")]
fn loopback_up() -> Result<(), String> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(format!("socket: {}", std::io::Error::last_os_error()));
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in b"lo".iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        let ok = libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut req) == 0 && {
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            libc::ioctl(fd, libc::SIOCSIFFLAGS, &req) == 0
        };
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if !ok {
            return Err(format!("can't bring up loopback: {err}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_patterns_match_env_files_but_not_templates() {
        let defaults: Vec<String> = DEFAULT_HIDE.iter().map(|s| s.to_string()).collect();
        for name in [".env", ".env.local", ".env.production"] {
            assert!(hidden(name, &defaults), "{name}");
        }
        for name in [".env.example", ".env.sample", ".env.template", "env", ".envrc", "README.md"] {
            assert!(!hidden(name, &defaults), "{name}");
        }
        let keys = ["*.pem".to_string(), "id_*".to_string()];
        assert!(hidden("server.pem", &keys) && hidden("id_ed25519", &keys) && !hidden("pem.txt", &keys));
    }

    #[test]
    fn hidden_files_are_found_but_dependency_folders_skipped() {
        let root = std::env::temp_dir().join(format!("gauntlet-hide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["app/config", "node_modules/pkg", ".git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [".env", "app/config/.env.local", ".env.example", "node_modules/pkg/.env", ".git/.env", "main.rs"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let mut found: Vec<String> =
            files_to_hide(&root, &[".env".into(), ".env.*".into()]).iter().map(|p| p.strip_prefix(&root).unwrap().display().to_string()).collect();
        found.sort();
        assert_eq!(found, [".env", "app/config/.env.local"]);
    }
}
