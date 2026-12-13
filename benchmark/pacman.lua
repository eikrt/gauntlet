-- /benchmark pacman: build a Pac-Man for the terminal in Rust, from nothing.
-- Plain data: this file can't call functions. The prompt pins down what
-- pacman.sh checks; everything else is up to the agents.
--
-- variants run one agent (`model`) or a team (`team`, on `model` unless
-- `team.models` gives a role its own). Names are gauntlet.models names; variants
-- with a model you don't have aren't offered. Optional: `reasoning` ("off",
-- "low", "high"; for a team a table by role in `team`), `team.layout` ("scrum", the
-- default, or "pair": a senior who plans and reviews, at reasoning high, and a
-- junior who codes, with it off), `team.counts` (default one of each role), `team.board`, `optional = true` (off by default in the form;
-- so are models with a price or a key).

local prompt = [[
Create a Pac-Man game that runs in the terminal (a TUI), in Rust, in the current directory, which is empty. Use ratatui and crossterm.

Requirements:
- `Cargo.toml` is at the top of the current directory. `cargo build --release` succeeds without warnings and `cargo run --release` starts the game.
- The game starts playing right away: no menu or title screen, no key press needed.
- The whole game fits in a terminal of 100 columns by 45 rows.
- A maze with walls, pellets drawn as `·`, four power pellets, Pac-Man, and four ghosts that move on their own and chase Pac-Man.
- Arrow keys steer Pac-Man. Eating a pellet raises the score. A power pellet makes the ghosts edible for a while. A ghost that touches Pac-Man otherwise costs a life.
- A status line always shows `Score: <number>` and `Lives: <number>`, starting at 0 and 3.
- Clearing all pellets wins; losing all lives ends the game. Both say so on screen.
- `q` quits at any time, restores the terminal and exits with code 0.
- The game logic is separate from drawing and has unit tests; `cargo test` passes.

Nobody is available to answer questions: decide for yourself. Try the game before you call it finished (tmux works here).
]]

return {
    description = "a Pac-Man TUI in Rust, from an empty directory",
    prompt = prompt,
    minutes = 60,
    cost = 5,
    max_tokens = 16384,   -- per reply, thinking included (models with their own limit in `params` keep it)
    check = "pacman.sh",
    -- `key`s the script reports as @key=1.
    checks = {
        { key = "build", points = 20 },     -- cargo build --release
        { key = "clean", points = 5 },      -- ... without warnings
        { key = "tests", points = 15 },     -- cargo test passes, with at least 3 tests
        { key = "starts", points = 10 },    -- still running after a few seconds, with something on screen
        { key = "status", points = 5 },     -- Score: and Lives: are there
        { key = "maze", points = 10 },      -- walls and pellets
        { key = "moves", points = 10 },     -- the screen changes without any key
        { key = "scores", points = 15 },    -- the score rises when steering with the arrows
        { key = "quits", points = 10 },     -- q exits with code 0
    },
    variants = {
        -- 1. Just the prompt, one agent.
        { name = "solo-4b", model = "qwen3.5-4b-gpu", description = "one agent, Qwen3.5 4B" },
        { name = "solo-35b", model = "qwen4-35b-a3b", description = "one agent, Qwen4 35B" },
        -- 2. The same models as a team.
        { name = "team-4b", model = "qwen3.5-4b-gpu", team = {}, description = "team, all Qwen3.5 4B" },
        { name = "team-35b", model = "qwen4-35b-a3b", team = {}, description = "team, all Qwen4 35B" },
        -- 3. Local mixes: does the big model help more as the planner or as the coder?
        { name = "team-35b-plans", model = "qwen3.5-4b-gpu", team = { models = { architect = "qwen4-35b-a3b", scrummaster = "qwen4-35b-a3b" } },
          description = "35B plans, 4B builds and tests" },
        { name = "team-35b-codes", model = "qwen3.5-4b-gpu", team = { models = { developer = "qwen4-35b-a3b" } },
          description = "35B codes, 4B does the rest" },
        -- 4. Senior and junior instead of the whole team: the same model on both
        -- sides (only senior thinks), and a small junior (compare team-35b-plans).
        { name = "pair-35b", model = "qwen4-35b-a3b", team = { layout = "pair" }, description = "pair, 35B thinking plans, 35B not thinking codes" },
        { name = "pair-35b-4b", model = "qwen3.5-4b-gpu", team = { layout = "pair", models = { senior = "qwen4-35b-a3b" } },
          description = "pair, 35B plans, 4B not thinking codes" },
        -- The other machine's heavily quantized 35B.
        { name = "solo-35b-xxs", model = "qwen35-xxs", optional = true, description = "one agent, Qwen3.5 35B IQ2_XXS" },
        -- Hosted models: how much does one strong member buy, against all of them?
        { name = "solo-haiku", model = "haiku-4.5", description = "one agent, Haiku 4.5" },
        { name = "solo-sonnet", model = "sonnet-5", description = "one agent, Sonnet 5" },
        { name = "solo-opus", model = "opus-5.5", description = "one agent, Opus 5.5" },
        { name = "team-opus-plans", model = "qwen4-35b-a3b", team = { models = { architect = "opus-5.5" } },
          description = "Opus 5.5 designs, local 35B does the rest" },
        { name = "team-sonnet-codes", model = "qwen4-35b-a3b", team = { models = { developer = "sonnet-5" } },
          description = "Sonnet 5 codes, local 35B does the rest" },
        { name = "team-claude", model = "haiku-4.5", team = { models = { architect = "opus-5.5", developer = "sonnet-5" } },
          description = "Opus 5.5 designs, Sonnet 5 codes, Haiku 4.5 the rest" },
        { name = "pair-opus-35b", model = "qwen4-35b-a3b", team = { layout = "pair", models = { senior = "opus-5.5" } },
          description = "pair, Opus 5.5 plans, local 35B not thinking codes" },
        { name = "pair-claude", model = "haiku-4.5", team = { layout = "pair", models = { senior = "opus-5.5" } },
          description = "pair, Opus 5.5 plans, Haiku 4.5 codes" },
    },
}
