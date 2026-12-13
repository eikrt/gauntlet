//! The micro-VM backend (`gauntlet.agent.sandbox = "vm"`): bash runs in a
//! QEMU/KVM virtual machine, with its own kernel.
//!
//! The guest (`nix/vm.nix`, built once with Nix, or your own kernel and
//! initrd) mounts the host's `/nix/store` read-only, the project read-write
//! and gauntlet's binary over 9p, then runs `gauntlet __vm-agent`. Commands
//! go to it over a virtio-serial port as JSON lines, several at once:
//!
//! ```text
//! host → guest  {"id":1,"run":"cargo test","cwd":"/p","env":{...}}   {"id":1,"kill":true}
//!               {"setup":{"hide":["/p/.env"]}}
//! guest → host  {"ready":true}   {"id":1,"out":"..."}   {"id":1,"exit":0}
//! ```
//!
//! Network: none (no NIC), all (QEMU user networking), or a host allowlist.
//! For the allowlist the VM gets no NIC at all: the agent listens on
//! 127.0.0.1:3128 inside and tunnels each connection over the same port
//! (`{"conn":n,"open"|"data"|"close"}`, data in base64) to gauntlet, which
//! relays it to its proxy (`proxy.rs`). So the proxy is the only way out by
//! construction.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// `gauntlet.agent.vm = { memory, cpus, kernel, initrd }`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// QEMU `-m`, e.g. "2G".
    pub memory: String,
    pub cpus: u32,
    /// Your own guest; otherwise `nix/vm.nix` is built.
    pub kernel: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { memory: "2G".into(), cpus: 2, kernel: None, initrd: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Net {
    None,
    All,
    /// Only through gauntlet's proxy (its socket).
    Proxy(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub settings: Settings,
    pub root: PathBuf,
    pub hide: Vec<String>,
    pub net: Net,
    /// The gauntlet binary the guest runs as its agent (normally this one).
    pub exe: PathBuf,
    /// The allowed hosts behind `Net::Proxy` (for the prompt and status).
    pub hosts: Vec<String>,
}

/// A command's messages from the guest.
#[derive(Debug, PartialEq)]
pub enum Msg {
    Out(String),
    Exit(i32),
}

struct Running {
    qemu: Child,
    /// Its sockets and logs (removed with it).
    dir: PathBuf,
    writer: Arc<Mutex<UnixStream>>,
    routes: Arc<Mutex<HashMap<u64, Sender<Msg>>>>,
}

#[derive(Debug)]
pub struct Vm {
    pub spec: Spec,
    running: Mutex<Option<RunningHandle>>,
    next: AtomicU64,
}

/// `Running` behind something `Debug`.
struct RunningHandle(Running);

impl std::fmt::Debug for RunningHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Running(qemu pid {})", self.0.qemu.id())
    }
}

/// QEMU and KVM are usable (and Nix, unless you bring your own guest).
pub fn available(settings: &Settings) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err(format!("the VM sandbox needs Linux (QEMU microvm with KVM), and this is {}", std::env::consts::OS));
    }
    let found = |p: &str| Command::new(p).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !found("qemu-system-x86_64") {
        return Err("qemu-system-x86_64 isn't installed".into());
    }
    let kvm = std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm");
    if let Err(e) = kvm {
        return Err(format!("/dev/kvm isn't usable ({e}); add yourself to the kvm group"));
    }
    if (settings.kernel.is_none() || settings.initrd.is_none()) && !found("nix") {
        return Err("building the guest needs nix (or set gauntlet.agent.vm = { kernel, initrd })".into());
    }
    Ok(())
}

impl Vm {
    pub fn new(spec: Spec) -> Vm {
        Vm { spec, running: Mutex::new(None), next: AtomicU64::new(1) }
    }

