//! Automatic system prompts (`gauntlet.prompts`): once per user prompt the
//! chat picks the prompts that fit it (e.g. `agent-default` + `debugger`)
//! and keeps them through that reply's tool turns. `router` says how:
//! `lua` runs the config's `pick(ctx)` rules, `llm` asks a model to choose
//! from the catalog (a small front-of-queue request, like a compaction),
//! `hybrid` asks the model only when the rules return nil, and `dmodel`
//! does the same with a decision model: a short classification request
//! (thinking off, a grammar of catalog names + "none" on llama.cpp). `/prompt`
//! shows the choice, pins one, or goes back to automatic. `/system <text>`
//! still overrides everything.

use super::*;
use crate::chat::Profile;
use crate::config::Router;
use serde_json::json;

/// The router's request for one prompt: sent before the chat request.
pub(super) struct Routing {
    pub(super) id: u64,
    /// The user prompt waiting for it.
    text: String,
    /// Its transcript entry.
    entry: usize,
}

/// What `choose_profile` decided.
enum Choice {
    /// Send now with this profile (or none: `gauntlet.chat.system`).
    Ready(Option<Profile>),
    /// Ask the router first.
    Route,
}

/// The longest a prompt is quoted to the router.
const ROUTER_TEXT: usize = 4000;

/// The user part of the system prompt: `/system <text>` wins, then the
/// chosen (or pinned) profile, then `gauntlet.chat.system`.
pub(super) fn user_system(chat: &Chat, settings: &config::ChatSettings) -> Option<String> {
    match (&chat.system_override, &chat.profile) {
        (Some(_), _) => chat.system(settings).map(str::to_string),
        (None, Some(profile)) => Some(profile.text.clone()),
        (None, None) => settings.system.clone(),
    }
}

/// The catalog name the router's reply chooses: the one mentioned first
/// (whole names only, so `planner` isn't found in `planners`), or `None`.
pub(super) fn parse_route(reply: &str, catalog: &[(String, String)]) -> Option<String> {
    let reply = reply.to_lowercase();
    let is_name_char = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut best: Option<(usize, &str)> = None;
    for (name, _) in catalog {
        let needle = name.to_lowercase();
        let found = reply.match_indices(&needle).find(|(i, _)| {
            let before = reply[..*i].chars().next_back();
            let after = reply[i + needle.len()..].chars().next();
            !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
        });
        if let Some((i, _)) = found {
            // Earliest wins; at the same place, the longer name.
            if best.is_none_or(|(b, n)| i < b || (i == b && name.len() > n.len())) {
                best = Some((i, name));
            }
        }
    }
    best.map(|(_, n)| n.to_string())
}

/// The router's request: the catalog, the previous choice and the prompt.
fn router_request(catalog: &[(String, String)], text: &str, previous: Option<&str>) -> Request {
    let list: Vec<String> = catalog.iter().map(|(n, w)| format!("- {n}: {w}")).collect();
    let text: String = text.chars().take(ROUTER_TEXT).collect();
    let mut user = format!("Working styles:\n{}\n\n", list.join("\n"));
    if let Some(p) = previous {
        user.push_str(&format!("The previous request used: {p}. Keep it if this request continues that one.\n\n"));
    }
    user.push_str(&format!("Request:\n<request>\n{text}\n</request>\n\nReply with the name of the one working style that fits the request best, and nothing else."));
    Request {
        messages: vec![
            json!({ "role": "system", "content": "You route requests to a coding assistant: you choose the working style (system prompt) it should use. You don't answer the request." }),
            json!({ "role": "user", "content": user }),
        ],
        tools: None,
        // Room for thinking models; the answer itself is one word.
        max_tokens: 1024,
        temperature: 0.0,
        extra: None,
    }
}

