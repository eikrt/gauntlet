-- gauntlet configuration: models and chat settings, plus optional tasks
-- (none by default; examples of every option: tests/smoke.lua)
--
-- `gauntlet` is a global table with harness settings (pre-filled with
-- defaults, overridable here). `task(name, opts)` registers a run that
-- gauntlet executes against the model.
--
-- `expect` (optional) turns a run into a test. It is either a function or a
-- table of built-ins, all of which must pass:
--   contains / not_contains = "text" or { "a", "b" }   -- substring checks
--   matches = "regex" or { ... }                        -- Rust regex syntax
--   json    = true      -- reply parses as JSON (a ```json fence is allowed)
--   finish  = "stop"    -- finish_reason ("length" = hit max_tokens)
-- plus any number of functions in the table's list part. A function gets
-- (reply, info) and returns ok[, reason]; info has finish, reasoning,
-- elapsed, ttft, prompt_tokens, completion_tokens.
--
-- `messages = { { role = "user", content = ... }, ... }` replaces `prompt` for a
-- scripted conversation history (roles: system, user, assistant).
--
-- `tools = { { name, description?, parameters? (JSON schema), handler? } }`
-- offers tools. With a handler, `handler(args, raw_json)` is called and its
-- return value (string, or table → JSON) is sent back as the tool result;
-- the conversation continues up to `max_turns` (default 4096) requests. Without
-- a handler the run ends at the call. `expect = { called = "name" }` checks
-- that a tool was called; check functions get `info.tool_calls` (each with
-- name, arguments, raw_arguments, result) and `info.turns`.
--
-- Every run is appended to `<gauntlet.results>/<config>-<time>.jsonl`
-- (default dir "results" next to this file; `gauntlet.results = false` to
-- disable).
--
-- `runs = N` sends the request N times (default `gauntlet.runs`, 1) and
-- `min_pass` (0..1, default 1) is the fraction of runs that must pass.
--
-- While the TUI is open, saving this file reloads it: unchanged tasks keep
-- their results, changed and new tasks re-run. (Check functions are compared
-- by their source text, so edits to helpers they call go unnoticed; press r.)

gauntlet.server = "http://127.0.0.1:8081"  -- local llama.cpp server
gauntlet.model  = "qwen4-35b-a3b"          -- Qwen4 35B A3B UD-Q5_K_XL

-- To compare models, list them instead of `gauntlet.model`; entries are model
-- ids or { model, name?, server? } (server defaults to gauntlet.server, so
-- give each llama-server its own port). Tasks run on every model unless they
-- set `models = { "name", ... }`.
-- gauntlet.models = {
--     "qwen4-35b-a3b",
--     { name = "gemma", model = "gemma-4-27b", server = "http://127.0.0.1:8082" },
-- }
--
-- Hosted APIs work through their OpenAI-compatible endpoints. `server` is the
-- base URL (with a path, `/chat/completions` is appended; a bare host gets
-- `/v1/chat/completions`), `key` names the environment variable holding the
-- API key (never the key itself; export it or put it in .env next to this
-- file, which is gitignored), `params` overrides request fields (false
-- removes one), `context` is the context window (hosted APIs don't report it)
-- and `parallel` the requests in flight at once. The same keys at the top
-- level (gauntlet.key, …) apply to entries without their own server.

-- `tier`, `thinks` and `reasoning` describe the model to the prompts and to
-- /reasoning. tier = "small" gives it the stricter agent-small-model prompt,
-- "large" agent-default (default: small on a local server, large on a hosted
-- API). thinks = false says it doesn't think at its default level (default
-- true); it then gets the no-thinking prompt. `reasoning` says which levels
-- can be set: false for none, or per level false (unsupported) or the request
-- fields to send, e.g. { off = false, high = { reasoning_effort = "xhigh" } };
-- levels not listed use the usual fields. The small tiers below are a guess:
-- prompts/bench-agent.lua compares the prompts on a model.
-- write_blocks = true makes the agent's `write` take a file from a code block:
-- the model writes the contents as a fenced block in its reply and then calls
-- write with only the path (or calls write first and is then asked for the
-- block). For models that get long files wrong inside a tool call. Default
-- false: try it per model. qwen3.5-4b did worse with it (it calls write first
-- every time, and the extra exchange makes magma re-read part of the prompt).

-- `price` is USD per million tokens, for the cost column of the usage
-- dashboard (/usage): { input, output, long? }, where long = { above, input,
-- output } is the rate once a request's prompt exceeds `above` tokens.
-- Prices as of December 2026 (standard tier, no caching discounts).

-- Claude models via Anthropic's OpenAI-compatible endpoint ($ANTHROPIC_API_KEY;
-- only needed when one is picked). The context window is 1M except for Haiku
-- 4.5 (200K). Sampling parameters are rejected (400) by the Claude 5 models
-- and Opus 4.7/4.8, so those drop `temperature` (`sampling = true` keeps it).
-- `max_tokens` is raised from the chat's default for hosted APIs (4096) so that an agent's `write` of a
-- whole file isn't cut off mid tool call. The endpoint ignores
-- `reasoning_effort`, so no reasoning level can be set; the Claude 5 models
-- think by default, the older ones don't.
local function claude(m)
    local params = { max_tokens = 32000 }
    if not m.sampling then params.temperature = false end
    return {
        name = m[1], model = m[2], server = "https://api.anthropic.com/v1", key = "ANTHROPIC_API_KEY",
        context = m.context or 1000000, parallel = 4, price = { input = m.input, output = m.output },
        params = params, reasoning = false, thinks = m.thinks, tier = m.tier,
    }
end

-- OpenAI ($OPENAI_API_KEY). The GPT-6 models reason, so they get
-- `max_completion_tokens` (with room for reasoning) instead of `max_tokens`,
-- and no `temperature`. OpenAI says Chat Completions, which gauntlet uses,
-- doesn't support function calling for GPT-6 Astra (or "6.1 Sol"), so the
-- agent's tools may fail on those two; plain chat and tool-less tasks work.
-- Prompts over 272K tokens are billed at the long-context rate.
local function openai(m)
    return {
        name = m[1], model = m[1], server = "https://api.openai.com/v1", key = "OPENAI_API_KEY",
        context = 1050000, parallel = 4,
        params = { max_tokens = false, max_completion_tokens = 32768, temperature = false },
        price = { input = m.input, output = m.output, long = { above = 272000, input = m.long[1], output = m.long[2] } },
        reasoning = m.reasoning, tier = m.tier,
    }
end

-- Google ($GEMINI_API_KEY) via the Gemini API's OpenAI-compatible endpoint.
-- Output prices include thinking tokens. Thinking can't be turned off on
-- Gemini 3 and 4.
local function gemini(m)
    return {
        name = m[1], model = m[1], server = "https://generativelanguage.googleapis.com/v1beta/openai",
        key = "GEMINI_API_KEY", context = 1000000, parallel = 4, price = { input = m.input, output = m.output },
        reasoning = { off = false }, tier = m.tier,
    }
end

gauntlet.models = {
    "qwen4-35b-a3b",   -- the local server above stays first, so it's the chat's default (free)
    claude { "sonnet-5", "claude-sonnet-5", input = 2, output = 10 },
    claude { "sonnet-4.6", "claude-sonnet-4-6", input = 3, output = 15, sampling = true, thinks = false },
    claude { "opus-5.5", "claude-opus-5-5", input = 4, output = 20 },
    claude { "opus-5", "claude-opus-5", input = 5, output = 25 },
    claude { "opus-4.8", "claude-opus-4-8", input = 5, output = 25, thinks = false },
    claude { "opus-4.7", "claude-opus-4-7", input = 5, output = 25, thinks = false },
    claude { "opus-4.6", "claude-opus-4-6", input = 5, output = 25, sampling = true, thinks = false },
    claude { "fable-5.1", "claude-fable-5-1", input = 10, output = 50 },
    claude { "fable-5", "claude-fable-5", input = 10, output = 50 },
    claude { "haiku-4.5", "claude-haiku-4-5", input = 1, output = 5, sampling = true, context = 200000, thinks = false, tier = "small" },
    openai { "gpt-6.2-astra", input = 8, output = 40, long = { 16, 60 }, reasoning = { off = false } },
    openai { "gpt-6.2-sol", input = 2, output = 10, long = { 4, 15 }, reasoning = { off = false } },
    openai { "gpt-6.1-terra", input = 1, output = 5, long = { 2, 7.5 } },
    openai { "gpt-6-luna", input = 0.1, output = 0.5, long = { 0.2, 0.75 }, tier = "small" },
    gemini { "gemini-4-carbon", input = 4, output = 20 },
    gemini { "gemini-4-neon", input = 3, output = 15 },
    gemini { "gemini-4-hydrogen", input = 1.5, output = 7.5 },
    -- The two Flash models are on promotional pricing until 2026-12-31; from
    -- 2027-01-01 they cost input = 1.5, output = 7.5.
    gemini { "gemini-3.8-flash", input = 0.75, output = 3.75 },
    gemini { "gemini-3.6-flash", input = 0.75, output = 3.75 },
    gemini { "gemini-3.5-flash-lite", input = 0.3, output = 2.5, tier = "small" },
    gemini { "gemini-3.1-flash-lite", input = 0.25, output = 1.5, tier = "small" },
}

-- Requests run in parallel up to the server's slot count (llama-server -np);
-- set a number to override (1: one at a time).
-- gauntlet.parallel = 4
-- Each conversation is pinned to a llama.cpp slot (id_slot) so its prompt
-- cache is reused; false lets the server pick.
-- gauntlet.slot_pinning = true

-- /config opens this session's overrides (Lua run after this file) in this
-- editor; the file path is appended to the command.
-- gauntlet.editor = "vim"   -- e.g. "nvim", "code --wait"

-- gauntlet.config_dir (read-only) is the absolute directory of this file, for
-- loading files beside it; relative paths in dofile/io.open are relative to
-- the directory gauntlet was started in.

-- /team asks which layout to start: "scrum" (architect, scrummaster, developer,
-- tester, e2e), "pair" (senior designs and reviews, junior codes) or "research"
-- (lead, researchers and checkers search the web and write up what they find
-- in research/). This is the one it starts at.
-- gauntlet.team_layout = "scrum"   -- the default
-- It also asks how many of each role to start, and each one's model; these are the defaults.
-- gauntlet.team_counts = { developer = 2, tester = 1 }
-- gauntlet.team_models = { senior = "opus-5.5", junior = "qwen4-35b-a3b" }
-- How developers, testers and e2e testers use the scrummaster's board (also in that
-- form): "follow" (board tasks + small direct requests), "strict" (board tasks
-- only) or "ignore" (free hand; the board just tracks).
-- gauntlet.team_board = "follow"   -- the default
-- Each member's reasoning level (also in the form): "off", "low" or "high";
-- unset leaves the server's default (a pair's senior gets high, its junior off). Sent to llama.cpp as the chat template's
-- enable_thinking = false (off) or reasoning_effort, to hosted APIs as reasoning_effort.
-- gauntlet.team_reasoning = { architect = "high", e2e = "off" }

-- The chat is a coding agent with built-in read / write / edit / bash tools,
-- confined to the directory gauntlet is launched from. Shift+Tab cycles the mode:
-- manual (asks before every write, edit and command) → auto (never asks) →
-- plan (read-only; drafts a plan). `allow` lists command prefixes that run
-- without asking in manual mode (only plain commands: no ; && | $ etc.).
-- bash runs in a Landlock + seccomp sandbox: it can read anything but write only
-- in the working directory, /tmp and `writable` (e.g. writable = { "~/.cargo" }),
-- and secret-looking environment variables are removed (`keep_env` lists ones to
-- keep). `network` limits outgoing TCP: "all" (default), "web" (80, 443), "none"
-- or { ports }. `limits` caps resources (default { cpu = 3600, file_size =
-- "16G" }; also processes, memory; false turns one off). `reads = "project"`
-- lets it read only the project, writable and system dirs, and toolchains (add
-- more with `readable`). `isolate = true` runs each command in its own
-- namespaces: empty home (toolchains kept), private /tmp and PIDs, and `hide`
-- files (default .env, .env.*) read as empty; with it, `network = "none"` means
-- no network at all and `network = { hosts = { "crates.io" } }` allows only
-- those hosts, through a proxy. `review = true` (with isolate) keeps the agent's
-- changes in an overlay until /apply (/diff shows them). `sandbox = "podman"`
-- (podman = { image }) or `sandbox = "vm"` (vm = { memory, cpus }) run bash in a
-- container or a micro-VM instead. `sandbox = false` runs bash unconfined. Remove this table for a plain chat.
-- /init-sandbox sets these per directory with a form (kept outside the project).
gauntlet.agent = {
    mode  = "manual",
    allow = { "ls", "git status", "git diff", "cargo build", "cargo test" },
}

-- Requests per prompt before the chat pauses (the team's agents follow it too).
gauntlet.chat = { max_turns = 4096 }

-- Chat settings (all optional). `tools` use the task tool format; with a
-- handler the reply continues with its result (up to `max_turns` requests per prompt: 50 with the agent, 8 without),
-- without one the reply stops at the call.
-- gauntlet.chat = {
--     system = "You are concise.", temperature = 0.7, max_turns = 4096,
--     max_tokens = 8192,    -- longest reply, thinking included (unset: n_ctx on a local server, else 4096)
--     auto_compact = 0.8,   -- summarize older messages at 80% of the context window (false: off)
--     reasoning = "low",    -- off, low or high (unset: the server's default); /reasoning switches it
--     tools = {
--         { name = "get_time", description = "Current local time",
--           handler = function() return os.date("%Y-%m-%d %H:%M") end },
--     },
-- }
--
-- System prompts from prompts/ (see prompts/README.md), chosen per prompt: the
-- status line shows the pick (e.g. ◆ agent-default+debugger (rule)), /prompt
-- shows or pins one, and /system <text> still overrides it. `router` decides
-- how they're chosen:
--   "lua"    -- the rules in `pick` only (instant, free; the default without this block)
--   "llm"    -- a model chooses from `catalog` before every prompt
--   "hybrid" -- the rules first; the model when they return nil
--   "dmodel" -- the rules first; when they return nil, a decision model
--               classifies the prompt as a catalog name or "none" (on a
--               llama.cpp server: thinking off, answers forced by a grammar;
--               ~1.2 s on qwen4-35b-a3b, 81/86 right on prompts/routes.tsv)
-- `router_model` is a gauntlet.models name for those requests (default: the
-- chat's model; a small, cheap one is enough). The rule-based pick is redone
-- when the mode changes. Remove this block to use gauntlet.chat.system as is.
local prompt_dir = gauntlet.config_dir .. "/prompts"     -- beside this file
local ok, prompts = pcall(dofile, prompt_dir .. "/init.lua")
if ok then
    prompts.dir = prompt_dir
    gauntlet.prompts = {
        router  = "dmodel",                     -- "lua" | "llm" | "hybrid" | "dmodel"
        -- router_model = "gemini-3.5-flash-lite",
        load    = prompts.load,
        pick    = dofile(prompt_dir .. "/select.lua"),
        default = { "agent-default" },
        adapt   = prompts.adapt,                -- adds prompts for the model (tier, thinking)
        catalog = prompts.catalog(),
    }
end

-- Add tasks below; with the TUI open, saving this file runs them. For
-- examples of every option, see tests/smoke.lua.
--
-- task("hello", { prompt = "Hello!" })
