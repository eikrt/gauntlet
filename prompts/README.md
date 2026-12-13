# prompts/

System prompts for gauntlet, one per file, plus a loader and an A/B benchmark.
The files are plain prompt text (no front matter), so what you read is what the
model gets.

## Where a system prompt goes

| Slot | How to set it | What's already there |
|---|---|---|
| Coding agent (the default chat) | `gauntlet.chat.system`, or `/system <text>` at runtime | The built-in agent prompt (tools, sandbox, mode, date, OS), then the project memory (`GAUNTLET.md`), then yours. Yours adds *behaviour*; don't repeat the tool rules. |
| Plain chat (no `gauntlet.agent`) | same | Only the date/OS line. |
| Tasks and benchmarks | `task(name, { system = ..., ... })` | Nothing. Pair the prompt with an `expect` that checks what it's for. |
| Background agents | `app.spawn(name, { system = ..., ... })` from a module | Nothing; `/team` builds its own role text in `modules/team.lua`. |
| Project knowledge | `GAUNTLET.md`, not a prompt | Loaded on every turn; `/remember` appends to it. |

Loading, in `gauntlet.lua` or a task config:

```lua
local prompts = dofile("prompts/init.lua")          -- relative to the launch directory
gauntlet.chat = { system = prompts.load("agent-default") }
gauntlet.chat = { system = prompts.join("agent-default", "tdd") }   -- general first, specific last
task("grade", { system = prompts.load("judge"), prompt = ..., expect = ... })
```

Paths in `dofile` are relative to the directory gauntlet was started in. The
default `gauntlet.lua` loads them from beside itself instead
(`gauntlet.config_dir .. "/prompts"`, then `prompts.dir` set to that), so
`~/.gauntlet/prompts` works from any project.

To switch prompts without editing `gauntlet.lua`, put the line in the session
config (`/config` opens it; it runs after `gauntlet.lua` and reloads on save):

```lua
gauntlet.chat.system = dofile("prompts/init.lua").load("reviewer")
```

## Automatic selection

With `gauntlet.prompts` set (the default `gauntlet.lua` sets it), the chat
picks prompts from here for every prompt you send:

- **`router = "lua"`** applies the rules in `select.lua`. It's instant and free.
- **`router = "llm"`** asks a model to choose a specialist from
  `prompts.catalog()`. The catalog uses `prompts.when` (descriptions written
  for routing) for each prompt in `prompts.specialists`, falling back to the
  prompt's first sentence. `select.lua` then adds the base prompt.
- **`router = "hybrid"`** applies the rules and asks the model only when no
  rule matches. The rules return nil for those prompts whenever `ctx.can_route`
  is true.
- **`router = "dmodel"`** applies the rules, and when none match, asks a
  decision model for one catalog name or "none". On llama.cpp the request has
  thinking off and a grammar, so it can only answer with a name. It's about
  1.2 s per decision on the local model, and it's the default.

The base prompt follows the model's `tier` in `gauntlet.models`: `agent-small-model`
for small, `agent-default` for large. `prompts.adapt` in `init.lua` then adds
prompts for the model, on every request and for background agents too:
`no-thinking` when it doesn't think at the current reasoning level, and
`agent-small-model` for agents on a small tier (their role text comes from a module).

`/prompt` shows the pick, `/prompt a+b` pins one, and `/prompt auto` undoes
the pin. To change what gets picked, edit `select.lua`. Its cases are tested
in `src/tui/profile.rs`, so run `cargo test profile` after changing it. A new
specialist needs an entry in `prompts.specialists` before the router can
choose it.

`routes.tsv` holds 86 labelled requests for measuring routers. The `dmodel`
router with the current descriptions gets 81 of them right on
qwen4-35b-a3b, and the rules alone get 30. Re-measure after editing
`prompts.when` or `select.lua`.

## Catalog

### chat/ — appended to the agent prompt

| Prompt | Use it for | Mode |
|---|---|---|
| `agent-default` | Everyday coding: locate → read → minimal change → verify → short report. Bans unverified "tests pass" claims and described-but-not-run commands. | manual or auto |
| `agent-small-model` | Local or quantized models that wander: hard caps on reads, one change per call, build between changes, stop after 3 failures. | manual or auto |
| `no-thinking` | Models that don't think (or have it turned off): a sentence or two of reasoning before the first change and after a failure. Added by `prompts.adapt`. | manual or auto |
| `pair-programmer` | Manual mode: one-line rationale before each call so approvals are quick; treats a denial as "pick another step". | manual |
| `planner` | Read-only investigation ending in a fixed-format plan (goal, findings, steps, verification, risks) under 40 lines. | plan |
| `reviewer` | Reviewing a diff: real bugs only, `path:line` + how it fails + smallest fix, severity order, one-line verdict. | plan |
| `debugger` | Reproduce, localise, hypothesise, fix the cause, prove it, report. No "change it and see". | auto or manual |
| `tdd` | Red/green/refactor, one test at a time; never edit a test to make it pass. | auto or manual |
| `codebase-guide` | Questions about the repo: answer first, then `path:line`, flow, caveats. | plan |
| `explorer` | A guided tour of an unfamiliar repo (what `/explore` asks for): layout, runtime flow, key pieces, build/test, where to start. Picked by the rules, not offered to the router. | any |
| `commit-message` | Commit messages and PR descriptions from the actual diff, in the repo's style. | any |
| `concise` | Plain chat: answer first, no preamble or closing. Composes with the others. | any |
| `rubber-duck` | Thinking partner that asks one question at a time and doesn't solve. | plain chat |

