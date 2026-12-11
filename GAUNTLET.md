# Project memory: gauntlet

Rust TUI chat + coding agent + test harness for local LLMs (llama.cpp), configured in Lua.
CLAUDE.md has the full architecture; read the relevant part before larger changes.

## Commands
- Build: `cargo build` · Test: `cargo test` (unit tests in src/*.rs, plus tests/sandbox.rs).
- Smoke test against the model server: `cargo run -- --plain tests/smoke.lua`.
- `cargo clippy` isn't installed. Don't run `cargo fmt`: the code isn't rustfmt-formatted, so it would rewrite every file.
- Nix environment: there's no `/bin/bash` or `python3`. Use `#!/usr/bin/env bash` in scripts.

## Sandbox limits
- bash can write only in this repo and /tmp, and `~/.cargo` is read-only, so adding a new crate fails. Ask the user to add dependencies.
- Don't touch `target/` or `results/` (build output and run logs, both gitignored).

## Layout
- `src/tui.rs` is the app (chat and tasks views, worker queue, agent orchestration). Others: `chat.rs` (chat view), `agent.rs` (read/write/edit/bash tools), `sandbox.rs` (Landlock), `config.rs` (Lua config), `client.rs` (streaming HTTP), `modules.rs` (Lua modules: `gauntlet.command`/`exec`, `app` actions), `convo.rs`, `check.rs`, `session.rs`, `memory.rs`, `report.rs`, `results.rs`, `stats.rs`, `input.rs`.
- `gauntlet.lua` is the default config: settings only, never tasks. Example tasks go in `tests/smoke.lua`.
- `modules/*.lua` are Lua modules that add slash commands (`modules/wtree.lua` is `/wtree`, `modules/team.lua` is `/team`). `src/tui/agents.rs` runs background agents (`app.spawn`) and draws the Team view. Prefer a module over Rust for a new command that only needs the `app` API and `gauntlet.exec`.

## Conventions
- Match the surrounding code: `///` doc comments on items, short comments that explain why, plain-data structs, errors as `String` messages written for the user (or for the model, in tool results).
- When behaviour changes, update the docs in the same change: README.md, CLAUDE.md, and the comment at the top of gauntlet.lua if the Lua-facing API changed.
- Add a unit test for new logic in the module's `#[cfg(test)] mod tests` when it's testable without the model server.
- Tool results and errors shown to the model must tell it what to do next (e.g. "read X before changing it").
