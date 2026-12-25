<p align="center">
  <img src="logo.svg" alt="gauntlet logo" width="220">
</p>

# gauntlet

A terminal chat and test harness for local LLMs, written in Rust and
configured in Lua.

`cargo run` opens a chat with the model (llama.cpp's OpenAI-compatible server,
`qwen4-35b-a3b` UD-Q5_K_XL by default): type a prompt, watch the reply and its
thinking stream in. With `gauntlet.agent` set it's a coding agent that reads,
edits and runs commands in your project, in manual, auto or plan mode. Tasks — prompts or scripted conversations, optionally with
tools backed by Lua handlers, checked against `expect` and logged to JSONL —
are a secondary view (ctrl+t) and the `--plain` / `report` commands.

> [!WARNING]
> **Don't trust the sandbox blindly.** gauntlet runs agent commands under a
> Landlock sandbox, but it's a safety net, not a security boundary you can rely on:
>
> - By default it doesn't restrict **reading**: agents can read everything you
>   can (SSH keys, browser profiles, other projects), and network access is
>   **unrestricted**, so they can send what they read anywhere. Secret-looking
>   environment variables are removed, but secrets in readable files aren't.
> - The stricter settings are opt-in and have limits. `reads = "project"`
>   still leaves the project and temp dirs readable. `isolate = true` empties
>   your home, makes `/tmp` private and hides `.env` files, but the project's
>   other files stay readable, and `/run/user/<uid>` (e.g. the D-Bus socket)
>   is still there. `network` limits connections by port, or with `isolate`
>   by host through a proxy, and an allowed host can still receive whatever
>   the agent sends it. The Podman and VM backends (`sandbox = "podman"` or
>   `"vm"`) see only the project, but still run with your project's files and
>   whatever network you give them, and a VM or container can have bugs too.
> - In **auto** mode and in **`/team`**, agents run commands without asking you.
> - Your config (`gauntlet.lua`, the session config) and its tool handlers run
>   **unsandboxed**, with your privileges. Modules run restricted, but one you
>   approve (`--! needs: exec`, `files`, …) can do what it asked for outside
>   the sandbox, so only approve ones you trust. The agent can write the
>   config file; gauntlet won't reload it by itself then, but check changes
>   before `/reload`.
> - With `sandbox = false` there's no sandbox at all. (On a kernel without
>   Landlock, or on macOS and other non-Linux systems, bash is refused rather
>   than run unsandboxed.) Older kernels
>   enforce fewer restrictions.
> - Models make mistakes and can be steered by text they read (prompt injection
>   from files, web pages or tool output).
>
> For anything you care about, use the strongest backend you can (`sandbox =
> "vm"`, or `"podman"`), or run gauntlet itself in a VM or as a separate user
> with nothing valuable to read. Keep secrets out of reach, prefer manual mode,
> and review changes before you keep them (`review = true`, or git). Use it at your
> own risk; see the [license](LICENSE).

```sh
# start the model server (llama-server --alias qwen4-35b-a3b --port 8081 ...)
cargo run                      # chat (config: ./gauntlet.lua, else ~/.gauntlet/gauntlet.lua)
cargo run -- other.lua         # or pass a config path
cargo run -- --continue        # reopen the last chat session in this directory
cargo run -- --plain           # run the config's tasks non-interactively
cargo run -- report            # task × model summary of results/*.jsonl
```

Without a CONFIG argument, gauntlet uses `./gauntlet.lua`, else
`~/.gauntlet/gauntlet.lua`, so it can be started in any project directory. If
neither exists and you're at a terminal, it offers to create `~/.gauntlet` with
the defaults built into the binary: `gauntlet.lua`, `modules/` (`/team`, `/explore`,
`/wtree`), `prompts/` and `.env.example`. Files that already exist there are
kept. Edit `~/.gauntlet/gauntlet.lua` to set your server and models.

Everything that belongs to the config is found next to it: `modules/`, `.env`
(API keys), `prompts/` (via `gauntlet.config_dir`) and `results/`. What belongs
to the project follows the directory you start in: the agent's root, chat
sessions and `GAUNTLET.md` / `AGENTS.md`.

## Chat

Enter sends; alt+enter, shift+enter (in terminals that report it) or ctrl+j
add a line; pasting multi-line text works. ↑/↓ recall earlier prompts, including
ones from earlier (closed) sessions in the same directory. Esc
stops a reply mid-stream, tab switches model, shift+tab the agent mode, ctrl+o shows or hides
thinking, pgup/pgdn scroll, ctrl+u / ctrl+w delete the line / a word, ctrl+c
clears the prompt, or quits when it's empty. In the other views and popups,
ctrl+c goes back to the chat instead of quitting.

The bottom line shows the model, its server and how full the context is, e.g.
`ctx 12.3k/131k 9%`: tokens in the conversation (prompt + reply of the last
request) against the server's context window (llama.cpp's `/props` `n_ctx`).
It turns yellow at 60% and red at 85%; a resumed session shows `–` until the
next reply.

Commands: `/help`, `/clear` (new conversation), `/model [name]` (no name: a
picker; type to filter, enter picks), `/system
[text]` (`/system -` resets it), `/chat <text>` (sends only the text: no system prompt, memory or tools), `/prompt [name|auto]`, `/tools`, `/mode`, `/reasoning`, `/dir`, `/undo`, `/resume`, `/compact`, `/wtree`, `/explore`, `/memory`, `/remember`, `/tasks`, `/usage`, `/config`, `/init-sandbox`, `/modules`, `/reload`, `/diff`, `/apply`, `/discard`, `/quit`. Defaults come
from `gauntlet.chat = { system, max_tokens, temperature = 0.7,
max_turns, auto_compact = 0.8, reasoning, tools }` (`max_tokens`: the longest reply, thinking included; unset, it's the
server's context size (`n_ctx`) on a local server and 4096 on hosted APIs; `max_turns`: requests per prompt, 50 with the agent, 8 without;
`reasoning`: `"off"`, `"low"` or `"high"`, sent like an agent's `app.spawn { reasoning }`, unset leaves the
server's default). `/reasoning off|low|high|default` switches it for this run (`/reasoning config` goes back to
the config's), and the status line shows it as `∴low` (`∴low n/a` when the model
doesn't support it, so nothing is sent; see `reasoning` under hosted models). Chat requests go ahead of queued task runs (after a
run already in progress). Chat isn't written to the results files.

Each reply ends with a line of its own stats (model, time, time to first token,
tok/s, tokens generated). A prompt that took several requests (tool turns) also
gets a total under its last entry, e.g. `Σ 4 requests · 1.2k tokens · 38.5
tok/s · 1m 12s`: tokens generated, the speed over all generation time, and the
time from the first request to the end of the last, tool runs and approvals
included. It counts up (`…`) while the prompt runs.