/// The decision model's request: classify the prompt as one catalog name or
/// "none". On a llama.cpp server (`local`) thinking is turned off and a
/// grammar allows only those answers, which makes it fast (about a second on
/// a 35B model) and keeps it from answering the request instead.
pub(super) fn dmodel_request(catalog: &[(String, String)], text: &str, local: bool) -> Request {
    let mut system = String::from("You choose the working style a coding assistant uses for a request. Reply with one style name.\n");
    for (name, when) in catalog {
        system.push_str(&format!("{name}: {when}\n"));
    }
    system.push_str("none: any other coding task (add, change, refactor, rename, document, configure).");
    let text: String = text.chars().take(ROUTER_TEXT).collect();
    let extra = local.then(|| {
        // Catalog names are checked at load to be plain words, so they need no escaping.
        let choices: Vec<String> = catalog.iter().map(|(n, _)| format!("\"{n}\"")).chain(["\"none\"".to_string()]).collect();
        json!({
            "grammar": format!("root ::= {}", choices.join(" | ")),
            "chat_template_kwargs": { "enable_thinking": false },
        })
    });
    Request {
        messages: vec![json!({ "role": "system", "content": system }), json!({ "role": "user", "content": format!("Request:\n{text}") })],
        tools: None,
        // A name is a few tokens; a hosted model without a grammar gets some slack.
        max_tokens: if local { 16 } else { 64 },
        temperature: 0.0,
        extra,
    }
}

impl App {
    /// The `ctx` table `pick` gets.
    fn pick_ctx(&self, text: &str, routed: Option<&str>, can_route: bool, previous: Option<&[String]>) -> mlua::Result<mlua::Table> {
        let lua = &self.config.lua;
        let target = &self.config.targets[self.target];
        let ctx = lua.create_table()?;
        ctx.set("text", text)?;
        ctx.set("mode", self.mode_name())?;
        config::model_ctx(&ctx, target, self.chat_reasoning())?;
        ctx.set("local_model", client::has_props(&target.server, &target.access))?;
        ctx.set("context_size", self.context_size(self.target))?;
        let asked = self.chat.messages.iter().filter(|m| m["role"] == "user").count();
        ctx.set("turn", asked + 1)?;
        ctx.set("previous", previous.map(|p| p.to_vec()))?;
        ctx.set("can_route", can_route)?;
        ctx.set("routed", routed)?;
        Ok(ctx)
    }

    /// Run `pick`: its names, or `None` (nil, no `pick`, or an error, which
    /// is shown).
    fn run_pick(&mut self, text: &str, routed: Option<&str>, can_route: bool, previous: Option<&[String]>) -> Option<Vec<String>> {
        let pick = self.config.prompts.as_ref()?.pick.clone()?;
        let result = self
            .pick_ctx(text, routed, can_route, previous)
            .and_then(|ctx| pick.call::<Option<Vec<String>>>(ctx));
        match result {
            Ok(names) => names.filter(|n| !n.is_empty()),
            Err(e) => {
                let e = e.to_string();
                self.chat.info(format!("gauntlet.prompts.pick failed: {}", e.lines().next().unwrap_or(&e)));
                None
            }
        }
    }

    /// The text `gauntlet.prompts.adapt` adds for a model, beside the `used`
    /// prompts. A failure is shown once and adds nothing.
    pub(super) fn adaptation(&mut self, target: usize, level: Option<&str>, mode: Option<&str>, background: bool, used: &[String]) -> Option<String> {
        let settings = self.config.prompts.as_ref()?;
        let names = settings.adaptations(&self.config.lua, &self.config.targets[target], level, mode, background, used);
        match names.and_then(|names| settings.text(&names)) {
            Ok(text) => Some(text).filter(|t| !t.is_empty()),
            Err(e) => {
                if self.adapt_error.as_ref() != Some(&e) {
                    self.chat.info(format!("gauntlet.prompts: {e}"));
                    self.adapt_error = Some(e);
                }
                None
            }
        }
    }

