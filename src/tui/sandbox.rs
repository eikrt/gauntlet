//! `/init-sandbox`: a form for the agent's bash sandbox (`gauntlet.agent`'s
//! sandbox keys), saved as this directory's `sandbox.lua` next to its
//! sessions (`session::sandbox_config`, outside the project, so the agent
//! can't loosen it). It's applied after the config for every session here
//! (a session's `/config` still overrides it); `/init-sandbox reset` removes
//! it. The form starts from the current settings, and a choice the config
//! rejects keeps the form open with the error, leaving the old file in place.

use crate::agent::AgentSettings;
use crate::modules::{FormField, FormSpec, Submit};

use super::*;

const LIMITS: [&str; 4] = ["cpu", "file_size", "processes", "memory"];

impl App {
    /// This directory's sandbox settings (the file may not exist yet).
    pub(super) fn sandbox_config(&self) -> Option<PathBuf> {
        self.sessions.as_deref().map(session::sandbox_config)
    }

    /// `/init-sandbox [reset]`.
    pub(super) fn init_sandbox(&mut self, arg: &str) {
        let Some(path) = self.sandbox_config() else {
            return self.chat.info("no session folder (set $HOME or $XDG_DATA_HOME), so there's nowhere to keep sandbox settings");
        };
        match arg {
            "" => {}
            "reset" => {
                if !path.exists() {
                    return self.chat.info("this directory has no /init-sandbox settings");
                }
                if let Err(e) = std::fs::remove_file(&path) {
                    return self.chat.info(format!("can't remove {}: {e}", path.display()));
                }
                return match self.reload() {
                    Ok(()) => self.chat.info(format!("sandbox settings removed; {}", self.sandbox_status())),
                    Err(e) => self.chat.info(format!("sandbox settings removed, but the config doesn't load without them:\n{e}")),
                };
            }
            _ => return self.chat.info("usage: /init-sandbox (a form) or /init-sandbox reset"),
        }
        let Some(agent) = &self.config.agent else {
            return self.chat.info("there's no agent (gauntlet.agent isn't set), so there's no sandbox to set up");
        };
        if self.chat_busy() || self.agents.iter().any(|a| a.status() == "working") {
            return self.chat.info("wait until the chat and the agents are done (or esc), then /init-sandbox");
        }
        let spec = sandbox_form(agent);
        self.open_form(spec);
    }

    /// The form was submitted: write `sandbox.lua` and reload. On an error
    /// the previous file comes back and the form stays open.
    pub(super) fn submit_sandbox(&mut self, spec: &FormSpec) -> Result<(), String> {
        let path = self.sandbox_config().ok_or("no session folder")?;
        let lua = sandbox_lua(spec, &self.cwd);
        let before = std::fs::read(&path).ok();
        path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&path, lua)).map_err(|e| format!("can't write {}: {e}", path.display()))?;
        if let Err(e) = self.reload() {
            let restored = match &before {
                Some(bytes) => std::fs::write(&path, bytes),
                None => std::fs::remove_file(&path),
            };
            self.notice = None; // the old config stays, nothing failed for good
            let e = e.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_start_matches("runtime error: ").to_string();
            return Err(match restored {
                Ok(()) => e,
                Err(r) => format!("{e} (and {} couldn't be restored: {r})", path.display()),
            });
        }
        let mut msg = format!("sandbox settings saved to {} and applied: {}", path.display(), self.sandbox_status());
        if self.agent_can_write(&path) {
            msg.push_str("\nwarning: the agent can write that file (it's under the project), so it could change its own sandbox");
        }
        if !self.agents.is_empty() {
            msg.push_str("\nbackground agents keep the sandbox they were started with");
        }
        self.chat.info(msg);
        Ok(())
    }

    fn sandbox_status(&self) -> String {
        match &self.config.agent {
            Some(agent) => agent.bash_policy().describe(),
            None => "there's no agent now (gauntlet.agent isn't set)".into(),
        }
    }
}