    /// Run `script`: its id and a channel of its output and exit. Boots the
    /// VM (building the guest first, once) if it isn't running; `progress`
    /// hears about that.
    pub fn run(&self, script: &str, cwd: &Path, env: &[(String, String)], progress: &mut dyn FnMut(String)) -> Result<(u64, Receiver<Msg>), String> {
        let mut running = self.running.lock().unwrap();
        let alive = running.as_mut().is_some_and(|r| r.0.qemu.try_wait().ok().flatten().is_none());
        if !alive {
            *running = Some(RunningHandle(self.boot(progress)?));
        }
        let r = &running.as_ref().unwrap().0;
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        r.routes.lock().unwrap().insert(id, tx);
        let env: serde_json::Map<String, Value> = env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        send(&r.writer, &json!({ "id": id, "run": script, "cwd": cwd, "env": env }))?;
        Ok((id, rx))
    }

    pub fn kill(&self, id: u64) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            let _ = send(&r.0.writer, &json!({ "id": id, "kill": true }));
        }
    }

    fn boot(&self, progress: &mut dyn FnMut(String)) -> Result<Running, String> {
        let (kernel, initrd) = self.image(progress)?;
        progress("(starting the VM…)\n".into());
        static BOOTS: AtomicU64 = AtomicU64::new(0);
        remove_stale(&runtime_dir(), "gauntlet-vm-");
        let dir = runtime_dir().join(format!("gauntlet-vm-{}-{}", std::process::id(), BOOTS.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let socket = dir.join("agent.sock");
        let exe = self.spec.exe.clone();
        let args = self.qemu_args(&kernel, &initrd, &exe, &socket, &dir.join("console.log"));
        let qemu = Command::new("qemu-system-x86_64")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("qemu.log")).map_err(|e| e.to_string())?)
            .spawn()
            .map_err(|e| format!("can't start qemu: {e}"))?;
        let started = Instant::now();
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(s) => break s,
                Err(_) if started.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(format!("qemu didn't open its agent socket: {e} (see {})", dir.join("qemu.log").display())),
            }
        };
        let routes: Arc<Mutex<HashMap<u64, Sender<Msg>>>> = Arc::default();
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = stream.try_clone().map_err(|e| e.to_string())?;
        let writer = Arc::new(Mutex::new(stream));
        let routes_r = routes.clone();
        let (tunnel_writer, proxy) = (writer.clone(), match &self.spec.net {
            Net::Proxy(sock) => Some(sock.clone()),
            _ => None,
        });
        std::thread::spawn(move || {
            let mut conns: HashMap<u64, UnixStream> = HashMap::new();
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                if msg["ready"] == true {
                    let _ = ready_tx.send(());
                    continue;
                }
                if let Some(conn) = msg["conn"].as_u64() {
                    tunnel(conn, &msg, &mut conns, proxy.as_deref(), &tunnel_writer);
                    continue;
                }
                let Some(id) = msg["id"].as_u64() else { continue };
                let mut routes = routes_r.lock().unwrap();
                if let Some(text) = msg["out"].as_str() {
                    if let Some(tx) = routes.get(&id) {
                        let _ = tx.send(Msg::Out(text.to_string()));
                    }
                } else if let Some(code) = msg["exit"].as_i64() {
                    if let Some(tx) = routes.remove(&id) {
                        let _ = tx.send(Msg::Exit(code as i32));
                    }
                }
            }
            // The VM is gone: every command still waiting ends.
            for (_, tx) in routes_r.lock().unwrap().drain() {
                let _ = tx.send(Msg::Exit(137));
            }
        });
        if ready_rx.recv_timeout(Duration::from_secs(60)).is_err() {
            return Err(format!("the VM didn't come up (see {})", dir.join("console.log").display()));
        }
        let hide: Vec<String> = crate::isolate::files_to_hide(&self.spec.root, &self.spec.hide).iter().map(|p| p.display().to_string()).collect();
        send(&writer, &json!({ "setup": { "hide": hide } }))?;
        progress(format!("(VM up in {:.1}s)\n", started.elapsed().as_secs_f64()));
        Ok(Running { qemu, writer, routes, dir })
    }

    pub fn qemu_args(&self, kernel: &Path, initrd: &Path, exe: &Path, socket: &Path, console: &Path) -> Vec<String> {
        let s = &self.spec;
        let system = std::fs::read_link("/run/current-system").map(|p| p.display().to_string()).unwrap_or_default();
        let net = match s.net {
            Net::None => "none",
            Net::All => "user",
            Net::Proxy(_) => "proxy",
        };
        let append = format!(
            "console=ttyS0 quiet panic=-1 gauntlet.project={} gauntlet.exe={} gauntlet.system={system} gauntlet.net={net} gauntlet.certs={}",
            s.root.display(),
            exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            ca_bundle().unwrap_or_default(),
        );
        let fs = |id: &str, path: &Path, ro: bool| {
            vec![
                "-fsdev".into(),
                format!("local,id={id},path={},security_model=none{}", path.display(), if ro { ",readonly=on" } else { "" }),
                "-device".into(),
                format!("virtio-9p-device,fsdev={id},mount_tag={id}"),
            ]
        };
        let mut args: Vec<String> = vec![
            "-machine".into(), "microvm,acpi=off".into(), "-enable-kvm".into(), "-cpu".into(), "host".into(),
            "-m".into(), s.settings.memory.clone(), "-smp".into(), s.settings.cpus.to_string(),
            "-nodefaults".into(), "-no-user-config".into(), "-display".into(), "none".into(), "-no-reboot".into(),
            "-serial".into(), format!("file:{}", console.display()),
            "-kernel".into(), kernel.display().to_string(), "-initrd".into(), initrd.display().to_string(), "-append".into(), append,
            "-device".into(), "virtio-serial-device".into(),
            "-chardev".into(), format!("socket,id=agent,path={},server=on,wait=off", socket.display()),
            "-device".into(), "virtserialport,chardev=agent,name=gauntlet".into(),
        ];
        args.extend(fs("store", Path::new("/nix/store"), true));
        args.extend(fs("project", &s.root, false));
        args.extend(fs("exe", exe.parent().unwrap_or(Path::new("/")), true));
        match &s.net {
            Net::None => {}
            Net::All => args.extend(["-netdev".into(), "user,id=net".into(), "-device".into(), "virtio-net-device,netdev=net".into()]),
            // No NIC: proxy connections are tunnelled over the agent's port.
            Net::Proxy(_) => {}
        }
        args
    }

    /// The guest's kernel and initrd: configured, or built from `nix/vm.nix`
    /// (once; the result is kept alive in gauntlet's data folder).
    fn image(&self, progress: &mut dyn FnMut(String)) -> Result<(PathBuf, PathBuf), String> {
        if let (Some(k), Some(i)) = (&self.spec.settings.kernel, &self.spec.settings.initrd) {
            return Ok((k.clone(), i.clone()));
        }
        let cache = data_dir().join("vm");
        std::fs::create_dir_all(&cache).map_err(|e| format!("{}: {e}", cache.display()))?;
        let link = cache.join("image");
        let expr_file = cache.join("vm.nix");
        let source = include_str!("../nix/vm.nix");
        let fresh = std::fs::read_to_string(&expr_file).is_ok_and(|s| s == source) && link.join("kernel").exists();
        if !fresh {
            progress("(building the VM image with nix; the first time downloads a kernel…)\n".into());
            std::fs::write(&expr_file, source).map_err(|e| e.to_string())?;
            let expr = format!(
                "let pkgs = (builtins.getFlake \"nixpkgs\").legacyPackages.${{builtins.currentSystem}}; in pkgs.callPackage {} {{}}",
                expr_file.display()
            );
            let out = Command::new("nix")
                .args(["build", "--impure", "--out-link"])
                .arg(&link)
                .args(["--expr", &expr])
                .output()
                .map_err(|e| format!("can't run nix: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("building the VM image failed:\n{}", err.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")));
            }
        }
        Ok((link.join("kernel"), link.join("initrd")))
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        if let Some(r) = self.running.lock().unwrap().as_mut() {
            let _ = r.0.qemu.kill();
            let _ = r.0.qemu.wait();
            let _ = std::fs::remove_dir_all(&r.0.dir);
        }
    }
}

