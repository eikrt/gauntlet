//! Lua module permissions.
//!
//! Modules (`modules/*.lua`) run in a restricted Lua environment: the safe
//! parts of the standard library and gauntlet's API, but no files, no
//! programs, no environment variables, no `require`, no `debug`. A module
//! asks for more in a header line:
//!
//! ```lua
//! --! needs: files, exec
//! ```
//!
//! - `files`: `io`, `os.remove`, `os.rename`, `os.tmpname`
//! - `exec`: `gauntlet.exec` (runs programs outside the sandbox)
//! - `env`: `os.getenv`
//! - `workspace`: `app.set_root` (moves the agent's working directory)
//!
//! A module that needs anything only runs once you've approved those needs
//! for its exact content (a hash, so any change asks again). Approvals live
//! in gauntlet's data folder, outside every project, where the sandboxed
//! agent can't write. Until then its commands are placeholders that ask.
//! The config file itself (and the session config) is yours and stays fully
//! trusted.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mlua::{Function, Lua, Table, Value};
use serde_json::{json, Value as Json};

/// What a module can ask for.
pub const NEEDS: &[&str] = &["files", "exec", "env", "workspace"];

/// Everything: the config's own commands.
pub fn all() -> Vec<String> {
    NEEDS.iter().map(|s| s.to_string()).collect()
}

/// The `--! needs: ...` header (anywhere in the first 30 lines).
pub fn parse_needs(code: &str) -> Result<Vec<String>, String> {
    let mut needs = Vec::new();
    for line in code.lines().take(30) {
        let Some(list) = line.trim().strip_prefix("--!").map(str::trim).and_then(|l| l.strip_prefix("needs:")) else { continue };
        for need in list.split([',', ' ']).map(str::trim).filter(|n| !n.is_empty()) {
            if !NEEDS.contains(&need) {
                return Err(format!("unknown permission `{need}` in `--! needs:` (one of {})", NEEDS.join(", ")));
            }
            if !needs.iter().any(|n| n == need) {
                needs.push(need.to_string());
            }
        }
    }
    Ok(needs)
}