Background agents (`/team`, `app.spawn`) compact too: before a request, when
their last reply filled `auto_compact` of their model's window, they summarize
their earlier history on their own model (shown in their transcript) and carry
on. If the server still says the context is exceeded, the agent compacts once
more and retries; if that fails too it stops, keeping its history, and r in the
Team view (or `/team resume <name>`) retries. A failed request stops an agent
the same way instead of dropping its turn.

### Usage dashboard

ctrl+t cycles the views: chat → team (when agents are running) → tasks →
usage → chat. `/usage` opens the dashboard directly. It shows the tokens used
since launch: requests, prompt, output and total tokens and time for the main
chat (and its compactions), each background agent (with its status) plus a
team total, each task, and per model. The context column is the live context
size of the main chat and of each agent. Failed requests show as `+N✗`;
cancelled ones aren't counted. Prompt tokens add up every resent turn, so
they are what a hosted API bills. The cost column uses each model's `price`
(see Hosted models); `–` means no price, and a `+` means part of the total
is unpriced. The default `gauntlet.lua` has December 2026 list prices for
all its hosted models.

### Compaction

`/compact [focus]` asks the model to summarize the older part of the
conversation and replaces it with that summary, keeping the latest exchange
word for word (`focus` adds instructions, e.g. `/compact keep the API
details`). It also happens automatically once the context reaches
`gauntlet.chat.auto_compact` (default `0.8`, i.e. 80% of the window; `false`
turns it off):

- before sending your next prompt, and
- between the turns of a long agent run, which then carries on with the
  summary plus its current tool turn. This keeps big tasks from running into
  the context limit.

The summary shows in the transcript as a `compact` step (Esc cancels it,
leaving the conversation as it was). The transcript above stays visible, but
the model only sees the summary from then on, and so does a resumed session.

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

### Session config (`/config`)

`/config` opens this session's config overrides in `gauntlet.editor`
(default `"vim"`; e.g. `gauntlet.editor = "code --wait"`), with the TUI
suspended. The file is Lua that runs right after `gauntlet.lua`, so anything
it sets in `gauntlet` overrides the config for this session only:

```lua
gauntlet.chat = gauntlet.chat or {}
gauntlet.chat.temperature = 0.2
gauntlet.chat.system = "Answer in Finnish."
gauntlet.team_models = { architect = "opus-5", developer = "sonnet-5" }
```

A new file starts as a template listing the current values, commented out.
Saving and quitting the editor applies it (like a config reload), and editing
the file elsewhere is picked up too. If it has an error, the message names the
line and the previous settings stay. It can't define tasks. It's saved next to
the session as `<id>.lua`, outside the project, so the sandboxed agent can't
change it. `/resume` brings a session's overrides back, and `/clear` starts a
new session without them.

### Automatic system prompts

`gauntlet.prompts` picks a system prompt from `prompts/` for each prompt you
send and keeps it through that reply's tool calls. The status line shows the
pick and how it was made, e.g. `◆ agent-default+debugger (rule)`. The default
`gauntlet.lua` turns it on:

```lua
local prompts = dofile("prompts/init.lua")
gauntlet.prompts = {
    router  = "dmodel",           -- "lua" | "llm" | "hybrid" | "dmodel"| "llm" | "hybrid"
    -- router_model = "gemini-3.5-flash-lite",
    load    = prompts.load,       -- name -> text
    pick    = dofile("prompts/select.lua"),   -- function(ctx) -> { names } | nil
    default = { "agent-default" },
    catalog = prompts.catalog(),  -- { { name, when } } for the model router
}
```

- **`router = "lua"`** runs only the `pick` rules. It's instant and free.
- **`router = "llm"`** asks a model to choose from `catalog` before every prompt. That's one extra request per prompt, on `router_model` or the chat's model. A local thinking model can take 10–20 s for it.
- **`router = "hybrid"`** runs the rules first and asks the model only when they return nil.
- **`router = "dmodel"`**, the default, also runs the rules first. When they return nil, a decision model classifies the prompt as one catalog name or "none". On a llama.cpp server the request turns thinking off and uses a grammar that allows only those answers. It takes about 1.2 s on qwen4-35b-a3b. A "none" answer falls back to the rules' default for the mode, such as `pair-programmer` in manual mode.

On the 86 labelled prompts in `prompts/routes.tsv`, measured on qwen4-35b-a3b on 2026-12-11:

| Router | Right | Time per decision |
|---|---|---|
| Rules alone | 35% | under 1 ms |
| Model, unconstrained, thinking off | 65% | about 1.4 s |
| `dmodel` | 94% | about 1.2 s |

The same person wrote the labels and the catalog descriptions, so expect somewhat less on real prompts.

`pick(ctx)` gets the prompt `text`, `mode`, `model`, `tier`, `thinking`, `reasoning`, `local_model`,
`context_size`, `turn`, the `previous` pick, `can_route` (a nil would go to
the router) and `routed` (the router's choice, to combine with a base prompt).
The default rules in `prompts/select.lua` pick `debugger` for failures,
`reviewer` for reviews, `explorer` for a tour of the code (`/explore`),
`planner` or `codebase-guide` in plan mode, and so on.
Changing the mode re-runs the rules for the current prompt.

`/prompt` shows the pick, `/prompt reviewer+concise` pins a combination, and
`/prompt auto` goes back to automatic. `/system <text>` overrides all of it.
`adapt(ctx)` (optional) returns prompts to add for the model. It runs for every
request of the chat and of background agents (`/team`), with `model`, `tier`,
`thinking`, `reasoning`, `mode` and `background`. The shipped one gives agents
on a small-tier model `agent-small-model`, and adds `no-thinking` when the model
doesn't think at the current level; plan mode gets neither. `/prompt` shows what was added.
It isn't used with `/system` or `gauntlet.chat.system`.

Without `gauntlet.prompts`, `gauntlet.chat.system` is used as is. Router
requests appear as "prompt router" in `/usage`.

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
directory, not the config's location; it isn't configurable), with five built-in
tools:

- `read` — a file with line numbers (whole, `offset`/`limit`, or several
  `ranges`), or a directory listing.
- `edit` — replace an exact snippet; it must match once (or `replace_all`).
- `write` — create a file or replace one.
- `bash` — a one-off `bash -c` in that directory (timeout 120 s by default, 600 max),
  output streamed into the transcript. When `rg` (ripgrep) is on `PATH`, the system prompt
  and the tool description tell the agent to search with it instead of `grep`
  or `find` (it skips .gitignored files and is much faster).
- `ask_user` — 1–4 multiple-choice questions (2–4 options each, optionally
  multi-select, always with a free-text "Other"), shown in a panel over the
  prompt box: ↑/↓ and enter (or 1–9) pick, space toggles a multi-select
  option, ←/→ switch questions, typing on "Other" writes your own answer,
  and with several questions a Submit tab reviews them. Esc dismisses the
  questions (the model is told to go on with its best guess) and ctrl+c stops
  the reply. It's a question, not a permission, so it's asked in every mode,
  plan mode included. Background agents don't get it.