/// `/home/me/x` → `~/x`, for the form's path lists.
fn shorten(path: &Path) -> String {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| shorten(p)).collect::<Vec<_>>().join(", ")
}

/// A limit as the form shows it: seconds or a byte size, or "off".
fn limit_text(name: &str, value: Option<u64>) -> String {
    let Some(n) = value else { return "off".into() };
    if name == "cpu" || name == "processes" {
        return n.to_string();
    }
    for (unit, shift) in [("T", 40), ("G", 30), ("M", 20), ("K", 10)] {
        if n >= 1 << shift && n % (1 << shift) == 0 {
            return format!("{}{unit}", n >> shift);
        }
    }
    n.to_string()
}

/// Which backends work here, for the sandbox field's hint.
fn availability() -> String {
    let mark = |ok: bool| if ok { "✓" } else { "✗" };
    format!(
        "landlock {} · podman {} · vm {}",
        mark(crate::sandbox::kernel_abi().is_some()),
        mark(crate::podman::available().is_ok()),
        mark(crate::vm::available(&Default::default()).is_ok())
    )
}

/// The form, starting from the current settings.
fn sandbox_form(agent: &AgentSettings) -> FormSpec {
    let h = &agent.hardening;
    let backend = match (agent.sandbox, &agent.podman, &agent.vm) {
        (false, _, _) => "off",
        (_, Some(_), _) => "podman",
        (_, _, Some(_)) => "vm",
        _ => "landlock",
    };
    let (network, ports) = match (&h.hosts, &h.connect) {
        (Some(_), _) => ("hosts", String::new()),
        (None, None) => ("all", String::new()),
        (None, Some(p)) if p.is_empty() => ("none", String::new()),
        (None, Some(p)) if *p == [80, 443] => ("web", String::new()),
        (None, Some(p)) => ("ports", p.iter().map(u16::to_string).collect::<Vec<_>>().join(", ")),
    };
    let podman = agent.podman.clone().unwrap_or_default();
    let vm = agent.vm.clone().unwrap_or_default();
    let on_off = |b: bool| if b { "on" } else { "off" };
    let limits = [h.limits.cpu, h.limits.file_size, h.limits.processes, h.limits.memory];
    let mut fields = vec![
        FormField::choice("sandbox", "sandbox", &["landlock", "podman", "vm", "off"], backend, &availability()),
        FormField::text("image", "  image", &podman.image, "podman image").when("sandbox", "podman"),
        FormField::text("vm_memory", "  memory", &vm.memory, "VM memory, e.g. 4G").when("sandbox", "vm"),
        FormField::number("vm_cpus", "  cpus", vm.cpus as i64, 1, 64, "VM cpus").when("sandbox", "vm"),
        FormField::choice("isolate", "isolate", &["off", "on"], on_off(h.isolate), "own namespaces: empty home, private /tmp").when("sandbox", "landlock"),
        FormField::choice("review", "  review", &["off", "on"], on_off(agent.review), "changes wait in an overlay for /apply").when("isolate", "on"),
        FormField::choice("reads", "reads", &["all", "project"], if h.readable.is_some() { "project" } else { "all" }, "project: also system dirs and toolchains").when("sandbox", "landlock"),
        FormField::text("readable", "  readable", &join_paths(h.readable.as_deref().unwrap_or_default()), "more readable dirs, comma-separated").when("reads", "project"),
        FormField::choice("network", "network", &["all", "web", "none", "ports", "hosts"], network, "hosts: isolate or vm; podman: all/none"),
        FormField::text("ports", "  ports", &ports, "TCP ports, comma-separated").when("network", "ports"),
        FormField::text("hosts", "  hosts", &h.hosts.clone().unwrap_or_default().join(", "), "e.g. crates.io, github.com").when("network", "hosts"),
        FormField::text("writable", "writable", &join_paths(&agent.writable), "extra writable dirs, comma-separated"),
        FormField::text("hide", "hide", &h.hide.join(", "), "read as empty (isolate, podman, vm)"),
        FormField::text("keep_env", "keep_env", &h.keep_env.join(", "), "secret-looking vars to pass anyway"),
    ];
    for (name, value) in LIMITS.iter().zip(limits) {
        let hint = match *name {
            "cpu" => "limit: CPU seconds per process, or off",
            "file_size" => "limit: bytes per file (K/M/G), or off",
            "processes" => "limit: all your processes, or off",
            _ => "limit: address space (K/M/G), or off",
        };
        fields.push(FormField::text(name, name, &limit_text(name, value), hint));
    }
    FormSpec { title: "init sandbox".into(), fields, submit: Submit::Sandbox }
}

