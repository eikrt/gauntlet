-- Loads the prompts in this directory as strings, for gauntlet.lua, task
-- configs and session configs (/config):
--
--   local prompts = dofile("prompts/init.lua")
--   gauntlet.chat = { system = prompts.load("agent-default") }
--   gauntlet.chat = { system = prompts.join("agent-default", "tdd") }
--   task("grade", { system = prompts.load("judge"), ... })
--
-- Names are file names without ".md". A bare name is looked up in chat/,
-- tasks/ and team/ (in that order); "tasks/judge" names the directory.
-- Paths are relative to the directory gauntlet runs in (the config has no
-- way to find its own path); set prompts.dir to change that.
local M = { dir = "prompts" }

local SUBDIRS = { "", "chat/", "tasks/", "team/" }

local function read(path)
    local f = io.open(path, "r")
    if not f then return nil end
    local text = f:read("a")
    f:close()
    return text
end

-- The prompt `name` as a string, trailing whitespace trimmed.
function M.load(name)
    for _, sub in ipairs(SUBDIRS) do
        local text = read(M.dir .. "/" .. sub .. name .. ".md")
        if text then return (text:gsub("%s+$", "")) end
    end
    error(("no prompt named %q under %s/ (chat/, tasks/, team/)"):format(name, M.dir), 2)
end

-- Several prompts joined with blank lines, in the given order (general
-- first, specific last).
function M.join(...)
    local parts = {}
    for i = 1, select("#", ...) do
        parts[i] = M.load((select(i, ...)))
    end
    return table.concat(parts, "\n\n")
end

-- The specialist prompts a router or decision model may choose from: the ones
-- that can be told from the request's text. The mode-driven ones
-- (pair-programmer in manual mode, concise in a plain chat) are the rules' job.
M.specialists = {
    "debugger", "reviewer", "tdd", "codebase-guide", "commit-message", "planner", "rubber-duck",
}

-- When to use each specialist, as the router sees it. These descriptions
-- routed 81 of the 86 requests in routes.tsv correctly with router = "dmodel"
-- on qwen4-35b-a3b (2026-12-11); measure again after changing them.
M.when = {
    ["debugger"]       = "something is broken and needs investigating: a failing test or build, crash, panic, error message or log, hang, leak, wrong output, something that stopped working.",
    ["reviewer"]       = "review, check or give feedback on existing code changes (a diff, commit, branch or pull request) without writing new code.",
    ["tdd"]            = "build something test-first: write a failing test before the implementation.",
    ["codebase-guide"] = "a question about how the existing code works, where something is, or an overview, with no change requested.",
    ["commit-message"] = "write a commit message, pull request description, changelog or release notes.",
    ["planner"]        = "plan or design a change without implementing it yet.",
    ["rubber-duck"]    = "be a thinking partner who asks questions instead of giving the solution.",
}

-- { { name, when } } for gauntlet.prompts.catalog: `when` comes from M.when,
-- or else the prompt's first sentence.
function M.catalog(names)
    local out = {}
    for _, name in ipairs(names or M.specialists) do
        local first = M.load(name):match("^[^\n]*")
        out[#out + 1] = { name = name, when = M.when[name] or first:match("^(.-%.)%s") or first }
    end
    return out
end

-- Prompts to add for the model (gauntlet.prompts.adapt), called for every
-- request of the chat and of background agents, so a new model or reasoning
-- level counts from the next turn on. ctx: model, tier ("small" | "large"),
-- thinking (whether it thinks at this level), reasoning (the level, or nil),
-- mode (nil in a plain chat), background (an agent, whose role text comes
-- from a module). In the chat, select.lua has already chosen the tier's prompt.
function M.adapt(ctx)
    local add = {}
    -- These are about making changes; a plain chat and plan mode make none.
    if not ctx.mode or ctx.mode == "plan" then return add end
    if ctx.background and ctx.tier == "small" then add[#add + 1] = "agent-small-model" end
    if not ctx.thinking then add[#add + 1] = "no-thinking" end
    return add
end

return M