/// A tunnelled proxy connection from the guest (host side): `open` connects
/// to gauntlet's proxy socket and starts copying its replies back, `data`
/// goes to the proxy, `close` ends the sending half.
fn tunnel(conn: u64, msg: &Value, conns: &mut HashMap<u64, UnixStream>, proxy: Option<&Path>, writer: &Arc<Mutex<UnixStream>>) {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    if msg["open"] == true {
        let Some(stream) = proxy.and_then(|p| UnixStream::connect(p).ok()) else {
            let _ = send(writer, &json!({ "conn": conn, "close": true }));
            return;
        };
        let (Ok(mut from_proxy), writer) = (stream.try_clone(), writer.clone()) else { return };
        conns.insert(conn, stream);
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            loop {
                match from_proxy.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if send(&writer, &json!({ "conn": conn, "data": b64.encode(&buf[..n]) })).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = send(&writer, &json!({ "conn": conn, "close": true }));
        });
    } else if let Some(data) = msg["data"].as_str() {
        if let (Some(stream), Ok(bytes)) = (conns.get_mut(&conn), b64.decode(data)) {
            let _ = stream.write_all(&bytes);
        }
    } else if msg["close"] == true {
        if let Some(stream) = conns.remove(&conn) {
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
    }
}

fn send(writer: &Mutex<UnixStream>, msg: &Value) -> Result<(), String> {
    let mut w = writer.lock().unwrap();
    writeln!(w, "{msg}").map_err(|e| format!("the VM's agent is gone: {e}"))
}