    /// The chat's `adaptation`: only beside an automatic or pinned prompt;
    /// `/system` and `gauntlet.chat.system` are sent as written.
    pub(super) fn chat_adaptation(&mut self) -> Option<String> {
        if self.chat.system_override.is_some() {
            return None;
        }
        let used = self.chat.profile.as_ref()?.names.clone();
        let (level, mode) = (self.chat_reasoning().map(str::to_string), self.mode_name());
        self.adaptation(self.target, level.as_deref(), mode.as_deref(), false, &used)
    }

    /// The agent mode as Lua sees it; `None` in a plain chat.
    fn mode_name(&self) -> Option<String> {
        self.workspace.as_ref().map(|_| format!("{:?}", self.mode).to_lowercase())
    }

    /// Load `names` into a profile; a prompt that won't load is shown and
    /// gives `None`.
    fn make_profile(&mut self, names: Vec<String>, source: &'static str, prompt: &str) -> Option<Profile> {
        let settings = self.config.prompts.as_ref()?;
        if names.is_empty() {
            return None;
        }
        match settings.text(&names) {
            Ok(text) => Some(Profile { names, text, source, prompt: prompt.to_string() }),
            Err(e) => {
                self.chat.info(format!("gauntlet.prompts: {e}"));
                None
            }
        }
    }

    /// `gauntlet.prompts.default`, as a profile.
    fn default_profile(&mut self, prompt: &str) -> Option<Profile> {
        let names = self.config.prompts.as_ref()?.default.clone();
        self.make_profile(names, "default", prompt)
    }

    fn choose_profile(&mut self, text: &str) -> Choice {
        let Some(settings) = &self.config.prompts else { return Choice::Ready(None) };
        let router = settings.router;
        if let Some(names) = self.chat.pinned.clone() {
            return Choice::Ready(self.make_profile(names, "pinned", text));
        }
        let previous = self.chat.profile.as_ref().map(|p| p.names.clone());
        match router {
            Router::Llm => Choice::Route,
            Router::Lua | Router::Hybrid | Router::Dmodel => match self.run_pick(text, None, router != Router::Lua, previous.as_deref()) {
                Some(names) => Choice::Ready(self.make_profile(names, "rule", text).or_else(|| self.default_profile(text))),
                None if router != Router::Lua => Choice::Route,
                None => Choice::Ready(self.default_profile(text)),
            },
        }
    }

    /// Send a user prompt: choose its system prompt first (asking the router
    /// when needed), then `send_chosen`.
    pub(super) fn send_prompt(&mut self, text: String) {
        match self.choose_profile(&text) {
            Choice::Ready(profile) => {
                self.chat.profile = profile;
                self.send_chosen(text);
            }
            Choice::Route => self.start_routing(text),
        }
    }

    fn start_routing(&mut self, text: String) {
        let Some(settings) = &self.config.prompts else { return self.send_chosen(text) };
        // The router's model; one dropped by a reload falls back to the chat's.
        let target = settings
            .router_model
            .as_ref()
            .and_then(|m| self.config.targets.iter().position(|t| t.name == *m))
            .unwrap_or(self.target);
        let previous = self.chat.profile.as_ref().filter(|p| p.source == "router" || p.source == "dmodel").and_then(|p| p.names.last().cloned());
        let request = match settings.router {
            Router::Dmodel => {
                let t = &self.config.targets[target];
                dmodel_request(&settings.catalog, &text, client::has_props(&t.server, &t.access))
            }
            _ => router_request(&settings.catalog, &text, previous.as_deref()),
        };
        let entry = self.chat.push_tool(ToolEntry::new("choosing a prompt".into(), ToolStatus::Running(Instant::now())));
        let id = self.next_id;
        self.next_id += 1;
        let t = &self.config.targets[target];
        let job = Job { id, server: t.server.clone(), model: t.model.clone(), access: t.access.clone(), request, task: false, hold: false, affinity: "router".into(), slot: None };
        self.jobs.push(job, true);
        self.track(id, Source::Router, target);
        self.routing = Some(Routing { id, text, entry });
    }

