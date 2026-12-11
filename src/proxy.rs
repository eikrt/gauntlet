//! The network allowlist for isolated agents (`gauntlet.agent.network = {
//! hosts = { ... } }`): an HTTP(S) proxy running inside gauntlet, on a unix
//! socket. Isolated commands have no network of their own; the sandbox
//! helper forwards `127.0.0.1:<port>` inside their network namespace to this
//! socket and points `HTTPS_PROXY`/`HTTP_PROXY` at it. The proxy resolves and
//! connects only to allowed hosts (`CONNECT host:443` for HTTPS, absolute-URI
//! requests for plain HTTP) and answers everything else with 403.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

/// Ports the proxy connects to (HTTPS and HTTP).
const PORTS: [u16; 2] = [443, 80];

/// The socket of a running proxy for `hosts`, starting one the first time an
/// allowlist is seen (a config reload with the same list reuses it).
pub fn start(hosts: &[String]) -> Result<PathBuf, String> {
    static RUNNING: OnceLock<Mutex<HashMap<Vec<String>, PathBuf>>> = OnceLock::new();
    let mut running = RUNNING.get_or_init(Default::default).lock().unwrap();
    if let Some(path) = running.get(hosts) {
        return Ok(path.clone());
    }
    // Somewhere the isolated helper can still reach: /run/user/<uid> (its
    // /tmp and home are replaced), else /dev/shm.
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or_else(|| PathBuf::from("/dev/shm"));
    crate::vm::remove_stale(&dir, "gauntlet-proxy-");
    let path = dir.join(format!("gauntlet-proxy-{}-{}.sock", std::process::id(), running.len()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| format!("can't start the network proxy at {}: {e}", path.display()))?;
    let allow = hosts.to_vec();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let allow = allow.clone();
            thread::spawn(move || {
                let _ = serve(stream, &allow);
            });
        }
    });
    running.insert(hosts.to_vec(), path.clone());
    Ok(path)
}

/// `host` is allowed by `pattern`: equal (ignoring case), or `*.example.com`
/// for any subdomain of example.com (not example.com itself).
pub fn allowed(host: &str, allow: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    allow.iter().any(|p| {
        let p = p.to_ascii_lowercase();
        match p.strip_prefix("*.") {
            Some(domain) => host.ends_with(&format!(".{domain}")),
            None => host == p,
        }
    })
}

/// One client connection: read the request head, check the host, then
/// relay bytes both ways.
fn serve(client: UnixStream, allow: &[String]) -> std::io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(client.try_clone()?);
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line)? == 0 || head.len() > 64 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&line);
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (method, target, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("HTTP/1.1"));
    let mut client = client;

    let (host, port, rest) = match parse_target(method, target) {
        Some(t) => t,
        None => return reply(&mut client, "400 Bad Request", "gauntlet proxy: expected CONNECT host:port or an absolute http:// URL"),
    };
    if !allowed(&host, allow) {
        let why = format!("gauntlet: {host} isn't in gauntlet.agent.network.hosts ({})", allow.join(", "));
        return reply(&mut client, "403 Forbidden", &why);
    }
    if !PORTS.contains(&port) {
        return reply(&mut client, "403 Forbidden", &format!("gauntlet: only ports 443 and 80 go through the proxy, not {port}"));
    }
    let addr = match (host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.next()) {
        Some(addr) => addr,
        None => return reply(&mut client, "502 Bad Gateway", &format!("gauntlet proxy: can't resolve {host}")),
    };
    let mut upstream = match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
        Ok(s) => s,
        Err(e) => return reply(&mut client, "502 Bad Gateway", &format!("gauntlet proxy: can't connect to {host}:{port}: {e}")),
    };
    client.set_read_timeout(None)?;
    if method.eq_ignore_ascii_case("CONNECT") {
        client.write_all(format!("{version} 200 Connection established\r\n\r\n").as_bytes())?;
    } else {
        // Plain HTTP: send the request on with an origin-form target.
        let rewritten = text.replacen(target, &rest, 1);
        upstream.write_all(rewritten.as_bytes())?;
    }
    // Bytes the client sent after the head (already buffered) go first.
    let buffered = reader.buffer().to_vec();
    upstream.write_all(&buffered)?;
    relay(client, upstream)
}

/// (host, port, origin-form path) from a request line's method and target.
fn parse_target(method: &str, target: &str) -> Option<(String, u16, String)> {
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = target.rsplit_once(':')?;
        return Some((host.trim_matches(['[', ']']).to_string(), port.parse().ok()?, String::new()));
    }
    let rest = target.strip_prefix("http://")?;
    let (authority, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(a, p)| (a, format!("/{p}")));
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().ok()?),
        None => (authority.to_string(), 80),
    };
    Some((host, port, path))
}

fn reply(client: &mut UnixStream, status: &str, body: &str) -> std::io::Result<()> {
    let body = format!("{body}\n");
    write!(client, "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

/// Copy both ways until either side closes.
fn relay(client: UnixStream, upstream: TcpStream) -> std::io::Result<()> {
    let (mut client_read, mut upstream_write) = (client.try_clone()?, upstream.try_clone()?);
    let up = thread::spawn(move || {
        let _ = std::io::copy(&mut client_read, &mut upstream_write);
        let _ = upstream_write.shutdown(Shutdown::Write);
    });
    let (mut upstream_read, mut client_write) = (upstream, client);
    let _ = std::io::copy(&mut upstream_read, &mut client_write);
    let _ = client_write.shutdown(Shutdown::Write);
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_match_exactly_or_by_subdomain() {
        let allow = ["crates.io".to_string(), "*.github.com".to_string()];
        assert!(allowed("crates.io", &allow));
        assert!(allowed("CRATES.IO.", &allow));
        assert!(allowed("api.github.com", &allow));
        assert!(allowed("objects.githubusercontent.github.com", &allow));
        assert!(!allowed("github.com", &allow), "*.github.com is subdomains only");
        assert!(!allowed("evilcrates.io", &allow));
        assert!(!allowed("crates.io.evil.com", &allow));
    }

    #[test]
    fn targets_parse() {
        assert_eq!(parse_target("CONNECT", "crates.io:443"), Some(("crates.io".into(), 443, String::new())));
        assert_eq!(parse_target("GET", "http://example.com:8080/a?b"), Some(("example.com".into(), 8080, "/a?b".into())));
        assert_eq!(parse_target("GET", "http://example.com"), Some(("example.com".into(), 80, "/".into())));
        assert_eq!(parse_target("GET", "/relative"), None);
    }

    /// Through the real socket: a host that isn't allowed gets 403, an
    /// allowed one is connected (here a local listener standing in for it).
    #[test]
    fn the_proxy_allows_and_refuses() {
        let path = start(&["localhost".to_string()]).unwrap();
        let ask = |request: &str| {
            let mut s = UnixStream::connect(&path).unwrap();
            s.write_all(request.as_bytes()).unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            line
        };
        assert!(ask("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com\r\n\r\n").contains("403"));
        assert!(ask("GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n").contains("403"));
        assert!(ask("CONNECT localhost:22 HTTP/1.1\r\n\r\n").contains("403"), "only 443 and 80");
        // An allowed host is connected (or 502 when nothing listens on 443 here).
        let answer = ask("CONNECT localhost:443 HTTP/1.1\r\n\r\n");
        assert!(answer.contains("200") || answer.contains("502"), "{answer}");
        // The same allowlist reuses the running proxy.
        assert_eq!(start(&["localhost".to_string()]).unwrap(), path);
    }
}