/// Remove `<prefix><pid>-…` entries in `dir` left by gauntlet processes that are
/// gone (VM run dirs, proxy sockets).
pub fn remove_stale(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix(prefix).and_then(|r| r.split('-').next()).and_then(|p| p.parse::<i32>().ok()) else { continue };
        if pid != std::process::id() as i32 && unsafe { libc::kill(pid, 0) } != 0 {
            let path = e.path();
            let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        }
    }
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or_else(std::env::temp_dir)
}

fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("gauntlet")
}

/// The host's CA bundle, if it lives in /nix/store (which the guest shares).
pub fn ca_bundle() -> Option<String> {
    let candidates = [std::env::var("NIX_SSL_CERT_FILE").ok(), std::env::var("SSL_CERT_FILE").ok(), Some("/etc/ssl/certs/ca-certificates.crt".into())];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .find(|p| p.starts_with("/nix/store"))
        .map(|p| p.display().to_string())
}

/// The environment of a command in the guest: PATH from the host (minus
/// dirs in your home, which isn't there), a scratch HOME, plain output, and
/// the proxy when that's the way out.
pub fn command_env(spec: &Spec) -> Vec<(String, String)> {
    let home = std::env::var("HOME").unwrap_or_default();
    let path: Vec<String> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|p| !p.is_empty() && (home.is_empty() || !p.starts_with(&home)))
        .map(str::to_string)
        .collect();
    let mut env: Vec<(String, String)> = [
        ("PATH", path.join(":")),
        ("HOME", "/tmp".into()),
        ("TERM", "dumb".into()),
        ("PAGER", "cat".into()),
        ("GIT_PAGER", "cat".into()),
        ("NO_COLOR", "1".into()),
        ("LANG", "C.UTF-8".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    // CA certificates: the host's bundle, through the shared store.
    if let Some(bundle) = ca_bundle() {
        for key in ["SSL_CERT_FILE", "NIX_SSL_CERT_FILE", "CURL_CA_BUNDLE", "GIT_SSL_CAINFO", "REQUESTS_CA_BUNDLE"] {
            env.push((key.into(), bundle.clone()));
        }
    }
    if let Net::Proxy(_) = spec.net {
        for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            env.push((key.into(), "http://127.0.0.1:3128".into()));
        }
        env.push(("NO_PROXY".into(), "localhost,127.0.0.1".into()));
    }
    env
}