    pub(super) fn finish_routing(&mut self, result: Result<Outcome, String>) {
        let Some(r) = self.routing.take() else { return };
        let Some(settings) = &self.config.prompts else { return self.send_chosen(r.text) };
        let (default, catalog) = (settings.default.clone(), settings.catalog.clone());
        let source = if settings.router == Router::Dmodel { "dmodel" } else { "router" };
        // The decision model may say no style fits: the rules' default for the mode.
        if source == "dmodel" && result.as_ref().is_ok_and(|o| o.content.trim().eq_ignore_ascii_case("none")) {
            let names = self.run_pick(&r.text, None, false, None).unwrap_or(default);
            let profile = self.make_profile(names, "dmodel", &r.text).or_else(|| self.default_profile(&r.text));
            if let Some(entry) = self.chat.tool_mut(r.entry) {
                entry.status = ToolStatus::Done;
                entry.output = format!("dmodel: no special style → {}", profile.as_ref().map_or("(none)".into(), |p| p.names.join(" + ")));
            }
            self.chat.profile = profile;
            return self.send_chosen(r.text);
        }
        let chosen = match &result {
            Ok(o) => parse_route(&o.content, &catalog).ok_or_else(|| {
                let reply: String = o.content.trim().chars().take(60).collect();
                if reply.is_empty() { "an empty reply".to_string() } else { format!("\"{reply}\"") }
            }),
            Err(e) => Err(e.clone()),
        };
        let (profile, status, output) = match chosen {
            Ok(name) => {
                let names = self.run_pick(&r.text, Some(&name), false, None).unwrap_or_else(|| {
                    let mut names = default;
                    if !names.contains(&name) {
                        names.push(name.clone());
                    }
                    names
                });
                let profile = self.make_profile(names, source, &r.text).or_else(|| self.default_profile(&r.text));
                (profile, ToolStatus::Done, format!("{source} chose {name}"))
            }
            Err(why) => (self.default_profile(&r.text), ToolStatus::Failed, format!("{source} gave no prompt name ({why}); using the default")),
        };
        let shown = match &profile {
            Some(p) => format!("{output} → {}", p.names.join(" + ")),
            None => output,
        };
        if let Some(entry) = self.chat.tool_mut(r.entry) {
            entry.status = status;
            entry.output = shown;
        }
        self.chat.profile = profile;
        self.send_chosen(r.text);
    }

    /// Esc while routing: the prompt goes back into the input box.
    pub(super) fn cancel_routing(&mut self) {
        let Some(r) = self.routing.take() else { return };
        self.cancel_ids(std::iter::once(r.id));
        if let Some(entry) = self.chat.tool_mut(r.entry) {
            entry.status = ToolStatus::Skipped("cancelled".into());
        }
        self.chat.input.set(r.text);
    }

    /// The mode changed: choose again for the current prompt with the rules
    /// (never the router, which would cost a request per Shift+Tab), so plan
    /// mode gets its planner from the next turn on. A router's choice is
    /// kept, recombined for the new mode.
    pub(super) fn repick_profile(&mut self) {
        self.repick(None);
    }

    /// The chat's model or reasoning level changed: choose again as for a new
    /// mode, but a follow-up ("ok, go on") keeps the style it continued.
    pub(super) fn model_changed(&mut self) {
        let previous = self.chat.profile.as_ref().map(|p| p.names.clone());
        self.repick(previous.as_deref());
    }

    fn repick(&mut self, previous: Option<&[String]>) {
        let Some(profile) = self.chat.profile.clone() else { return };
        if self.chat.pinned.is_some() {
            return;
        }
        let routed = (profile.source == "router" || profile.source == "dmodel").then(|| profile.names.last().cloned()).flatten();
        let names = match self.run_pick(&profile.prompt, routed.as_deref(), false, previous) {
            Some(names) => names,
            None => return,
        };
        let source = if routed.is_some() { profile.source } else { "rule" };
        if let Some(new) = self.make_profile(names, source, &profile.prompt) {
            self.chat.profile = Some(new);
        }
    }

