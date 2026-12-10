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
-- the conversation continues up to `max_turns` (default 8) requests. Without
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

-- The chat is a coding agent with built-in read / write / edit / bash tools,
-- confined to the directory gauntlet is launched from. Shift+Tab cycles the mode:
-- manual (asks before every write, edit and command) → auto (never asks) →
-- plan (read-only; drafts a plan). `allow` lists command prefixes that run
-- without asking in manual mode (only plain commands: no ; && | $ etc.).
-- bash runs in a Landlock sandbox: it can read anything but write only in the
-- working directory, /tmp and `writable` (e.g. writable = { "~/.cargo" });
-- `sandbox = false` runs it unconfined. Remove this table for a plain chat.
gauntlet.agent = {
    mode  = "manual",
    allow = { "ls", "git status", "git diff", "cargo build", "cargo test" },
}

-- Chat settings (all optional). `tools` use the task tool format; with a
-- handler the reply continues with its result (up to `max_turns` requests),
-- without one the reply stops at the call.
-- gauntlet.chat = {
--     system = "You are concise.", max_tokens = 4096, temperature = 0.7, max_turns = 8,
--     tools = {
--         { name = "get_time", description = "Current local time",
--           handler = function() return os.date("%Y-%m-%d %H:%M") end },
--     },
-- }

-- Add tasks below; with the TUI open, saving this file runs them. For
-- examples of every option, see tests/smoke.lua.
--
-- task("hello", { prompt = "Hello!" })