The file tools can't leave the working directory (symlinks included); `bash`
starts there and can only write there (and in temp dirs), see the sandbox below. The agent must `read` a file
before editing or overwriting it, and a file changed since that read is
refused, so it never edits blind. Edits and writes show a diff; `/undo`
reverts the last one (repeatable; in memory, for this session).

`/dir <path>` moves the agent to another directory without restarting (`/dir`
shows the current one, `/dir -` goes back to the launch directory). The sandbox
follows: bash can then write there instead. The project memory file is read
from the new directory; the conversation and its saved session stay where they
are.

`/dir [user@]host:/path` works on another machine over ssh (a relative path
starts at the remote home directory; `~/.ssh/config` aliases work). `read`,
`write`, `edit` and `bash` then all run on that host, one ssh command per call
over a shared connection. If ssh needs something typed (a password, a key
passphrase, a one-time code, or a new host key accepted), gauntlet steps aside
once so ssh can ask in the terminal, then keeps that connection open for the
rest of the run; it is closed when gauntlet exits. If it drops, `/dir` the
host again to log back in.
**Nothing is sandboxed there**: gauntlet's sandboxes confine local commands, so
remote commands run with the ssh user's full rights, paths are only kept under
the remote directory lexically (symlinks there aren't checked), and the review
overlay doesn't apply. Manual mode still asks before every edit and command.

Shift+Tab cycles the mode, shown under the prompt:

| Mode | Behaviour |
|---|---|
| manual | Asks before every write, edit and command: `y` once, `a` always (this kind of edit, or commands starting with the same word) for the session, `n` deny (the model is told and carries on), Esc stops the reply. Commands matching `allow` run without asking. |
| ⏵⏵ auto | Runs everything without asking. Switching to auto while asked approves the pending call. |
| ⏸ plan | Read-only: only `read` and `ask_user` are offered (no Lua tools either), and the model is told to reply with a plan. Switch modes to let it carry the plan out. |

`allow` prefixes and `a` only apply to plain commands, not to ones containing
`; & | $ \` ( ) < >` or newlines, so an allowed prefix can't chain on another
command. Esc during a command kills its whole process group.
`/mode [manual|auto|plan]` sets the mode by name.

### Modules (`modules/`)

Slash commands can be written in Lua. Every `modules/*.lua` next to the config
file is loaded after the config (and reloaded with it); `gauntlet.modules =
false` turns them off, `gauntlet.modules = { "wtree" }` picks some. A module
(or the config itself) registers commands:

```lua
gauntlet.command("hello", {
    usage = "/hello <name>",
    description = "say hello",
    run = function(arg, app)
        local r = gauntlet.exec({ "date", "+%H:%M" })   -- { ok, code, stdout, stderr }
        app.info("hello " .. arg .. ", it's " .. r.stdout)
    end,
})
```

`app` describes the app (`app.cwd`, `app.root` (the agent's root, nil without
the agent), `app.agent`, `app.busy`, `app.model`, `app.mode`, `app.data_dir` (the
per-directory data folder, outside the project), `app.agents` (`{ name, status }`
each)) and acts on it.
Actions take effect, in order, when `run` returns:

| | |
|---|---|
| `app.info(text)` | a line in the transcript |
| `app.send(prompt)` | send a prompt as if typed |
| `app.clear()` | start a fresh conversation |
| `app.set_root(path, { writable = {...} })` | point the agent (file tools and bash sandbox) at another directory; `nil` restores it |
| `app.badge(text)` | a label in the status line; `nil` removes it |
| `app.spawn(name, { prompt?, system, tools, mode, model?, reasoning?, max_turns })` | start a background agent (see below); `model` is a `gauntlet.models` name, otherwise it follows the chat's model; `reasoning` is `"off"`, `"low"` or `"high"` (unset or `"default"`: the server's own; llama.cpp gets `chat_template_kwargs.enable_thinking = false` for off, else `chat_template_kwargs.reasoning_effort`; a hosted API gets `reasoning_effort`, with off as `"none"`); `max_turns` defaults to `gauntlet.chat.max_turns` |
| `app.set_model(name \| nil, model \| nil)` | put one agent (nil: all) on a model (nil: the chat's again) |
| `app.models` | the `gauntlet.models` names; `app.agents[i].model` is each agent's |
| `app.stop(name)` / `app.dismiss()` | stop one (or, with `nil`, all) background agents / stop and remove them all |
| `app.resume(name)` | resume one background agent (stopped, or paused at `max_turns`), or with `nil` every stopped one (like r in the Team view) |
| `app.form { title, fields = { { name, label?, value?, min?, max?, hint? } or { name, choices = { … }, value?, label?, hint? } or { name, text = "…", label?, hint? } }, submit = function(values) }` | show a popup of number, choice and text fields (←→ change, typing searches a choice field's options or edits a text field, ctrl+u clears it); enter calls `submit` with `{ name = value, … }` (a number, the chosen string, or the text), esc cancels; a field with `when = { <choice field> = <option> }` is shown and submitted only while that option is chosen |

`app.spawn` also takes `max_tokens` (the longest reply, thinking included;
default `gauntlet.chat.max_tokens` or, unset, the model's default as for the chat) and a directory of its own: `root`, with
`writable = {...}`, `env = { NAME = "value" }` and `reads = "project"` (the agent
can read only there, plus system directories and toolchains). Without `root` an
agent works where the chat does. `app.agents[i]` also has `usage` (`requests`,
`failed`, `prompt`, `completion`, `cost`, `unpriced`, since it was spawned), `error`
(why its last request failed), `cut` (its last reply hit the token limit)
and `silent` (its last reply had neither text nor tool calls).

| | |
|---|---|
| `app.bash(command, { root, writable?, env?, reads?, timeout?, done = function(result) })` | run a command in the agent's sandbox without blocking; `done` gets `"exit code N"` and the output. `timeout` in seconds, default 120 |
| `app.every(seconds, function(app) … end)` | call a function every few seconds with a fresh `app`, until it returns `false`; it outlives config reloads |
| `app.save_agent(name, path)` | write an agent's conversation to a file as JSON |

`root` and `app.bash` need `--! needs: workspace`, `app.save_agent` needs `files`.

Usable anywhere, including tool handlers: `gauntlet.wake(name, text)` gives a
background agent a message (it starts working if idle, otherwise it gets it
at its next turn), `gauntlet.post(text)` shows a line in the chat,
`gauntlet.board({ { title, items = { "line\nmore lines" } }, ... })` shows a
board of columns at the top of the Team view (`nil` hides it),
`gauntlet.progress(done, total, unit?, { started?, finished? }?)` shows a
progress bar under the Team view's agent list (a green check once `done`
reaches `total`; `nil` hides it), with the elapsed time above it when
`started` (an `os.time()`) is given, frozen at `finished` (/team's clock runs
from the team's start until every story point is done), and
`gauntlet.json.encode/decode` convert between Lua values and JSON.

**Background agents** (`app.spawn`) each have their own conversation, the
built-in read/write/edit/bash tools (not `ask_user`) in the agent's working directory (same
Landlock sandbox), plus the Lua `tools` you give them (same format as chat
tools; handlers can close over per-agent state). Without a `prompt` an agent
starts idle and its first `gauntlet.wake` starts it. They never ask for approval
(`mode = "auto"`, the default) or only read (`mode = "plan"`). Their requests
queue behind the chat's. When there are any, ctrl+t opens the Team view: the
agents with their status and model, and the selected one's live transcript
(j/k select, `/` or m picks its model, e cycles its reasoning level, b shows or hides the board,
pgup/pgdn scroll, x stops it, r resumes a stopped or paused one with its
queued mail or a "continue" nudge, esc back). While an agent waits for its
request, the status says what it waits for: `queued Ns` (no free slot yet),
`reading prompt Ns` (the server hasn't sent a token yet) or `no output for Ns`
(the reply stopped coming for 15 s; red after two minutes). An agent whose
reply was cut off at the token limit without a tool call is told to continue
and to write large files in pieces, at most twice in a row; then it idles with
a note. A tool call cut off by the limit is dropped, so the reply counts as cut
off instead of running half a call.

`gauntlet.exec(argv, { cwd = dir })` runs a program and waits for it. Module
code runs in the app itself, unsandboxed, like the config: only add modules
you trust. Errors in a module stop the config from loading (and are shown on
reload); a module can't take a built-in command's name. `/help` and the `/`
hints list module commands.

**Permissions.** Modules run in a restricted Lua: the safe parts of the
standard library and gauntlet's API, but no `io`, `os.execute`/`remove`/
`rename`/`getenv`, `require` or `debug`, and `load` only for text in the same
restricted environment. A module that needs more says so in a header line:

```lua
--! needs: files, exec
```

`files` gives `io` and `os.remove`/`rename`/`tmpname`, `exec` gives
`gauntlet.exec`, `env` gives `os.getenv`, and `workspace` gives `app.set_root`.
A module that needs anything only runs after you approve it. Until then its
commands are placeholders that ask ("allow team.lua? it wants: files, exec").
The approval is pinned to the module's exact content, so any change asks
again. Approvals are kept in gauntlet's data folder
(`~/.local/share/gauntlet/module-approvals.json`), where the sandboxed agent
can't write. `/modules` lists the modules, what they need and whether they run.
The shipped `/team` and `/wtree` ask once. `gauntlet.lua` and the session
config are yours, and stay fully trusted.

The agent can write the project, and the config usually lives there. So when
`gauntlet.lua` or `modules/` change somewhere the agent could have written,
gauntlet doesn't reload on its own: it tells you, and `/reload` (or R in the
tasks view) applies the change once you've checked it.

### Teams (`/team`, a module)

`modules/team.lua` spawns one agent per step of a plan; the agents coordinate
by "mini email". Type the plan with one step per line (alt+enter between
lines); `name: task` names an agent, otherwise they're `step1`, `step2`, …:

```
/team parser: Write the expression parser in src/parse.rs
tests: Write tests for the parser once parser mails you
docs: Document the syntax in README.md
```

Each agent gets the whole plan, its own step, its teammates' names and two
tools: `send_message(to, subject, body)` (to a teammate, `all`, or `user`, which
is you) and `read_inbox()`. Mail wakes the recipient with the message, even
when it's idle, so an agent whose step depends on another just waits for its
email. Mail to `user` shows up in your chat. The status line shows `team 2⚙ 1●`
(working / idle); ctrl+t shows them working.

- `/team scrum [goal]`, `/team pair [goal]` and `/team research [question]` start a
  ready-made team for one goal. All open the same form: ←/→ on `layout` switches between them. A bare
  `/team` (when no team is running) or `/team default [goal]` opens it at
  `gauntlet.team_layout` (else `scrum`).
- **The scrum layout:** `architect` (works out the design and mails
  it), `scrummaster` (turns the design into tasks on the board and keeps it
  current), `developer` (implements its tasks, fixes reported bugs), `tester`
  (writes and runs automated tests) and `e2e` (uses the result by hand,
  e.g. runs the CLI or drives a TUI in tmux).
- **The pair layout:** `senior` works out the architecture, splits the work into
  small steps and emails them to `junior` one at a time; `junior` writes the
  code, runs the step's check and reports back; `senior` reads the result, runs
  the check itself and sends the next step or a correction. Senior never edits
  files. The idea is to pay for thinking once: give senior a strong model and
  junior a small or fast one. Unless `gauntlet.team_reasoning` says otherwise,
  senior starts at reasoning `high` and junior at `off`. There's no task board. Up
  to 4 juniors can work on separate files, but one is the usual pair.
- **The research layout:** `lead` splits the question into sub-questions in
  `research/QUESTION.md` and gives each to a `researcher` (1 to 6). Researchers
  search the web, save the pages they read as text under `research/sources/`, and
  write `research/notes/<topic>.md`: a short answer, findings with `[n]`
  citations, conflicts and gaps, and the sources. `checker`s (0 to 2) open the cited
  pages and mark each claim supported, not supported or unclear in
  `research/checks/<topic>.md`. When everything is in, lead writes
  `research/REPORT.md` and mails you the answer. The files hold the substance:
  every file has one writer, and an email only says which file changed. Web access
  is `research/web.sh` (`search <query>`, `fetch <url>`, `show <file> <line>`,
  using curl and DuckDuckGo's lite page), which the module writes into the project
  when the team starts. It runs through bash, so the sandbox's network rules
  apply: `gauntlet.agent.network = "none"` leaves the team offline, and with
  `{ hosts = … }` add `lite.duckduckgo.com` and the sites they need. Lead starts
  at reasoning `high`. The roles' instructions are `prompts/team/research-lead.md`,
  `researcher.md` and `research-checker.md` next to the config, read each time a
  team starts, so you can edit them without reloading.
- Without a goal, `architect` (or `senior`, or `lead`) asks you for it by mail; answer with
  `/team say architect <goal>`. Layouts live in the `LAYOUTS` table in
  `modules/team.lua`.
- **How many of each:** under the layout, the form has one count per
  role (↑↓ pick a role, ←→ or -/+ or digits change it, enter goes on, esc
  cancels). Up to 8 developers, testers and e2e testers, one architect, and zero
  or one scrummaster (zero means no board). A role with several members
  becomes `developer-1`, `developer-2`, …; mail to `developer` (or
  `/team say developer …`) reaches all of them, and the scrummaster splits
  their tasks so they don't edit the same files. With a role at zero, whoever
  waited for it waits for what it would have waited for (no scrummaster: the
  developers start on the architect's mail). `gauntlet.team_counts = {
  developer = 3 }` sets the form's defaults.
- **Board mode:** the same form has a `board` choice for how developers,
  testers and e2e testers treat the scrummaster's board (default
  `gauntlet.team_board`, else `follow`):
  - `follow` (the default): work only on their own board tasks, plus small direct requests
    (a bug report on their task), which they tell the scrummaster about. With
    no task assigned they say so and stop, instead of spending tokens
    exploring or coding "just in case".
  - `strict`: board tasks only. A teammate's request to do
    something else gets a reply to take it to the scrummaster, and bug
    reports go to the scrummaster, which turns every piece of work into a
    task. Messages from you still override this.
  - `ignore`: the board only tracks; they work on their part as they see fit.

  The mode shows in `/team board`. Hand-written plans and teams without a
  scrummaster don't use it.
- **Which model and reasoning for each:** after the counts, a second form
  lists every member (`developer-1`, `developer-2`, …) with its model ("chat's
  model" or any of `gauntlet.models`) and, below it, its reasoning level
  (`default`, the server's own, or off, low, high). ←/→ cycle through
  them, typing part of a name jumps to it (`son` → a Sonnet), and enter starts
  the team. Defaults come from `gauntlet.team_models` and
  `gauntlet.team_reasoning` (per role, e.g. `{ architect = "high", e2e =
  "off" }`). With only one model configured, the form asks only for the
  reasoning levels. The Team view shows a level next to the agent's model
  (`n/a` if that model doesn't support it). To change it while the team runs,
  select the agent there and press e: default → off → low → high, skipping
  levels its model doesn't support. It applies from the agent's next request.
- **Task board:** a team with a `scrummaster` step has a board of tasks in
  TODO, INPROGRESS, BLOCKED and DONE (`board.json` next to the mailbox).
  Everyone can `read_board()`, but only the scrummaster changes it
  (`board_add`, `board_move`). The others' `board_move` only emails it the
  change (`#3 → DONE: …`), so their updates can't overwrite each other; it
  confirms, and tells whoever a finished task unblocks. When all
  tasks are DONE (or one needs a human), it mails you the board.
  Members can't just claim work: DONE is refused unless the member changed
  a file or ran a command successfully since its last DONE, and so is an
  email saying one of its unfinished tasks is done. The DONE email carries
  both counts. After five refusals in a row you get a notice in the chat.
  Each task has story points, the scrummaster's estimate of how much time
  it takes (1, 2, 3, 5, 8, 13; `board_move` can re-estimate).
  The Team view (ctrl+t) shows it above the transcript as four columns,
  updated on every change (b cycles compact → full height, replacing the
  transcript → hidden), and the story points done / total as
  a progress bar at the bottom of the agent list, which turns into a green
  "✔ all N story points done" when every task is DONE (silently: no bell or
  notification). `/team board` shows it in the chat;
  `/team clear` archives it with the
  mailbox.
- While a team is running, `/team` lists the agents, the latest mail and the
  board counts; `/team mail [name]` shows the mailbox.
- `/team say <name|all> <text>` emails agents from you.
- Models: agents use the chat's model unless given their own. Write a step as
  `name@model: task` (a `gauntlet.models` name, e.g. `review@opus-5: Review
  it`), set `gauntlet.team_models = { architect = "opus-5", scrummaster =
  "haiku-4.5", developer = "sonnet-5", tester = "haiku-4.5" }` in the config
  for the ready-made layouts (`senior` and `junior` for the pair), or
  switch while they run: in the Team view (ctrl+t), select the agent and press
  `/` (or m) for a model picker, or use `/team model <name|all> <model>`
  (`chat` goes back to following the chat's model). A switch applies from
  the agent's next request. An unknown model stops the team before anyone is
  spawned. `/team`, the Team view and the usage dashboard show who runs on
  what.
- `/team stop [name]` stops one agent or all; `/team resume [name]` resumes
  one (stopped or paused) or all stopped ones, like r in the Team view;
  `/team clear` stops and removes them and archives the mailbox.

The mailbox is a JSON-lines file in gauntlet's per-directory data folder
(next to the saved sessions), outside the project, so the sandboxed agents
can't edit it. Team agents don't ask for approval (Landlock still confines
them), and only read when the chat is in plan mode. They share the model
server: they run in parallel up to its slot count (see "Parallel requests").

### Worktrees (`/wtree`, a module)

`modules/wtree.lua` runs a prompt on its own git branch in its own checkout,
so the main checkout stays untouched until you decide to keep the result:

1. `/wtree <prompt>` creates a worktree from the current HEAD at
   `.gauntlet/worktrees/<name>` on branch `gauntlet/<name>` (`/.gauntlet/` is
   added to `.git/info/exclude`, so it never shows up as changes).
2. The chat switches to it with a fresh conversation and runs the prompt. The
   agent's file tools and bash work only in the worktree (bash may also write
   the repository's `.git`, so it can commit). The status line shows `⎇ name`.
3. `/wtree merge` commits anything left uncommitted (the prompt is the commit
   message), merges the branch into the branch checked out in the main
   directory (`--no-ff`), removes the worktree and branch, and returns to the
   main checkout. If the merge conflicts, it's aborted (nothing changes) and
   the worktree is kept.

Also: `/wtree` lists worktrees with their commits and uncommitted changes,
`/wtree leave` returns to the main checkout without merging, `/wtree enter
<name>` goes back into one, and `/wtree drop [name]` deletes one, branch and
all. Needs the agent and a git repository with at least one commit.

### Codebase tour (`/explore`, a module)

`modules/explore.lua` asks the agent for a tour of the project it runs in:
`/explore` covers the whole thing, `/explore <path|topic>` one directory, file
or subsystem. It sends "Give me a tour of this codebase…", which the default
rules (`prompts/select.lua`) answer with the `explorer` prompt: layout, the
runtime flow as `path:line`, key pieces, build and test commands, where to
start reading, and three follow-up questions. It doesn't change the mode; in
plan mode the agent explores with `read` only. Ask follow-ups in the same chat.

### Benchmarks (`/benchmark`, a module)

`modules/benchmark.lua` has agents build the same thing alone, as a team and on
different models, then checks and compares what they made. Nothing runs until
you start it:

- **`/benchmark`** lists the benchmarks; `pacman` (a Pac-Man TUI in Rust, from an
  empty directory) is the first.
- **`/benchmark pacman`** opens a form: which variants to run, how often, and the
  limits per run (minutes and dollars). Variants are one agent (`solo-`),
  the scrum team (`team-`) or the senior and junior pair (`pair-`). Local variants start as "run", variants
  that cost money as "skip"; ones with a model you don't have aren't offered.
- **`/benchmark pacman solo-35b team-35b`** runs those right away.
- **`/benchmark status`**, **`stop`**, **`report [name]`**. The report has one row per
  variant: score, time, tokens, cost, lines of code and the checks it missed.

Runs go one after another, each in a new directory under
`~/.gauntlet/benchmark/runs/<name>/` (`gauntlet.benchmark_dir` moves
`~/.gauntlet/benchmark`) with the project, `result.json`, the agents'
conversations, the check's logs and the team's mail; `results.jsonl` collects the
results. You can watch in the Team view (ctrl+t). A run ends when every agent is
idle or a limit is reached. An agent whose reply was cut off at the token limit,
or came back empty, is told to go on, up to five times a run (`nudges` in the
result). A failed request is retried three times, over about four minutes; if the
server is still failing, the run is marked invalid and left out of the medians.

The agents work without approvals in your sandbox settings, and can read only
their own run's project, system directories and toolchains, so they can't copy an
earlier run. The check runs in the same sandbox. Playing a result yourself doesn't.
Podman and VM sandboxes aren't supported, and the cost limit can be overshot by
the requests in flight.

A benchmark is `benchmark/<name>.lua` next to `gauntlet.lua`: the prompt, limits,
variants and what each check is worth, as plain data (it can't call functions),
plus a bash script that prints `@key=1` for every check that passes.
`benchmark/pacman.lua` describes the format. The score says whether the result
works, not whether it's fun or well written: play it, read it.

### Parallel requests

gauntlet sends as many requests at once as the model server has slots (for
llama-server, `-np` / `--parallel`, read from its `/props`; the status line
shows e.g. `2/4 slots`). Team agents, your chat and its compaction share them;
your chat's requests still go first. `gauntlet.parallel = N` overrides the
limit (for every server); `1` restores one-at-a-time.

Benchmark tasks still run one at a time among themselves, so their timings
stay comparable, but a team or chat running beside them shares the server and
slows them: for clean numbers, run tasks alone (or with `--plain`).

Parallel requests pay off when replies are long: generation is limited by
memory bandwidth, and llama.cpp serves 4 streams together much faster than
one after another (measured on qwen4-35b-a3b: about 51 tok/s total vs 17).
Reading prompts is compute-bound and doesn't speed up, so for many short
agent turns (mostly prompt processing) the total time stays about the same;
the gain there is that agents and your chat no longer wait in one line.

**Slot pinning.** Each conversation (your chat, each team agent, compaction,
the tasks) is sent back to the llama.cpp slot it used last (`id_slot`), when
that slot is free. A slot's prompt cache still holds the conversation so far,
so only the new part is read; reading prompts is the slow part on local
hardware (measured: a 2.2k-token prompt took 9 s fresh, 0.6 s on the same
slot again). When its slot is busy, a request takes another free one instead
of waiting. llama.cpp already prefers the slot whose cache matches best, so
with no more conversations than slots the difference is small (team runs
measured about the same with and without); pinning guarantees it when
conversations outnumber slots or share long identical prompt openings (team
agents share their instructions and plan). It's used only when the server
reports its slot count (llama.cpp); `gauntlet.slot_pinning = false` turns it
off.

### Bash sandbox (Landlock + seccomp)

See the [warning at the top](#gauntlet): the sandbox narrows what a command can
*change*, and optionally where it can *connect*, but not what it can *read*, so
it doesn't make running an agent safe on its own.

`bash` runs through a small helper (`gauntlet __sandbox --write <dir>… [--net …]
[--limit …] -- bash -c …`): gauntlet re-runs itself, the helper restricts
itself, then starts bash, so the command and everything it spawns:

- **can read and execute** anything you can, or, with `reads = "project"`, only
  the project, the writable paths, system directories (`/usr`, `/etc`, `/nix`,
  `/proc`, …) and the toolchain parts of your home directory (`~/.rustup`,
  `~/.cargo/bin` and its registry, `~/.gitconfig`, npm's cache, …, but not
  credential files like `~/.cargo/credentials.toml` or `~/.npmrc`), plus your
  `readable` paths. `~/.ssh`, browser profiles, other projects and the rest of
  `~/.config` become unreadable. Other processes' environments
  (`/proc/<pid>/environ`) are hidden in either mode;
- **can write only** in the working directory, `/tmp` and `$TMPDIR`,
  `/dev/null`, the pty devices `/dev/ptmx` and `/dev/pts` (so tmux and other
  programs that need a terminal work), and any `writable` directories you add
  (symlinks don't help it escape) —
  [Landlock](https://docs.kernel.org/userspace-api/landlock.html), Linux 5.13+;
- **can connect** over TCP only to the ports you allow, if you set `network`
  (Landlock ABI 4, Linux 6.7+). Landlock can't tell hosts apart, so the ports
  apply to localhost too; UDP (e.g. DNS) isn't affected;
- **can't signal or reach (via abstract unix sockets) processes outside the
  sandbox** (Landlock ABI 6, Linux 6.12+; skipped on older kernels);
- **can't use system calls a coding agent has no use for** (seccomp): mounting,
  loading kernel modules, keyrings, BPF, perf, kexec, swap, reboot,
  `open_by_handle_at`, `userfaultfd`, and the `TIOCSTI`/`TIOCLINUX` ioctls that
  type into a terminal. So the pty access lets a command print on your other
  terminals, but not type into them. These fail with "Operation not
  permitted";
- **runs with resource limits:** by default 1 hour of CPU time per process,
  16 GiB per file written, no core dumps;
- **doesn't see your secrets in its environment:** variables that look like
  credentials are removed before it starts. That covers names containing
  `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `CREDENTIALS`, `AUTH`, … (e.g.
  `OPENAI_API_KEY`, `GITHUB_TOKEN`, `AWS_SECRET_ACCESS_KEY`), plus
  `SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `XAUTHORITY` and
  `DBUS_SESSION_BUS_ADDRESS`. Keys gauntlet reads from `.env` never enter
  its environment in the first place.
- **with `isolate = true`, runs in its own namespaces** (unprivileged user
  namespaces; set up by the helper before Landlock):
  - your **home directory is empty** apart from the project, writable dirs,
    the toolchain dirs (as for `reads = "project"`) and `readable` paths, so
    `~/.ssh`, browser profiles and other projects aren't even there;
  - **`/tmp` is private** and starts empty for every command (`TMPDIR` points
    at it), so other programs' temp files are invisible and nothing in `/tmp`
    survives to the next command;
  - **secret files in the project read as empty:** `hide` patterns (default
    `.env` and `.env.*`; never `*.example`, `*.sample`, `*.template`) get
    `/dev/null` mounted over them, and the agent's read/write/edit tools
    refuse them too. Writes through bash go nowhere; the real file is
    untouched;
  - **other processes are invisible:** the command is PID 1 of its own PID
    namespace, with its own `/proc`;
  - `network = "none"` puts it in an **empty network namespace** (no TCP,
    UDP or DNS), and `network = { hosts = { "crates.io", "*.github.com" } }`
    routes HTTP(S) through a **proxy in gauntlet that only allows those
    hosts** (`*.x` means subdomains of x, not x itself; ports 443 and 80).
    `HTTPS_PROXY`/`HTTP_PROXY` are set, so curl, git, cargo, npm and pip use
    it; other hosts get a 403 explaining why, and ssh or raw TCP don't work.

```lua
gauntlet.agent = {
    writable = { "~/.cargo" },     -- e.g. so cargo can fetch new crates
    network  = "web",              -- "all" (default), "web" (80, 443), "none", or { 443, 5432 }
    reads    = "project",          -- "all" (default) or "project": see above
    readable = { "~/.config/mytool" }, -- extra paths to read with reads = "project"
    limits   = { cpu = 600, file_size = "1G", processes = 4096, memory = "8G" },  -- false turns one off
    keep_env = { "NPM_TOKEN" },    -- secret-looking variables to pass through anyway
    isolate  = true,               -- namespaces: empty home, private /tmp and PIDs, hidden .env files
    hide     = { ".env", ".env.*", "*.pem" },  -- with isolate: files that read as empty (default .env, .env.*)
    -- network = { hosts = { "crates.io", "*.crates.io", "github.com" } },  -- with isolate: a host allowlist
    sandbox  = false,              -- opt out: bash runs unconfined, as you
}
```

With `reads = "project"`, `/tmp` and `$TMPDIR` stay readable (they're writable),
including other programs' temp files. A tool that needs a config file in your
home directory fails with "Permission denied" until you add it to `readable`.

`processes` (RLIMIT_NPROC) counts all your processes and threads, not just the
agent's, and `memory` (address space) breaks programs that reserve large
virtual ranges (Go, the JVM), so both are off unless you set them.

The welcome line shows the sandbox status. If the kernel has no Landlock, lacks
the network rules you asked for, or doesn't allow unprivileged user namespaces
(`isolate`; some distributions turn them off, e.g. Ubuntu via AppArmor), bash is
refused rather than run with less protection than configured (unless `sandbox =
false`). Not restricted: reading files (unless you set `reads = "project"` or
`isolate`), UDP, and TCP (unless you set `network`). Manual mode, where you see every command first, is still
the safest.

### Setting up the sandbox (`/init-sandbox`)

`/init-sandbox` opens a form with the sandbox settings below, starting from the
current ones: the backend (its hint shows which ones work on this machine),
`isolate` and `review`, `reads`, `network` (with the ports or hosts), and
`writable`, `hide`, `keep_env` and `limits` as text (comma-separated lists;
`off` turns a limit off). Enter saves them for **this directory**, as
`sandbox.lua` next to its saved sessions (outside the project, so the agent
can't loosen its own sandbox), and applies them. They're applied after
`gauntlet.lua` for every later session started here; a session's `/config`
still overrides them. If the config rejects a combination (e.g. a port list
with podman), the form stays open with the reason and nothing changes.
`/init-sandbox reset` removes the file.

### Sandbox backends: Landlock, Podman, micro-VM

`gauntlet.agent.sandbox` picks where bash runs:

| `sandbox` | What it is | Needs | Isolation |
|---|---|---|---|
| `true` (default) | the Landlock + seccomp helper above, optionally `isolate` | Linux 5.13+ (namespaces for `isolate`) | the host kernel's sandboxing |
| `"podman"` | a rootless container per session | `podman` (NixOS: `virtualisation.podman.enable = true`) | a container: only the project is mounted |
| `"vm"` | a QEMU/KVM micro-VM per session | `qemu-system-x86_64`, `/dev/kvm`, and Nix to build the guest | its own kernel |
| `false` | no sandbox | | none |

On macOS (and other non-Linux systems) the Linux-only code is compiled out, so
gauntlet should build there (not yet tried on a Mac) with the chat, tasks and
reports working. But `true` and `"vm"` are Linux-only and report themselves
unavailable, so bash is refused. `"podman"` (through `podman machine`) is
untested there; `false` runs commands unconfined. The file tools work either way.

**Podman.** One container per session, from `podman = { image = "…" }` (default
`docker.io/library/buildpack-deps:stable`). It runs as your uid
(`--userns=keep-id`) with the project and `writable` dirs mounted at the same
paths, and nothing else from your machine: no home directory, no host
environment. `hide` files read as empty, `network = "none"` means
`--network=none`, and `limits` become `--ulimit`/`--memory`. Tools come from
the image, so pick one with your toolchain (e.g. `docker.io/library/rust:latest`).
Stopping a command kills it inside the container. The container is removed when
gauntlet exits, and leftovers of crashed gauntlets on the next start.

```lua
gauntlet.agent = { sandbox = "podman", podman = { image = "docker.io/library/rust:latest", args = { "--cpus=4" } }, network = "none" }
```

Not with Podman (yet): `isolate`, `review`, `reads`, port lists and
`network = { hosts }`. Podman can't force traffic through the proxy, so use
`isolate` or the VM for a host allowlist. The Docker group, if you're in it, is
equivalent to root; that's why this backend is Podman, rootless.

**Micro-VM.** A QEMU/KVM VM with its own kernel. The guest, built once from
`nix/vm.nix` with Nix (a kernel, busybox and a few modules), shares only the
project (read-write) and the host's `/nix/store` (read-only, so bash, git,
cargo and your other tools are there) over 9p. gauntlet's own binary runs
inside as the agent that executes commands, several at once. The VM boots in
about two seconds on the first command, and is shut down when gauntlet exits.

```lua
gauntlet.agent = { sandbox = "vm", vm = { memory = "4G", cpus = 4 }, network = { hosts = { "crates.io", "*.crates.io", "github.com" } } }
```

- `network = "none"`: no network card.
- `"all"` (the default): QEMU's user networking.
- `{ hosts = { … } }`: no network card either. The VM's only way out is a
  connection, tunnelled to the host, to gauntlet's allowlisting proxy, with
  `HTTPS_PROXY` set. The host's CA certificates are there too.

`hide` works as for Podman. `vm = { kernel, initrd }` uses your own guest
instead of the Nix-built one; it has to run `gauntlet __vm-agent` like
`nix/vm.nix` does. Not with the VM (yet): `isolate`, `review`, `reads` and port
lists.

### Review before it lands (`review = true`)

```lua
gauntlet.agent = { isolate = true, review = true }
```

With `review`, the agent's changes don't touch your files. Its bash writes, its
file tools and team agents all go to an overlay of the project, kept per session
in gauntlet's data folder, and you decide what to keep:

- `/diff [path]` lists the pending changes (`+` added, `~` changed, `-`
  deleted) with a diff of each;
- `/apply [path]` copies them (or those under `path`) into the project;
- `/discard [path]` drops them.

The status line shows `Δ3 pending (/diff)`. `/apply` and `/discard` wait until
the chat and the agents are done. A resumed session brings its pending changes
back. Review needs `isolate` (bash writes go to the overlay inside the
namespace) and isn't available with Podman or the VM yet.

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
up to `max_turns` requests per prompt (50 with the agent, 8 without). At the
limit the reply pauses with a note; the conversation stays intact, so typing
"continue" carries on. A model that makes the same call with the same result
three times in a row is told so; after six the reply stops with a note (a
background agent pauses until a message or r wakes it). A tool without a
handler (or an unknown one) ends the reply at the call. Handlers run inside gauntlet with full Lua, so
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

## Hosted models (Claude, OpenAI, Gemini)

Anything with an OpenAI-compatible `/chat/completions` endpoint works as a
target, local or hosted, in the chat, the agent, teams and tasks alike:

```lua
gauntlet.models = {
    "qwen4-35b-a3b",   -- the local llama.cpp server, as before
    { name = "sonnet", model = "claude-sonnet-5", server = "https://api.anthropic.com/v1",
      key = "ANTHROPIC_API_KEY", context = 1000000, params = { temperature = false }, parallel = 4 },
    { name = "gpt", model = "gpt-6.2-sol", server = "https://api.openai.com/v1", key = "OPENAI_API_KEY",
      params = { max_tokens = false, max_completion_tokens = 32768, temperature = false }, context = 1050000 },
    { name = "gemini", model = "gemini-4-carbon", key = "GEMINI_API_KEY", context = 1000000,
      server = "https://generativelanguage.googleapis.com/v1beta/openai" },
}
```

- `server`: the API's base URL. With a path, `/chat/completions` is appended;
  a bare host (llama.cpp) gets `/v1/chat/completions`.
- `key`: the **name of the environment variable** holding the API key, sent as
  `Authorization: Bearer …`. It's read per request, and a missing variable is
  an error naming it. Putting the key itself in `key` is rejected, so configs
  stay safe to share. The variable can be exported or put in a `.env` file
  (copy `.env.example`, which lists the three vendors' variables)
  next to the config, or in `~/.gauntlet/.env` for any config that has no value
of its own (`ANTHROPIC_API_KEY=sk-…`, one per line; `#` comments,
  `export` and quotes are fine; exported variables win). `.env` is
  gitignored and re-read on reload. Its values never enter gauntlet's
  environment, so the agent's bash commands don't inherit them, but the agent
  can still read the file itself: the sandbox restricts writing, not reading.
- `params`: fields merged into every request; `false` removes one. OpenAI's
  reasoning models need `max_completion_tokens` instead of `max_tokens` and
  only accept the default temperature, as above.
- `context`: the context window, for the gauge and auto-compaction (hosted
  APIs have no llama.cpp `/props` to ask, and gauntlet doesn't try).
- `parallel`: requests in flight at once on this server (default 1 without
  `/props`); overrides `gauntlet.parallel`.
- `price`: USD per million tokens, `{ input, output, long? }`, for the cost
  column of the usage dashboard. `long = { above, input, output }` is the rate
  for requests whose prompt exceeds `above` tokens (OpenAI bills prompts over
  272K at a higher rate). Cost is worked out per request, so the tier follows
  each prompt. Cached-input discounts aren't modelled, so with prompt caching
  the real bill is lower.
- `tier`: `"small"` or `"large"`, which base prompt the model gets
  (`agent-small-model` or `agent-default`). Default: small on a local server,
  large on a hosted API.
- `thinks`: whether the model thinks when no reasoning level is set (default
  true). With `false` it gets the `no-thinking` prompt.
- `reasoning`: which levels can be set. `false` for none (Claude's compatible
  endpoint ignores `reasoning_effort`; also use it for local models that can't
  think), or a table per level: `false` if unsupported (Gemini 3 and 4 can't
  turn thinking off), or the request fields to send, e.g. `{ off = false, high =
  { reasoning_effort = "xhigh" } }`. Levels not listed send the usual fields.
  The level itself is `gauntlet.chat.reasoning` or `/reasoning`.
- `write_blocks`: how the agent's `write` tool gets a file's contents. With
  `true`, the model writes the contents as a fenced code block in its reply and
  then calls `write` with only `path`; gauntlet takes the block as the file
  (the last block for one `write`, the blocks in order for several). The code
  then needs no escaping, and a reply that is cut off leaves no half-made
  call. A model that calls `write` first, without a block, is asked for the
  contents in a user message, and the code block it replies with becomes
  that file. Default `false`; whether it helps depends on the model, so try it
  per model.

The same keys at the top level (`gauntlet.key`, `gauntlet.params`,
`gauntlet.context`, `gauntlet.price`, `gauntlet.tier`, `gauntlet.thinks`,
`gauntlet.write_blocks`, `gauntlet.reasoning`) apply to the single `gauntlet.model`
and to entries without their own `server`.

Limits: thinking may not show (these endpoints don't stream llama.cpp's
`reasoning_content`), tok/s is measured client-side, nothing tracks cost, and
timings include network latency, so they don't compare with local runs.

The default `gauntlet.lua` lists the current Claude, GPT and Gemini models
(through `claude()`, `openai()` and `gemini()` helpers) after the local model,
which stays the chat's default; Tab picks another, and each vendor's key is
only needed once one of its models is used. OpenAI documents that Chat
Completions doesn't support function calling for GPT-6 Astra, so the agent's
tools may fail on it.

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
- `src/modules.rs` — Lua modules: `gauntlet.command`, `gauntlet.exec`, the `app` API.
- `modules/wtree.lua` — the `/wtree` command (git worktrees), as a module.
- `modules/benchmark.lua`, `benchmark/` — the `/benchmark` command and its benchmarks.
- `modules/team.lua` — the `/team` command (agents with an inbox), as a module.
- `src/tui/agents.rs` — background agents (`app.spawn`) and the Team view.
- `src/input.rs` — multi-line prompt editor with soft wrapping.
- `src/setup.rs` — default config lookup and first-run `~/.gauntlet` creation.
- `tests/smoke.lua` — smoke test / example tasks for every option.
- `gauntlet.lua` — default config: settings only, no tasks. Exposes:
  - `gauntlet.server` / `gauntlet.model` / `gauntlet.models` / `gauntlet.runs` /
    `gauntlet.results` / `gauntlet.chat` / `gauntlet.agent` — settings (defaults pre-filled by Rust)
  - `gauntlet.config_dir` — the config's absolute directory, for loading files beside it
  - `task(name, { prompt | messages, system?, tools?, max_turns?, max_tokens?,
    temperature?, expect?, runs?, min_pass?, models? })` — register a task;
    the comment at the top of `gauntlet.lua` documents every option
## License

MIT; see [LICENSE](LICENSE).