    /// `/prompt`, `/prompt name[+name]`, `/prompt auto`.
    pub(super) fn prompt_command(&mut self, arg: &str) {
        let Some(settings) = &self.config.prompts else {
            return self.chat.info("gauntlet.prompts isn't set (see prompts/README.md); /system sets a prompt by hand");
        };
        match arg {
            "" => {
                let current = match &self.chat.profile {
                    Some(p) => format!("{} ({})", p.names.join(" + "), p.source),
                    None => "none yet (chosen when you send a prompt)".into(),
                };
                let target = &self.config.targets[self.target];
                let (level, mode) = (self.chat_reasoning(), self.mode_name());
                let used = self.chat.profile.as_ref().map(|p| p.names.clone()).unwrap_or_default();
                let thinking = if target.traits.thinking(level) { "thinking" } else { "not thinking" };
                let mut lines = vec![
                    format!("prompt: {current}"),
                    format!("model: {} ({} tier, {thinking})", target.name, target.traits.tier.as_str()),
                    format!("router: {}", settings.router.as_str()),
                ];
                if self.chat.profile.is_some() && self.chat.system_override.is_none() {
                    match settings.adaptations(&self.config.lua, target, level, mode.as_deref(), false, &used) {
                        Ok(names) if names.is_empty() => {}
                        Ok(names) => lines.insert(2, format!("added for the model: {}", names.join(" + "))),
                        Err(e) => lines.insert(2, e),
                    }
                }
                if self.chat.pinned.is_some() {
                    lines.push("pinned: /prompt auto goes back to automatic".into());
                }
                if self.chat.system_override.is_some() {
                    lines.push("/system is set and replaces it (/system - resets)".into());
                }
                if !settings.catalog.is_empty() {
                    lines.push("router catalog:".into());
                    lines.extend(settings.catalog.iter().map(|(n, w)| format!("  {n:<16} {w}")));
                }
                self.chat.info(lines.join("\n"));
            }
            "auto" => {
                self.chat.pinned = None;
                self.chat.profile = None;
                self.chat.info(format!("prompt → automatic ({}), from the next prompt on", settings.router.as_str()));
            }
            names => {
                let names: Vec<String> = names.split('+').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
                let prompt = self.chat.profile.as_ref().map(|p| p.prompt.clone()).unwrap_or_default();
                if let Some(profile) = self.make_profile(names.clone(), "pinned", &prompt) {
                    self.chat.profile = Some(profile);
                    self.chat.pinned = Some(names.clone());
                    self.chat.info(format!("prompt → {} (pinned; /prompt auto undoes it)", names.join(" + ")));
                }
            }
        }
    }