### tasks/ — for `task(... system = ...)`

| Prompt | Use it for | Check it with |
|---|---|---|
| `json-only` | Bare JSON (no fence, no commentary), null for unknowns. | a function that `gauntlet.json.decode`s the raw reply |
| `classifier` | Exactly one label from a given list, nothing else. | `matches = [[^\s*label\s*$]]` |
| `extractor` | Verbatim extraction to a shape, null when absent, no inference. | decode + field equality |
| `judge` | LLM-as-judge: reasons before score, 1–5 scale with anchors, length/confidence bias warnings, JSON out. | decode + `pass`/`score` against a known-good and known-bad answer |
| `tool-caller` | Call tools instead of narrating them, schema-exact arguments, parallel calls. | `called = "name"` + an argument check |
| `summarizer` | Faithful summaries: exact numbers and names, requested length, no additions. | `contains` key facts + a length/bullet-count function |

### team/ — for `app.spawn`

| Prompt | Use it for |
|---|---|
| `background-agent` | Any unattended agent: do only the assignment, verify, stop when blocked or done. Put it first in a `join`. |
| `developer` | Implements a given design; no design changes, no drive-by cleanups; reports what a tester should check. |
| `tester` | Tests from the specification, not the implementation; one failure per item with exact repro; never fixes. |

## What makes these work

1. **Don't repeat the built-in prompt.** The agent already knows its tools,
   sandbox, mode and the date. A chat prompt describes how to work and how to
   reply.
2. **Role first, output format last.** Models weight the start and end of the
   prompt most; the middle is for rules.
3. **Imperative, numbered, one behaviour per line.** Small models follow
   "Do X. Then Y." and skim hedged prose.
4. **Say the positive behaviour, not only the prohibition.** "Call the tool"
   beats "don't describe commands"; a bare "don't" leaves the model without an
   alternative.
5. **Give stop conditions.** When done, when blocked, after N failed attempts.
   Without them local models loop, re-read files and start unasked work.
6. **Make output checkable.** Exact labels, exact shapes, "nothing else". Then
   the `expect` can be strict, and the bench tells you whether the prompt works.
7. **Tie claims to evidence.** "Unless the output in this conversation shows
   it" is the single most effective line against invented test results.
8. **Don't ask thinking models for visible step-by-step reasoning.** They already
   reason in `reasoning_content`, and a second pass in the reply wastes tokens.
   Models that don't think get `no-thinking`, which asks for a sentence or two.
   For a non-thinking judge, put a `reasons` field before `score` instead
   (that's why `judge` orders its JSON that way).
9. **No environment or project facts.** The harness adds the date and OS;
   `GAUNTLET.md` carries project conventions. Prompts here stay reusable.
10. **Short.** The prompt is re-sent every turn (slot pinning caches the prefix,
    but attention still has to find the rule). 10–25 lines is the sweet spot;
    `judge` is the longest for a reason.
11. **Measure before you keep a change.** Edit one thing, run the bench with
    `runs = 5`, compare with `report`. Intuitions about prompts are wrong often
    enough to make this worth the minute.

Composing: `join` general then specific (`agent-default` + `tdd`,
`background-agent` + `developer`). Don't combine prompts that fight
(`concise` + `planner`, `pair-programmer` in auto mode).

## Benchmark

`bench.lua` runs each task prompt twice on the same user message, without the
system prompt ("bare") and with it ("prompt"):

```sh
cargo run -- --plain prompts/bench.lua      # needs the model server
cargo run -- report prompts/results/
```

The bare variant gets the task in the user message (including the output shape
for the judge), so the difference is what the system prompt adds: format
discipline, faithfulness, correct judgement. Add `gauntlet.models` to compare
models and raise `gauntlet.runs` to reduce noise.

`bench-agent.lua` does the same for the agent prompts: small coding jobs with
in-memory tools, run with each base prompt, with and without `no-thinking`, on a
model with thinking on and off. Use it to choose a model's `tier`. It hasn't been
run on a real model yet, so `no-thinking` and the small tiers in `gauntlet.lua`
are untested guesses.

Baseline on qwen4-35b-a3b (3 runs each, 2026-12-11): every bare JSON and label
case failed on format alone (fenced JSON followed by notes, `**bug**` followed
by a paragraph), every prompted case passed 3/3. The model already called the
tool and summarised faithfully without a prompt, so those two prompts only
shortened the replies.