/// `gauntlet __vm-agent <port>`, inside the guest: run commands from the
/// port, several at once, and report their output and exit codes.
pub fn agent(args: &[String]) -> ! {
    let Some(port) = args.first().filter(|p| !p.is_empty()) else {
        eprintln!("gauntlet vm agent: no virtio-serial port");
        std::process::exit(1)
    };
    let file = std::fs::OpenOptions::new().read(true).write(true).open(port).unwrap_or_else(|e| {
        eprintln!("gauntlet vm agent: {port}: {e}");
        std::process::exit(1)
    });
    let writer = Arc::new(Mutex::new(file.try_clone().expect("clone")));
    let pids: Arc<Mutex<HashMap<u64, i32>>> = Arc::default();
    let say = |w: &Mutex<std::fs::File>, v: Value| {
        let mut w = w.lock().unwrap();
        let _ = writeln!(w, "{v}");
        let _ = w.flush();
    };
    say(&writer, json!({ "ready": true }));
    // Proxy mode: the way out is a loopback listener tunnelled to gauntlet.
    let conns: Arc<Mutex<HashMap<u64, std::net::TcpStream>>> = Arc::default();
    if std::fs::read_to_string("/proc/cmdline").is_ok_and(|c| c.split_whitespace().any(|w| w == "gauntlet.net=proxy")) {
        let (writer, conns) = (writer.clone(), conns.clone());
        std::thread::spawn(move || {
            use base64::Engine;
            let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:3128") else { return };
            for (n, client) in listener.incoming().flatten().enumerate() {
                let conn = n as u64 + 1;
                let Ok(mut from_client) = client.try_clone() else { continue };
                conns.lock().unwrap().insert(conn, client);
                say(&writer, json!({ "conn": conn, "open": true }));
                let writer = writer.clone();
                std::thread::spawn(move || {
                    let b64 = base64::engine::general_purpose::STANDARD;
                    let mut buf = [0u8; 16384];
                    loop {
                        match from_client.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => say(&writer, json!({ "conn": conn, "data": b64.encode(&buf[..k]) })),
                        }
                    }
                    say(&writer, json!({ "conn": conn, "close": true }));
                });
            }
        });
    }
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(conn) = msg["conn"].as_u64() {
            use base64::Engine;
            let mut conns = conns.lock().unwrap();
            if let Some(data) = msg["data"].as_str() {
                if let (Some(stream), Ok(bytes)) = (conns.get_mut(&conn), base64::engine::general_purpose::STANDARD.decode(data)) {
                    let _ = stream.write_all(&bytes);
                }
            } else if msg["close"] == true {
                if let Some(stream) = conns.remove(&conn) {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
            }
            continue;
        }
        // The guest is always Linux; the cfg only keeps other hosts compiling.
        #[cfg(target_os = "linux")]
        if let Some(hide) = msg["setup"]["hide"].as_array() {
            for path in hide.iter().filter_map(Value::as_str) {
                let (Ok(src), Ok(dst)) = (std::ffi::CString::new("/dev/null"), std::ffi::CString::new(path)) else { continue };
                unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) };
            }
            continue;
        }
        let Some(id) = msg["id"].as_u64() else { continue };
        if msg["kill"] == true {
            if let Some(pid) = pids.lock().unwrap().get(&id) {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            continue;
        }
        let Some(script) = msg["run"].as_str().map(str::to_string) else { continue };
        let cwd = msg["cwd"].as_str().unwrap_or("/").to_string();
        let env: Vec<(String, String)> =
            msg["env"].as_object().map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
        let (writer, pids) = (writer.clone(), pids.clone());
        std::thread::spawn(move || {
            use std::os::unix::process::CommandExt;
            let spawned = std::io::pipe().and_then(|(reader, w)| {
                let w2 = w.try_clone()?;
                let child = Command::new("bash")
                    .arg("-c")
                    .arg(&script)
                    .current_dir(&cwd)
                    .env_clear()
                    .envs(env)
                    .stdin(Stdio::null())
                    .stdout(w)
                    .stderr(w2)
                    .process_group(0)
                    .spawn()?;
                Ok((reader, child))
            });
            let (mut reader, mut child) = match spawned {
                Ok(x) => x,
                Err(e) => {
                    say(&writer, json!({ "id": id, "out": format!("can't run bash in the VM: {e}\n") }));
                    say(&writer, json!({ "id": id, "exit": 127 }));
                    return;
                }
            };
            pids.lock().unwrap().insert(id, child.id() as i32);
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => say(&writer, json!({ "id": id, "out": String::from_utf8_lossy(&buf[..n]) })),
                }
            }
            let code = child.wait().ok().map_or(137, |s| {
                use std::os::unix::process::ExitStatusExt;
                s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(9))
            });
            pids.lock().unwrap().remove(&id);
            say(&writer, json!({ "id": id, "exit": code }));
        });
    }
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(net: Net) -> Spec {
        Spec { settings: Settings::default(), root: "/p".into(), hide: vec![], net, exe: "/bin/dir/gauntlet".into(), hosts: vec![] }
    }

    #[test]
    fn qemu_args_share_the_store_and_project_and_restrict_the_proxy_network() {
        let vm = Vm::new(spec(Net::Proxy("/run/user/1/proxy.sock".into())));
        let args = vm.qemu_args(Path::new("/k"), Path::new("/i"), Path::new("/bin/dir/gauntlet"), Path::new("/s.sock"), Path::new("/c.log")).join(" ");
        assert!(args.contains("local,id=store,path=/nix/store,security_model=none,readonly=on"), "{args}");
        assert!(args.contains("local,id=project,path=/p,security_model=none -device"), "the project is read-write: {args}");
        assert!(!args.contains("-netdev") && args.contains("gauntlet.net=proxy"), "proxy mode has no NIC at all: {args}");
        assert!(args.contains("gauntlet.project=/p gauntlet.exe=gauntlet"), "{args}");
        let none = Vm::new(spec(Net::None)).qemu_args(Path::new("/k"), Path::new("/i"), Path::new("/g"), Path::new("/s"), Path::new("/c")).join(" ");
        assert!(!none.contains("-netdev") && none.contains("gauntlet.net=none"), "{none}");
    }

    /// Boots a real VM (skipped without QEMU, KVM or Nix; the first run builds
    /// the guest image): runs commands in parallel, writes to the project,
    /// can't see the host home, and stops a command on kill.
    #[test]
    fn a_real_vm() {
        if let Err(why) = available(&Settings::default()) {
            eprintln!("skipped: {why}");
            return;
        }
        if std::env::var_os("GAUNTLET_TEST_VM").is_none() {
            eprintln!("skipped: set GAUNTLET_TEST_VM=1 (boots a VM, and the first time builds its image)");
            return;
        }
        let root = std::env::temp_dir().join(format!("gauntlet-vm-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join(".env"), "K=secret").unwrap();
        // The real binary (this test runs inside the test harness).
        let exe = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("gauntlet");
        let vm = Vm::new(Spec { settings: Settings::default(), root: root.clone(), hide: vec![".env".into()], net: Net::None, exe, hosts: vec![] });
        let path = std::env::var("PATH").unwrap_or_default();
        let env = vec![("PATH".to_string(), path), ("HOME".to_string(), "/tmp".to_string())];
        let collect = |rx: Receiver<Msg>| {
            let (mut out, mut code) = (String::new(), None);
            for msg in rx.iter() {
                match msg {
                    Msg::Out(s) => out.push_str(&s),
                    Msg::Exit(c) => code = Some(c),
                }
            }
            (out, code)
        };
        let mut log = |s: String| eprint!("{s}");
        let home = std::env::var("HOME").unwrap_or_default();
        let script = format!("uname -r; printf '[%s]' \"$(cat .env)\"; echo; test -e {home} && echo home-visible || echo home-hidden; echo vm > from-vm.txt; exit 7");
        let (_, rx) = vm.run(&script, &root, &env, &mut log).unwrap();
        let (slow_id, slow_rx) = vm.run("sleep 30; echo never", &root, &env, &mut log).unwrap();
        let (out, code) = collect(rx);
        assert_eq!(code, Some(7), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_ne!(lines[0], String::from_utf8_lossy(&Command::new("uname").arg("-r").output().unwrap().stdout).trim(), "its own kernel");
        assert_eq!(&lines[1..], ["[]", "home-hidden"], "{out}");
        assert_eq!(std::fs::read_to_string(root.join("from-vm.txt")).unwrap(), "vm\n");
        // The slow one, running alongside, is killed.
        vm.kill(slow_id);
        let (out, code) = collect(slow_rx);
        assert_eq!((out.as_str(), code), ("", Some(137)));
    }
}