    /// `◆ agent-default+debugger (rule)` for the status line.
    pub(super) fn profile_badge(&self) -> Option<String> {
        let p = self.chat.profile.as_ref()?;
        let overridden = if self.chat.system_override.is_some() { ", /system overrides" } else { "" };
        Some(format!("◆ {} ({}{overridden})", p.names.join("+"), p.source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<(String, String)> {
        ["planner", "reviewer", "debugger", "codebase-guide"].iter().map(|n| (n.to_string(), String::new())).collect()
    }

    #[test]
    fn decision_requests_are_constrained_on_llama_cpp_only() {
        let catalog = vec![("debugger".to_string(), "something is broken.".to_string()), ("reviewer".to_string(), "review changes.".to_string())];
        let local = dmodel_request(&catalog, "tests fail", true);
        let extra = local.extra.unwrap();
        assert_eq!(extra["grammar"], r#"root ::= "debugger" | "reviewer" | "none""#);
        assert_eq!(extra["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!((local.max_tokens, local.temperature), (16, 0.0));
        let system = local.messages[0]["content"].as_str().unwrap();
        assert!(system.contains("debugger: something is broken.\nreviewer: review changes.\nnone: any other"), "{system}");
        assert_eq!(local.messages[1]["content"], "Request:\ntests fail");
        // Hosted APIs would reject llama.cpp fields.
        let hosted = dmodel_request(&catalog, "tests fail", false);
        assert!(hosted.extra.is_none());
        assert_eq!(parse_route("reviewer", &catalog).as_deref(), Some("reviewer"));
    }

    #[test]
    fn router_replies_map_to_catalog_names() {
        let c = catalog();
        assert_eq!(parse_route("reviewer", &c).as_deref(), Some("reviewer"));
        assert_eq!(parse_route("**Reviewer**\nbecause it asks for a review", &c).as_deref(), Some("reviewer"));
        assert_eq!(parse_route("`debugger` (not planner)", &c).as_deref(), Some("debugger"));
        assert_eq!(parse_route("planners are nice", &c), None);
        assert_eq!(parse_route("nonsense", &c), None);
        assert_eq!(parse_route("", &c), None);
    }

    #[test]
    fn system_text_precedence() {
        let settings = config::ChatSettings {
            system: Some("config".into()),
            max_tokens: Some(1),
            temperature: 0.0,
            tools: Vec::new(),
            tool_schemas: None,
            max_turns: 1,
            auto_compact: None,
            reasoning: None,
        };
        let mut chat = Chat::default();
        assert_eq!(user_system(&chat, &settings).as_deref(), Some("config"));
        chat.profile = Some(Profile { names: vec!["x".into()], text: "picked".into(), source: "rule", prompt: String::new() });
        assert_eq!(user_system(&chat, &settings).as_deref(), Some("picked"));
        chat.system_override = Some(Some("typed".into()));
        assert_eq!(user_system(&chat, &settings).as_deref(), Some("typed"));
        // `/system -` clears the override, so the profile is back.
        chat.system_override = None;
        assert_eq!(user_system(&chat, &settings).as_deref(), Some("picked"));
    }

    /// A follow-up and a routed base prompt both move to the new model's base.
    #[test]
    fn default_rules_follow_the_tier() {
        let lua = mlua::Lua::new();
        let pick: mlua::Function = lua.load(include_str!("../../prompts/select.lua")).eval().unwrap();
        let run = |fields: &str| pick.call::<Option<Vec<String>>>(lua.load(format!("return {{ {fields} }}")).eval::<mlua::Table>().unwrap()).unwrap();
        // The tier wins over local_model, which is only for callers without one.
        assert_eq!(run("text = 'x', mode = 'auto', tier = 'large', local_model = true"), names(&["agent-default"]));
        assert_eq!(run("text = 'x', mode = 'auto', tier = 'small', local_model = false"), names(&["agent-small-model"]));
        assert_eq!(run("text = 'ok, go on', mode = 'auto', tier = 'small', previous = { 'agent-default', 'tdd' }"), names(&["agent-small-model", "tdd"]));
        assert_eq!(run("text = 'x', mode = 'auto', tier = 'large', routed = 'agent-small-model'"), names(&["agent-default"]));
        assert_eq!(run("text = 'x', mode = 'plan', tier = 'large', routed = 'agent-small-model'"), names(&["planner"]));
    }

    /// The shipped config's `adapt`, through the real loader.
    #[test]
    fn shipped_prompts_adapt_to_the_model() {
        let dir = std::env::temp_dir().join(format!("gauntlet-adapt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::setup::create(&dir).unwrap();
        crate::permissions::trust_all_for_tests();
        let config = config::load(&dir.join("gauntlet.lua")).unwrap();
        let settings = config.prompts.as_ref().unwrap();
        let adapt = |model: &str, level: Option<&str>, mode: Option<&str>, background: bool, used: &[&str]| {
            let target = config.targets.iter().find(|t| t.name == model).unwrap();
            let used: Vec<String> = used.iter().map(|s| s.to_string()).collect();
            let added = settings.adaptations(&config.lua, target, level, mode, background, &used).unwrap();
            settings.text(&added).unwrap();
            added.join("+")
        };
        let auto = Some("auto");
        assert_eq!(adapt("qwen4-35b-a3b", None, auto, false, &["agent-small-model"]), "");
        assert_eq!(adapt("qwen4-35b-a3b", Some("off"), auto, false, &["agent-small-model"]), "no-thinking");
        assert_eq!(adapt("qwen4-35b-a3b", Some("off"), auto, true, &[]), "agent-small-model+no-thinking");
        assert_eq!(adapt("qwen4-35b-a3b", Some("off"), None, false, &["concise"]), "");
        assert_eq!(adapt("opus-5.5", Some("off"), auto, true, &[]), "", "it can't be turned off");
        assert_eq!(adapt("haiku-4.5", Some("high"), auto, true, &[]), "agent-small-model+no-thinking", "the level isn't sent");
        assert_eq!(adapt("haiku-4.5", None, Some("plan"), true, &[]), "", "plan mode changes nothing, and its tools are read-only");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs prompts/select.lua (the default rules) on a context.
    fn pick(mode: Option<&str>, text: &str, previous: Option<&[&str]>, can_route: bool, local: bool) -> Option<Vec<String>> {
        let lua = mlua::Lua::new();
        let pick: mlua::Function = lua.load(include_str!("../../prompts/select.lua")).eval().unwrap();
        let ctx = lua.create_table().unwrap();
        ctx.set("text", text).unwrap();
        ctx.set("mode", mode).unwrap();
        ctx.set("local_model", local).unwrap();
        ctx.set("can_route", can_route).unwrap();
        ctx.set("previous", previous.map(|p| p.iter().map(|s| s.to_string()).collect::<Vec<_>>())).unwrap();
        pick.call(ctx).unwrap()
    }

    fn names(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn default_rules() {
        let auto = Some("auto");
        assert_eq!(pick(Some("plan"), "How does the job queue pick a slot?", None, false, false), names(&["codebase-guide"]));
        assert_eq!(pick(Some("plan"), "add a /prompt command", None, false, false), names(&["planner"]));
        // What /explore sends: a tour, in any mode.
        assert_eq!(pick(Some("plan"), "Give me a tour of this codebase.", None, true, false), names(&["explorer"]));
        assert_eq!(pick(auto, "Give me a tour of this codebase, focused on src/tui.", None, true, false), names(&["agent-default", "explorer"]));
        assert_eq!(pick(auto, "cargo test fails with a panic in config.rs", None, false, false), names(&["agent-default", "debugger"]));
        assert_eq!(pick(auto, "cargo test fails", None, false, true), names(&["agent-small-model", "debugger"]));
        assert_eq!(pick(Some("manual"), "review my diff", None, true, false), names(&["agent-default", "reviewer"]));
        assert_eq!(pick(auto, "write a commit message", None, false, false), names(&["agent-default", "commit-message"]));
        assert_eq!(pick(auto, "add error handling to load()", None, false, false), names(&["agent-default"]));
        // A short follow-up keeps the previous choice.
        assert_eq!(pick(auto, "ok, go on", Some(&["agent-default", "tdd"]), true, false), names(&["agent-default", "tdd"]));
        // Nothing specific: the router decides when there is one.
        assert_eq!(pick(auto, "add a dark theme", None, true, false), None);
        assert_eq!(pick(Some("manual"), "add a dark theme", None, false, false), names(&["agent-default", "pair-programmer"]));
        assert_eq!(pick(None, "what's a monad?", None, false, false), names(&["concise"]));
    }

    #[test]
    fn default_rules_combine_a_routed_choice() {
        let lua = mlua::Lua::new();
        let pick: mlua::Function = lua.load(include_str!("../../prompts/select.lua")).eval().unwrap();
        let ctx = lua.create_table().unwrap();
        ctx.set("text", "anything").unwrap();
        ctx.set("mode", "auto").unwrap();
        ctx.set("routed", "tdd").unwrap();
        assert_eq!(pick.call::<Option<Vec<String>>>(ctx.clone()).unwrap(), names(&["agent-default", "tdd"]));
        ctx.set("mode", "plan").unwrap();
        assert_eq!(pick.call::<Option<Vec<String>>>(ctx).unwrap(), names(&["tdd"]));
    }
}