/// A comma-separated list as Lua strings.
fn list(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| format!("{s:?}")).collect()
}

fn lua_list(text: &str) -> String {
    format!("{{ {} }}", list(text).join(", "))
}

/// The `sandbox.lua` for the submitted form. Every sandbox key is set (or
/// cleared with nil), so nothing from the config mixes in.
fn sandbox_lua(spec: &FormSpec, cwd: &Path) -> String {
    let get = |name: &str| spec.get(name).unwrap_or_default();
    let backend = get("sandbox");
    let mut keys: Vec<(&str, String)> = Vec::new();
    let nil = || "nil".to_string();
    keys.push((
        "sandbox",
        match backend.as_str() {
            "podman" => "\"podman\"".into(),
            "vm" => "\"vm\"".into(),
            "off" => "false".into(),
            _ => "true".into(),
        },
    ));
    let landlock = backend == "landlock";
    let isolate = landlock && get("isolate") == "on";
    keys.push(("isolate", if isolate { "true".into() } else { nil() }));
    keys.push(("review", if isolate && get("review") == "on" { "true".into() } else { nil() }));
    let project = landlock && get("reads") == "project";
    keys.push(("reads", if project { "\"project\"".into() } else { nil() }));
    keys.push(("readable", if project && !list(&get("readable")).is_empty() { lua_list(&get("readable")) } else { nil() }));
    let network = match get("network").as_str() {
        "web" => "\"web\"".into(),
        "none" => "\"none\"".into(),
        "ports" => {
            let ports: Vec<String> = get("ports").split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
            format!("{{ {} }}", ports.join(", "))
        }
        "hosts" => format!("{{ hosts = {} }}", lua_list(&get("hosts"))),
        _ => nil(),
    };
    keys.push(("network", network));
    keys.push(("writable", if list(&get("writable")).is_empty() { nil() } else { lua_list(&get("writable")) }));
    // `hide` is refused where it means nothing (Landlock without isolate).
    let hides = isolate || backend == "podman" || backend == "vm";
    keys.push(("hide", if hides { lua_list(&get("hide")) } else { nil() }));
    keys.push(("keep_env", if list(&get("keep_env")).is_empty() { nil() } else { lua_list(&get("keep_env")) }));
    let limits: Vec<String> = LIMITS
        .iter()
        .map(|name| {
            let text = get(name);
            let text = text.trim();
            let value = match text {
                "" | "off" | "false" | "0" => "false".to_string(),
                _ if text.chars().all(|c| c.is_ascii_digit()) => text.to_string(),
                _ => format!("{text:?}"),
            };
            format!("{name} = {value}")
        })
        .collect();
    keys.push(("limits", format!("{{ {} }}", limits.join(", "))));
    keys.push(("podman", if backend == "podman" { format!("{{ image = {:?} }}", get("image").trim()) } else { nil() }));
    keys.push((
        "vm",
        if backend == "vm" { format!("{{ memory = {:?}, cpus = {} }}", get("vm_memory").trim(), get("vm_cpus")) } else { nil() },
    ));

    let mut out = format!(
        "-- The agent's sandbox in\n\
         --   {}\n\
         -- written by /init-sandbox (run it again to change these, or\n\
         -- /init-sandbox reset to remove this file). It's applied after the config\n\
         -- for every session in this directory; a session's /config still\n\
         -- overrides it. See gauntlet.lua for what each key means.\n\
         if gauntlet.agent == true then gauntlet.agent = {{}} end\n\
         local agent = gauntlet.agent\n\
         if type(agent) ~= \"table\" then return end\n",
        cwd.display()
    );
    for (key, value) in keys {
        out.push_str(&format!("agent.{key} = {value}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(set: &[(&str, &str)]) -> FormSpec {
        let mut spec = sandbox_form(&AgentSettings {
            root: PathBuf::from("/p"),
            mode: agent::Mode::Manual,
            allow: Vec::new(),
            sandbox: true,
            writable: Vec::new(),
            hardening: Default::default(),
            review: false,
            podman: None,
            vm: None,
        });
        for (name, value) in set {
            let f = spec.fields.iter_mut().find(|f| f.name == *name).unwrap();
            match &mut f.text {
                Some(text) => *text = value.to_string(),
                None => f.value = f.choices.iter().position(|c| c == value).unwrap() as i64,
            }
        }
        spec
    }

    /// The generated file loads, and the settings come back as chosen.
    fn load(spec: &FormSpec, name: &str) -> Result<AgentSettings, String> {
        let dir = std::env::temp_dir().join(format!("gauntlet-init-sandbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gauntlet.lua"), "gauntlet.results = false\ngauntlet.modules = false\ngauntlet.agent = { sandbox = \"podman\", network = \"none\" }").unwrap();
        std::fs::write(dir.join("sandbox.lua"), sandbox_lua(spec, &dir)).unwrap();
        config::load_with(&dir.join("gauntlet.lua"), &[&dir.join("sandbox.lua")]).map(|c| c.agent.unwrap()).map_err(|e| e.to_string())
    }

    #[test]
    fn the_defaults_round_trip() {
        let a = load(&form(&[]), "defaults").unwrap();
        assert!(a.sandbox && a.podman.is_none() && a.vm.is_none(), "the config's podman is replaced");
        assert_eq!(a.hardening, crate::sandbox::Hardening::default());
    }

    #[test]
    fn chosen_settings_are_applied() {
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let spec = form(&[
            ("isolate", "on"),
            ("review", "on"),
            ("network", "hosts"),
            ("hosts", "crates.io, github.com"),
            ("writable", &tmp.display().to_string()),
            ("hide", ".env, secrets.toml"),
            ("cpu", "60"),
            ("file_size", "1G"),
            ("memory", "off"),
        ]);
        let a = load(&spec, "chosen").unwrap();
        let h = &a.hardening;
        assert!(h.isolate && a.review);
        assert_eq!(h.hosts.as_deref(), Some(&["crates.io".to_string(), "github.com".to_string()][..]));
        assert_eq!(a.writable, [tmp]);
        assert_eq!(h.hide, [".env", "secrets.toml"]);
        assert_eq!((h.limits.cpu, h.limits.file_size, h.limits.memory), (Some(60), Some(1 << 30), None));
    }

    #[test]
    fn hidden_fields_are_left_out_and_bad_choices_fail_to_load() {
        // review only counts with isolate; reads=project's list with reads.
        let spec = form(&[("review", "on"), ("readable", "/nonexistent"), ("sandbox", "podman"), ("network", "none")]);
        assert_eq!(spec.get("review"), None, "isolate is hidden for podman, so review is too");
        let a = load(&spec, "hidden").unwrap();
        assert!(a.podman.is_some() && !a.review && a.hardening.readable.is_none());
        assert_eq!(a.hardening.connect, Some(vec![]));
        // Ports are refused with podman: the config says why.
        let e = load(&form(&[("sandbox", "podman"), ("network", "ports"), ("ports", "22")]), "bad").err().unwrap();
        assert!(e.contains("doesn't go with sandbox = \"podman\""), "{e}");
    }

    #[test]
    fn limits_show_as_sizes() {
        assert_eq!(limit_text("file_size", Some(16 << 30)), "16G");
        assert_eq!(limit_text("cpu", Some(3600)), "3600");
        assert_eq!(limit_text("memory", None), "off");
    }
}