/// A stable content hash (FNV-1a, like the results' fingerprints).
pub fn hash(code: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in code.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Command names a module registers (`gauntlet.command("name"`), found in its
/// source without running it, for the placeholders.
pub fn command_names(code: &str) -> Vec<String> {
    let re = regex::Regex::new(r#"gauntlet\.command\(\s*["']([a-z0-9-]+)["']"#).expect("valid regex");
    let mut names: Vec<String> = re.captures_iter(code).map(|c| c[1].to_string()).collect();
    names.dedup();
    names
}

thread_local! {
    /// Tests: treat every module as approved.
    static TRUST_ALL: Cell<bool> = const { Cell::new(false) };
    /// Tests: approvals file to use instead of the data folder's.
    static FILE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// The needs of the module being loaded, so its commands carry them.
    static CURRENT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub fn trust_all_for_tests() {
    TRUST_ALL.with(|t| t.set(true));
}

#[cfg(test)]
pub fn approvals_file_for_tests(path: PathBuf) {
    TRUST_ALL.with(|t| t.set(false));
    FILE.with(|f| *f.borrow_mut() = Some(path));
}

/// Run `f` (a module's top-level code) with `needs` as the module's needs.
pub fn with_needs<T>(needs: &[String], f: impl FnOnce() -> T) -> T {
    CURRENT.with(|c| *c.borrow_mut() = Some(needs.to_vec()));
    let out = f();
    CURRENT.with(|c| *c.borrow_mut() = None);
    out
}

/// The needs of whoever is registering a command right now: the module
/// being loaded, or (outside module loading) the trusted config.
pub fn current() -> Vec<String> {
    CURRENT.with(|c| c.borrow().clone()).unwrap_or_else(all)
}

/// The approvals file: `<data>/gauntlet/module-approvals.json`.
fn approvals_path() -> Option<PathBuf> {
    if let Some(path) = FILE.with(|f| f.borrow().clone()) {
        return Some(path);
    }
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(data) => PathBuf::from(data),
        None => PathBuf::from(std::env::var_os("HOME").filter(|v| !v.is_empty())?).join(".local/share"),
    };
    Some(base.join("gauntlet/module-approvals.json"))
}

fn load_approvals() -> BTreeMap<String, Json> {
    approvals_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<BTreeMap<String, Json>>(&s).ok())
        .unwrap_or_default()
}

/// Whether `needs` are approved for this exact content of `file`.
pub fn approved(file: &Path, hash: &str, needs: &[String]) -> bool {
    if needs.is_empty() || TRUST_ALL.with(Cell::get) {
        return true;
    }
    let entry = load_approvals().remove(&file.display().to_string());
    entry.is_some_and(|e| e["hash"] == hash && needs.iter().all(|n| e["needs"].as_array().is_some_and(|a| a.iter().any(|x| x == n))))
}

/// Record an approval (written atomically).
pub fn approve(file: &Path, hash: &str, needs: &[String]) -> Result<(), String> {
    let path = approvals_path().ok_or("no data folder (set $HOME or $XDG_DATA_HOME) to keep approvals in")?;
    let mut all = load_approvals();
    all.insert(file.display().to_string(), json!({ "hash": hash, "needs": needs }));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&all).unwrap()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The environment a module runs in: safe globals, plus what `needs` grants.
pub fn environment(lua: &Lua, needs: &[String]) -> mlua::Result<Table> {
    let g = lua.globals();
    let env = lua.create_table()?;
    for name in [
        "assert", "error", "ipairs", "next", "pairs", "pcall", "xpcall", "print", "rawequal", "rawget", "rawlen", "rawset", "select",
        "setmetatable", "getmetatable", "tonumber", "tostring", "type", "_VERSION", "string", "table", "math", "utf8", "coroutine",
    ] {
        env.set(name, g.get::<Value>(name)?)?;
    }
    let has = |n: &str| needs.iter().any(|x| x == n);
    let real_os: Table = g.get("os")?;
    let os = lua.create_table()?;
    for name in ["time", "date", "clock", "difftime"] {
        os.set(name, real_os.get::<Value>(name)?)?;
    }
    if has("env") {
        os.set("getenv", real_os.get::<Value>("getenv")?)?;
    }
    if has("files") {
        for name in ["remove", "rename", "tmpname"] {
            os.set(name, real_os.get::<Value>(name)?)?;
        }
        env.set("io", g.get::<Value>("io")?)?;
    }
    env.set("os", os)?;
    // `load` only for text, and only into this environment (no bytecode, no
    // way back to the unrestricted globals).
    let real_load: Function = g.get("load")?;
    let env_key = lua.create_registry_value(env.clone())?;
    let load = lua.create_function(move |lua, (chunk, name): (Value, Option<String>)| {
        let env: Table = lua.registry_value(&env_key)?;
        real_load.call::<mlua::MultiValue>((chunk, name.unwrap_or_else(|| "=(load)".into()), "t", env))
    })?;
    env.set("load", load)?;
    // `gauntlet`: the real table, minus `exec` unless granted.
    let gauntlet: Table = g.get("gauntlet")?;
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    let exec_ok = has("exec");
    let real = gauntlet.clone();
    meta.set(
        "__index",
        lua.create_function(move |_, (_, key): (Table, Value)| {
            if !exec_ok && matches!(&key, Value::String(s) if s.to_str().is_ok_and(|k| k == "exec")) {
                return Err(mlua::Error::runtime("gauntlet.exec needs `--! needs: exec` (and your approval)"));
            }
            real.get::<Value>(key)
        })?,
    )?;
    meta.set("__newindex", gauntlet)?;
    proxy.set_metatable(Some(meta));
    env.set("gauntlet", proxy)?;
    env.set("_G", env.clone())?;
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_headers_parse() {
        assert_eq!(parse_needs("--! needs: files, exec\nlocal x = 1").unwrap(), ["files", "exec"]);
        assert_eq!(parse_needs("-- a module\n--! needs: env workspace env").unwrap(), ["env", "workspace"]);
        assert!(parse_needs("print(1)").unwrap().is_empty());
        assert!(parse_needs("--! needs: network").unwrap_err().contains("unknown permission `network`"));
    }

    #[test]
    fn command_names_are_found_in_source() {
        let code = "gauntlet.command(\"team\", { run = run })\ngauntlet.command( 'wtree', {})";
        assert_eq!(command_names(code), ["team", "wtree"]);
    }

    #[test]
    fn approvals_are_pinned_to_the_content() {
        let file = std::env::temp_dir().join(format!("gauntlet-approvals-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&file);
        approvals_file_for_tests(file.clone());
        let module = Path::new("/m/team.lua");
        let needs = vec!["files".to_string()];
        assert!(approved(module, "h1", &[]), "no needs, nothing to approve");
        assert!(!approved(module, "h1", &needs));
        approve(module, "h1", &needs).unwrap();
        assert!(approved(module, "h1", &needs));
        assert!(!approved(module, "h2", &needs), "changed content asks again");
        assert!(!approved(module, "h1", &["files".into(), "exec".into()]), "new needs ask again");
    }

    #[test]
    fn the_environment_withholds_what_isnt_granted() {
        let lua = Lua::new();
        let gauntlet = lua.create_table().unwrap();
        gauntlet.set("exec", lua.create_function(|_, ()| Ok("ran")).unwrap()).unwrap();
        gauntlet.set("name", "g").unwrap();
        lua.globals().set("gauntlet", gauntlet).unwrap();
        let run = |needs: &[&str], code: &str| -> Result<String, String> {
            let env = environment(&lua, &needs.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
            lua.load(code).set_environment(env).eval::<String>().map_err(|e| e.to_string())
        };
        let none: &[&str] = &[];
        assert_eq!(run(none, "return type(io) .. type(os.execute) .. type(os.getenv) .. type(require) .. type(debug)").unwrap(), "nilnilnilnilnil");
        assert_eq!(run(none, "return string.upper(gauntlet.name) .. os.date('%Y'):sub(1, 2)").unwrap(), "G20");
        assert!(run(none, "return gauntlet.exec()").unwrap_err().contains("needs `--! needs: exec`"));
        // load stays in the restricted environment and refuses bytecode.
        assert_eq!(run(none, "return load('return type(io)')()").unwrap(), "nil");
        assert!(run(none, "local f = load(string.dump(function() end)); return tostring(f)").unwrap() == "nil");
        // Granted needs.
        assert_eq!(run(&["exec"], "return gauntlet.exec()").unwrap(), "ran");
        assert_eq!(run(&["files", "env"], "return type(io.open) .. type(os.getenv)").unwrap(), "functionfunction");
    }
}
