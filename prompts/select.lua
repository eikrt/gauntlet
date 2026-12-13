-- Default rules for choosing a system prompt (gauntlet.prompts.pick). gauntlet
-- calls this once per submitted prompt, and again with the last prompt when
-- the mode changes. It returns the prompt names to use, joined in order, or
-- nil when no rule matches (then the router decides, if one is configured,
-- else gauntlet.prompts.default).
--
-- ctx: text (the prompt), mode ("manual" | "auto" | "plan", nil without the
-- agent), model (target name), tier ("small" | "large", the model's
-- `tier`), thinking (whether it thinks at the current reasoning level),
-- reasoning (that level, nil for its default), local_model (not a hosted
-- API), context_size (or nil), turn (user prompts so far, this one included),
-- previous (the last pick's names, or nil), can_route (a router would answer
-- a nil), routed (the router's choice, when it has answered).
--
-- Rules go from specific to general; the first match wins. Edit freely: the
-- file is plain Lua, and src/tui/profile.rs tests the cases below.

-- The everyday prompt for the mode and model.
local function base(ctx)
    if not ctx.mode then return "concise" end
    local small = ctx.local_model
    if ctx.tier then small = ctx.tier == "small" end
    return small and "agent-small-model" or "agent-default"
end

local BASES = { ["agent-small-model"] = true, ["agent-default"] = true }

-- The previous pick with its base swapped for the current model's.
local function rebase(ctx, names)
    local out = {}
    for i, n in ipairs(names) do out[i] = BASES[n] and ctx.mode and base(ctx) or n end
    return out
end

-- Plan mode can't run anything, so its prompts stand alone; elsewhere a
-- specialist adds to the base.
local function with(ctx, specialist)
    -- A base prompt (from a router that found no style): the mode's own.
    if BASES[specialist] then return { ctx.mode == "plan" and "planner" or base(ctx) } end
    if ctx.mode == "plan" or specialist == base(ctx) then return { specialist } end
    return { base(ctx), specialist }
end

-- Whether `t` (lower case) contains any of the Lua patterns.
local function any(t, patterns)
    for _, p in ipairs(patterns) do
        if t:find(p) then return true end
    end
    return false
end

local REVIEW = { "%f[%w]review", "look over", "%f[%w]diff%f[%W]", "before i merge", "sanity.check" }
local COMMIT = { "commit message", "pr description", "pull request description", "changelog", "release notes" }
local TDD = { "test.first", "%f[%w]tdd%f[%W]", "write tests? for", "red.green" }
local DEBUG = {
    "%f[%w]fail", "%f[%w]errors?%f[%W]", "%f[%w]panic", "%f[%w]broken%f[%W]", "%f[%w]crash",
    "doesn't work", "does not work", "isn't working", "not working", "%f[%w]bug%f[%W]",
    "traceback", "stack trace", "exception", "segfault", "regression",
}
-- A tour of the project (what /explore sends), not one question about it.
local TOUR = { "^give me a tour", "%f[%w]tour of", "^explore%f[%W]" }
local QUESTION = { "^how ", "^where ", "^what ", "^why ", "^which ", "^explain", "^walk me through" }
-- Short replies that continue the previous request rather than start one.
local FOLLOW_UP = { "^ok", "^yes", "^no%f[%W]", "^go", "^continue", "^proceed", "^do it", "^sure", "^thanks", "^lgtm", "^next" }

return function(ctx)
    if ctx.routed then return with(ctx, ctx.routed) end
    local t = ctx.text:lower():gsub("^%s+", "")

    -- "ok, go on" keeps the working style of the request it answers.
    if ctx.previous and #t < 40 and any(t, FOLLOW_UP) then return rebase(ctx, ctx.previous) end

    -- A plain chat has no tools; keep it short.
    if not ctx.mode then return { "concise" } end

    if any(t, TOUR) then return with(ctx, "explorer") end
    if any(t, COMMIT) then return with(ctx, "commit-message") end
    if any(t, REVIEW) then return with(ctx, "reviewer") end
    if any(t, TDD) then return with(ctx, "tdd") end
    -- Debugging needs commands; in plan mode it becomes a plan.
    if ctx.mode ~= "plan" and any((t:gsub("error handling", "")), DEBUG) then return with(ctx, "debugger") end
    if any(t, QUESTION) and t:find("%?%s*$") then return with(ctx, "codebase-guide") end
    if ctx.mode == "plan" then return { "planner" } end

    -- Nothing specific: let the router look at it, if there is one.
    if ctx.can_route then return nil end
    if ctx.mode == "manual" then return with(ctx, "pair-programmer") end
    return { base(ctx) }
end
