# Suggested tools

Command-line tools that gauntlet's agents use (through their `bash` tool) or that
gauntlet itself runs. Agents run bash inside the Landlock sandbox: they can
read and execute anything, but write only to the working directory, `/tmp`,
`$TMPDIR`, `/dev/null`, the pty devices (`/dev/ptmx`, `/dev/pts`) and any
`gauntlet.agent.writable` directories. With `gauntlet.agent.network` set, they
can only connect to the allowed ports (e.g. `"web"`: 80 and 443), so tools that
fetch over other ports (git over SSH on 22, databases) fail.

| Tool | Who uses it | Needed? | In the sandbox |
|---|---|---|---|
| `bash` | the agents' `bash` tool | **required** | works |
| `rg` (ripgrep) | agents, for searching | recommended | works |
| `git` | agents (status, diff, log); `/wtree` | recommended | works in the project; `/wtree` also makes `.git` writable |
| `tmux` | the team's `driver`, to drive TUIs | for `/team default` | works (the sandbox allows ptys) |
| coreutils (`mkdir`, …) | `/team` and `/wtree` modules | required by those modules | not sandboxed (run by gauntlet) |
| `curl` | agents, for trying HTTP endpoints | optional | works (network isn't restricted) |
| `socat` | mock model servers for testing gauntlet (see CLAUDE.md) | optional | works |
| `jq`, `fd` | agents, if present | optional | work |
| an editor (`vim`) | you, for `/config` (`gauntlet.editor`) | for `/config` | not sandboxed (runs in your terminal) |
| `podman` | the `sandbox = "podman"` backend | for that backend | it *is* the sandbox (rootless) |
| `qemu-system-x86_64`, `/dev/kvm` | the `sandbox = "vm"` backend | for that backend | it *is* the sandbox |
| `nix` | builds the VM guest (`nix/vm.nix`) | for the VM, unless you bring a kernel and initrd | runs outside |

## What each is for

- **bash**: every agent command runs as `bash -c …` in a fresh shell. Without
  it, the agent has only the read, write and edit file tools.
- **rg**: when `rg` is on `PATH`, the agent's system prompt and the bash tool
  description tell it to search with `rg` instead of `grep -r` or `find`.
  `rg` skips `.gitignore`d files (build output, dependencies) and is much
  faster. Without `rg`, agents fall back to `grep` and `find`.
- **git**: agents check their work with `git status` / `git diff`. The
  `/wtree` module runs `git` itself (outside the sandbox) to create a worktree
  and merge it back.
- **tmux**: the `driver` role in `/team default` tries the result by hand, and
  for interactive programs (TUIs) it's told to use tmux: start the program in a
  detached session, send keys, and read the screen with `tmux capture-pane -p`.
- **curl**: for poking at a server the agent is building. With
  `isolate = true` and `network = { hosts = { ... } }`, curl (like git, cargo,
  npm and pip) goes through gauntlet's proxy via `HTTPS_PROXY` and reaches only
  the listed hosts.
- **socat**: `socat TCP-LISTEN:<port>,fork EXEC:<script>` serves canned
  responses, which stands in for a model server when testing gauntlet itself.
- **jq / fd**: handy (JSON on the command line, a faster `find`), but agents
  aren't told about them. They use them only if they think of it.

## tmux and the sandbox

tmux needs a pseudo-terminal, which means opening `/dev/ptmx` and
`/dev/pts/*` for writing, so the sandbox allows those two paths. (Before it
did, `tmux new-session` failed with `create window failed: fork failed:
Permission denied`.)

The trade-off is that a sandboxed command can also open your other
terminals' ptys and print text on them. It can't type into them: the
sandbox's seccomp filter blocks the `TIOCSTI` and `TIOCLINUX` ioctls, whatever
the kernel's `dev.tty.legacy_tiocsti` setting.

## Project toolchains

Agents build and test with whatever the project uses (`cargo`, `npm`, `make`,
…), and those need to be on `PATH`. Toolchains that write outside the project
(e.g. `~/.cargo` for downloaded crates) need that directory in
`gauntlet.agent = { writable = { "~/.cargo" } }`, or their writes are refused.
With `reads = "project"`, the common toolchain directories in your home
(`~/.rustup`, `~/.cargo/bin`, npm's and Gradle's caches, `~/go/pkg`, …) stay
readable; others, and tool config files in `~/.config`, need `readable`.

## Installing

NixOS / Nix:

```sh
nix-shell -p ripgrep tmux git socat jq fd curl podman qemu
```

Debian / Ubuntu:

```sh
sudo apt install ripgrep tmux git socat jq fd-find curl
```

(Debian names the `fd` binary `fdfind`.)

Check what's there:

```sh
for t in bash rg git tmux curl socat jq fd; do printf '%-6s %s\n' "$t" "$(command -v "$t" || echo missing)"; done
```
