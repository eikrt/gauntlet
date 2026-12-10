# gauntlet

A terminal chat and test harness for local LLMs, written in Rust and
configured in Lua.

`cargo run` opens a chat with the model (llama.cpp's OpenAI-compatible server,
`qwen4-35b-a3b` UD-Q5_K_XL by default): type a prompt, watch the reply and its
thinking stream in. With `gauntlet.agent` set it's a coding agent that reads,
edits and runs commands in your project, in manual, auto or plan mode. Tasks — prompts or scripted conversations, optionally with
tools backed by Lua handlers, checked against `expect` and logged to JSONL —
are a secondary view (ctrl+t) and the `--plain` / `report` commands.

```sh
# start the model server (llama-server --alias qwen4-35b-a3b --port 8081 ...)
cargo run                      # chat (config: gauntlet.lua in the cwd)
cargo run -- other.lua         # or pass a config path
cargo run -- --continue        # reopen the last chat session in this directory
cargo run -- --plain           # run the config's tasks non-interactively
cargo run -- report            # task × model summary of results/*.jsonl
```

## Chat

Enter sends; alt+enter, shift+enter (in terminals that report it) or ctrl+j
add a line; pasting multi-line text works. ↑/↓ recall earlier prompts. Esc
stops a reply mid-stream, tab switches model, shift+tab the agent mode, ctrl+o shows or hides
thinking, pgup/pgdn scroll, ctrl+u / ctrl+w delete the line / a word, ctrl+c
clears the prompt or quits.

Commands: `/help`, `/clear` (new conversation), `/model [name]`, `/system
[text]` (`/system -` resets it), `/tools`, `/mode`, `/undo`, `/resume`, `/memory`, `/remember`, `/tasks`, `/quit`. Defaults come
from `gauntlet.chat = { system, max_tokens = 4096, temperature = 0.7,
max_turns = 8, tools }`. Chat requests go ahead of queued task runs (after a
run already in progress). Chat isn't written to the results files.

### Sessions

Every conversation is saved as it goes (rewritten atomically after each
change) to `~/.local/share/gauntlet/sessions/<working dir>/<id>.json`
(`$XDG_DATA_HOME` is respected). Sessions are per directory and live outside
the project, so the sandboxed agent can't edit its own history.

- `gauntlet --continue` (`-c`) reopens the most recent session for the
  current directory.
- `/resume` lists this directory's sessions; `/resume N` or `/resume <id>`
  reopens one. New messages continue that session.
- `/clear` starts a new session; the old one stays on disk.

A resumed session brings back the conversation the model sees (prompts,
replies, tool calls and their results) and the transcript built from it.
Thinking text, timing stats, diffs, the agent's `/undo` history and session
approvals ("always allow") aren't saved.

### Project memory

`GAUNTLET.md` in the working directory (or an existing `AGENTS.md`, if there's
no `GAUNTLET.md`) is project memory: its contents are added to the system
prompt of every chat message, for the agent and the plain chat alike. Use it
for conventions, commands and preferences that should outlast a session. It's
re-read for each message, so edits apply immediately (the first 32 KB are
sent).

- `/remember <note>` appends `- <note>` to the file (creating `GAUNTLET.md`).
- `/memory` shows which file is used and what's in it.
- Ask the agent to "remember …" and it edits the file itself (approved like
  any edit in manual mode). Since the whole file is already in its prompt, it
  doesn't need to `read` it first.

Tasks don't use the memory file; their prompts stay exactly as configured.

## Agent

With `gauntlet.agent` set (as in the default `gauntlet.lua`), the chat is a
coding agent confined to the directory you launch gauntlet from (the working
directory, not the config's location; it isn't configurable), with four built-in
tools:

- `read` — a file with line numbers (whole, `offset`/`limit`, or several
  `ranges`), or a directory listing.
- `edit` — replace an exact snippet; it must match once (or `replace_all`).
- `write` — create a file or replace one.
- `bash` — a one-off `bash -c` in that directory (timeout 120 s by default, 600 max),
  output streamed into the transcript.

The file tools can't leave the working directory (symlinks included); `bash`
starts there and can only write there (and in temp dirs), see the sandbox below. The agent must `read` a file
before editing or overwriting it, and a file changed since that read is
refused, so it never edits blind. Edits and writes show a diff; `/undo`
reverts the last one (repeatable; in memory, for this session).

Shift+Tab cycles the mode, shown under the prompt:

| Mode | Behaviour |
|---|---|
| manual | Asks before every write, edit and command: `y` once, `a` always (this kind of edit, or commands starting with the same word) for the session, `n` deny (the model is told and carries on), Esc stops the reply. Commands matching `allow` run without asking. |
| ⏵⏵ auto | Runs everything without asking. Switching to auto while asked approves the pending call. |
| ⏸ plan | Read-only: only `read` is offered (no Lua tools either), and the model is told to reply with a plan. Switch modes to let it carry the plan out. |

`allow` prefixes and `a` only apply to plain commands, not to ones containing
`; & | $ \` ( ) < >` or newlines, so an allowed prefix can't chain on another
command. Esc during a command kills its whole process group.
`/mode [manual|auto|plan]` sets the mode by name.

### Bash sandbox (Landlock)

`bash` runs under [Landlock](https://docs.kernel.org/userspace-api/landlock.html),
the kernel's unprivileged sandboxing (Linux 5.13+, enabled in most distro
kernels). gauntlet re-runs itself as a small helper (`gauntlet __sandbox
--write <dir>… -- bash -c …`) that restricts itself and then starts bash, so
the command and everything it spawns can:

- **read and execute** anything you can,
- **write only** in the working directory, `/tmp` and `$TMPDIR`, `/dev/null`,
  and any `writable` directories you add (symlinks don't help it escape).

```lua
gauntlet.agent = {
    writable = { "~/.cargo" },   -- e.g. so cargo can fetch new crates
    sandbox  = false,            -- opt out: bash runs unconfined, as you
}
```

The welcome line shows the sandbox status. If the kernel has no Landlock, bash
is refused rather than run unconfined (unless `sandbox = false`). Not
restricted: reading files (including secrets in your home directory) and
network access — the sandbox prevents damage, not data from leaving. Manual
mode, where you see every command first, is still the safest.

## Lua chat tools

`gauntlet.chat.tools` takes the same entries as a task's `tools`:

```lua
gauntlet.chat = {
    tools = {
        { name = "calculate", description = "Evaluate an arithmetic expression",
          parameters = { type = "object", properties = { expression = { type = "string" } } },
          handler = function(args)
              local f = load("return " .. args.expression, "expr", "t", {})
              return f and tostring(f()) or "error: invalid expression"
          end },
    },
}
```

When the model calls a tool, the call and its result appear in the transcript
(`⚙ calculate({...})` / `⎿ 26.6`), and the reply continues with the result,
up to `max_turns` requests per prompt. A tool without a handler (or an unknown
one) ends the reply at the call. Handlers run inside gauntlet with full Lua, so
they can read files or run commands: only configure tools you trust. Saving the
config while the app is open updates the tools. Tool calling needs
llama-server's `--jinja`.

## Tasks

`gauntlet.lua` starts with settings only. Add `task(...)` calls and save: with
the app open they run immediately in the background (status in the chat's
bottom line; ctrl+t shows the tasks view). `tests/smoke.lua` exercises every
feature (one task each) and doubles as the example config:

```sh
cargo run -- --plain tests/smoke.lua   # exit code 0 = all passed
cargo run -- report tests/results      # its results live next to it
```

Tasks view keys: `j`/`k` select task, `h`/`l` select run, Tab/Shift-Tab select
model, `J`/`K` (PgDn/PgUp) scroll detail, `r`/Enter re-run selected (on all its
models), `a` run all, `x` cancel selected, `R` reload config, `t` toggle
thinking text, Esc back to chat, `q` quit. All tasks are queued on startup.

The TUI watches the config file: on save, unchanged tasks keep their results
and changed or new tasks re-run (in-flight runs of changed/removed tasks are
cancelled). A config with errors is reported in the header and the previous
one stays active.

Results go to `results/<config>-<UTC time>.jsonl` next to the config (one file
per session; `gauntlet.results = false` disables it). The first line is a
`"type":"session"` header and every other line a self-contained `"type":"run"`
record: task, fingerprint, run number, model/server, the full message
transcript, reply, reasoning, tool calls with results, finish, usage, timings,
checks and verdict. For example, failed runs:

```sh
jq -c 'select(.verdict == "fail") | {task, run, reply, checks}' results/*.jsonl
```

Tool calling needs llama-server started with `--jinja`.

## Comparing models

With `gauntlet.models` set, every task runs on every model (or the subset in
the task's `models`), model by model so a swapping server loads each model
once. The TUI task list gets one status column per model; Tab picks the model
shown in the detail pane. Reloading the config keeps results for unchanged
tasks on unchanged models, so adding a model only runs the new column.
`--plain` ends with a task × model table.

`gauntlet report [--by model|session] [--all] [--md] [PATH...]` builds the same
table from results files (default: `results/`):

- `--by model` (default): one column per model, using each task's latest
  session on that model; `--all` pools every session instead.
- `--by session`: one column per session, for spotting regressions over time.
- `--md`: Markdown table.

Cells show the verdict, passed/total runs and median time and tok/s. A `*` on
a task means its definition (prompt, checks, tools, …) differs between columns,
so those results aren't directly comparable.

`--plain` exits 0 if every task passed on every model, 1 if any failed or
errored, and 2 if the config could not be loaded.

## Layout

- `src/main.rs` — CLI entry; `--plain` mode prints results to stdout.
- `src/config.rs` — embeds Lua 5.4 (vendored via `mlua`) and executes the
  config into a plain `Config` (models, tasks).
- `src/check.rs` — parses `expect` and evaluates replies (built-ins + Lua functions).
- `src/stats.rs` — min/median/max spreads over repeated runs.
- `src/convo.rs` — multi-turn runs: answers tool calls via Lua handlers.
- `src/results.rs` — JSONL results recorder.
- `src/report.rs` — task × model tables; `gauntlet report`.
- `src/client.rs` — streaming (SSE) call to the model's OpenAI-compatible
  `/v1/chat/completions` endpoint.
- `src/tui.rs` — ratatui app: chat and tasks views; a worker thread runs
  queued requests.
- `src/chat.rs` — chat view: conversation, prompt keys, transcript rendering.
- `src/agent.rs` — agent tools (read/write/edit/bash), modes, diffs, undo.
- `src/sandbox.rs` — Landlock helper that confines the agent's bash.
- `src/session.rs` — saving, listing and loading chat sessions.
- `src/memory.rs` — the project memory file (`GAUNTLET.md` / `AGENTS.md`).
- `src/input.rs` — multi-line prompt editor with soft wrapping.
- `tests/smoke.lua` — smoke test / example tasks for every option.
- `gauntlet.lua` — default config: settings only, no tasks. Exposes:
  - `gauntlet.server` / `gauntlet.model` / `gauntlet.models` / `gauntlet.runs` /
    `gauntlet.results` / `gauntlet.chat` / `gauntlet.agent` — settings (defaults pre-filled by Rust)
  - `task(name, { prompt | messages, system?, tools?, max_turns?, max_tokens?,
    temperature?, expect?, runs?, min_pass?, models? })` — register a task;
    the comment at the top of `gauntlet.lua` documents every option