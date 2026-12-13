-- /benchmark: have agents build something, alone or as a team and on different
-- models, then check and compare the results.
--! needs: files, exec, env, workspace
--
--   /benchmark                       the benchmarks there are
--   /benchmark <name>                pick the variants to run in a form
--   /benchmark <name> <variant> ...  run these right away, with the default limits
--   /benchmark status                what's running
--   /benchmark stop                  stop after recording nothing more
--   /benchmark report [name]         compare the results so far
--
-- Nothing runs until you start it. A benchmark is benchmark/<name>.lua next to
-- gauntlet.lua: a table of plain data (see benchmark/pacman.lua), with a check
-- script beside it. Its variants run one after another, each in a new, empty
-- directory:
--
--   ~/.gauntlet/benchmark/runs/<name>/<time>-<variant>/
--       project/       what the agents built
--       result.json    score, time, tokens, cost (also a line in ../results.jsonl)
--       agents/        each agent's conversation (what was left after compaction)
--       check/         the check's logs, e.g. screen.txt
--       mail.jsonl, board.json   the team's, if it was one
--
-- (gauntlet.benchmark_dir replaces ~/.gauntlet/benchmark.)
--
-- The agents run without approvals, in your sandbox settings plus reads =
-- "project", so a run can't look at earlier ones. The check runs what they
-- built in the same sandbox.

local ROOT = gauntlet.benchmark_dir or (os.getenv("HOME") or "") .. "/.gauntlet/benchmark"
local STATE, STOP = ROOT .. "/state.json", ROOT .. "/stop"
local TICK = 2          -- seconds between looks at a run
local QUIET = 4         -- idle looks in a row that end a run
-- Waits before retrying an agent whose request failed: long enough for a local
-- server that crashed to be started again and load its model.
local RETRY_WAITS = { 20, 60, 180 }
-- Replies may be this long, thinking included (the chat's default would cut off
-- whole files), and an agent that still hits the limit, or only thinks and then
-- says nothing, is told to go on.
local MAX_TOKENS, MAX_NUDGES = 16384, 5

local function read_file(path)
    local f = io.open(path, "r")
    if not f then return nil end
    local text = f:read("a")
    f:close()
    return text
end

local function write_file(path, text, mode)
    local f = assert(io.open(path, mode or "w"))
    f:write(text)
    f:close()
end

local function sh(...)
    local r = gauntlet.exec({ ... })
    if not r.ok then error(("%s: %s"):format((...), r.stderr), 0) end
    return r.stdout
end

local function decode(text)
    local ok, v = pcall(gauntlet.json.decode, text or "")
    return ok and type(v) == "table" and v or nil
end

local function duration(s)
    if s < 60 then return ("%ds"):format(s) end
    if s < 3600 then return ("%dm%02ds"):format(s // 60, s % 60) end
    return ("%dh%02dm"):format(s // 3600, s % 3600 // 60)
end

local function tokens(n)
    if n >= 1e6 then return ("%.1fM"):format(n / 1e6) end
    if n >= 1e3 then return ("%.0fk"):format(n / 1e3) end
    return ("%d"):format(n)
end

local function money(r)
    if r.cost > 0 then return ("$%.2f"):format(r.cost) end
    return r.unpriced > 0 and "–" or "$0"
end

-- ---- Definitions ----------------------------------------------------------

local function definitions_dir()
    return gauntlet.config_dir .. "/benchmark"
end

local function definitions()
    local names = {}
    for file in gauntlet.exec({ "ls", definitions_dir() }).stdout:gmatch("[^\n]+") do
        names[#names + 1] = file:match("^([%w_-]+)%.lua$")
    end
    return names
end

-- The benchmark's table. An agent may be able to write this file (when you
-- start gauntlet in the directory of its config), so it's only data: `_ENV` is
-- empty, and it can't call anything.
local function load_definition(name)
    if not name:match("^[%w_-]+$") then error("no benchmark called " .. name, 0) end
    local path = ("%s/%s.lua"):format(definitions_dir(), name)
    local source = read_file(path)
    if not source then
        error(("no benchmark called %s in %s (there: %s)"):format(name, definitions_dir(), table.concat(definitions(), ", ")), 0)
    end
    local chunk, err = load("local _ENV = {}; " .. source, "@" .. path)
    if not chunk then error(err, 0) end
    local def = chunk()
    if type(def) ~= "table" or type(def.prompt) ~= "string" or type(def.variants) ~= "table" or type(def.checks) ~= "table" then
        error(path .. " must return { prompt, check, checks, variants }", 0)
    end
    if not tostring(def.check):match("^[%w_.-]+$") then error(path .. ": `check` is the name of a script beside it", 0) end
    def.name = name
    def.script = read_file(definitions_dir() .. "/" .. def.check) or error("can't read " .. definitions_dir() .. "/" .. def.check, 0)
    return def
end

-- The roles of /team's layouts (modules/team.lua).
local ROLES = {
    scrum = { "architect", "scrummaster", "developer", "tester", "e2e" },
    pair = { "senior", "junior" },
}

-- The models a variant uses, each once, in role order.
local function models_of(v)
    if not v.team then return { v.model } end
    local list, seen = {}, {}
    local roles = ROLES[v.team.layout or "scrum"] or error(("variant %s: no team layout called %s"):format(v.name, v.team.layout), 0)
    for _, role in ipairs(roles) do
        local m = (v.team.models or {})[role] or v.model
        if m and (v.team.counts or {})[role] ~= 0 and not seen[m] then
            seen[m] = true
            list[#list + 1] = m
        end
    end
    return list
end

-- Whether a model costs money or leaves your machines: it has a price or a key.
local function hosted(name)
    for _, m in ipairs(type(gauntlet.models) == "table" and gauntlet.models or {}) do
        if type(m) == "table" and (m.name or m.model) == name then return m.price ~= nil or m.key ~= nil end
    end
    return gauntlet.key ~= nil
end

-- The variants whose models are all configured, and the names of the others.
local function usable(def, app)
    local known, ok, missing = {}, {}, {}
    for _, m in ipairs(app.models) do known[m] = true end
    for _, v in ipairs(def.variants) do
        local models, fine = models_of(v), true
        v.hosted = false
        for _, m in ipairs(models) do
            fine = fine and known[m]
            v.hosted = v.hosted or hosted(m)
        end
        if fine and #models > 0 then ok[#ok + 1] = v else missing[#missing + 1] = v.name end
    end
    return ok, missing
end

-- ---- Results --------------------------------------------------------------

local function results(name)
    local list = {}
    for line in (read_file(("%s/runs/%s/results.jsonl"):format(ROOT, name)) or ""):gmatch("[^\n]+") do
        list[#list + 1] = decode(line)
    end
    return list
end

local function median(list, key)
    local values = {}
    for _, r in ipairs(list) do values[#values + 1] = r[key] or 0 end
    table.sort(values)
    local n = #values
    return n % 2 == 1 and values[n // 2 + 1] or (values[n // 2] + values[n // 2 + 1]) / 2
end

-- One row per variant (medians over its runs), best first. Runs that ended on
-- failed requests (the server, not the model) don't count.
local function report(name)
    local by, rows = {}, {}
    for _, r in ipairs(results(name)) do
        if not by[r.variant] then
            by[r.variant] = { variant = r.variant, runs = {}, invalid = {} }
            rows[#rows + 1] = by[r.variant]
        end
        table.insert(r.invalid and by[r.variant].invalid or by[r.variant].runs, r)
    end
    if #rows == 0 then return ("no results for %s yet"):format(name) end
    for _, row in ipairs(rows) do
        for _, key in ipairs({ "score", "seconds", "tokens", "cost", "lines" }) do row[key] = #row.runs > 0 and median(row.runs, key) or -1 end
        row.last = row.runs[#row.runs] or row.invalid[#row.invalid]
    end
    table.sort(rows, function(a, b)
        if a.score ~= b.score then return a.score > b.score end
        return a.seconds < b.seconds
    end)
    local width = 7
    for _, row in ipairs(rows) do width = math.max(width, #row.variant) end
    local format = "%-" .. width .. "s  %4s  %5s  %8s  %7s  %7s  %5s  %s"
    local out = { name .. " (medians, best first)", format:format("variant", "runs", "score", "time", "tokens", "cost", "lines", "last run") }
    for _, row in ipairs(rows) do
        local last, missed = row.last.outcome, row.last.failed_checks or {}
        if #row.runs > 0 then
            if #missed > 0 then last = last .. "; missed: " .. table.concat(missed, ", ") end
            if #row.invalid > 0 then last = ("%s (+%d invalid)"):format(last, #row.invalid) end
            out[#out + 1] = format:format(row.variant, #row.runs, ("%.0f"):format(row.score), duration(math.floor(row.seconds)), tokens(row.tokens),
                money({ cost = row.cost, unpriced = row.last.unpriced }), ("%.0f"):format(row.lines), last)
        else
            out[#out + 1] = format:format(row.variant, 0, "–", "–", "–", "–", "–", "invalid: " .. last)
        end
    end
    out[#out + 1] = "everything each run left is in " .. ROOT .. "/runs/" .. name
    return table.concat(out, "\n")
end

-- ---- Running --------------------------------------------------------------

-- The run in progress, in a file: it outlives config reloads, and a second
-- gauntlet sees it. Stale after 30 s without a tick.
local function running()
    local s = decode(read_file(STATE))
    return s and os.time() - s.time < 30 and s or nil
end

local function slug(s)
    return (s:gsub("[^%w._-]", "-"))
end

-- Set up a run's directories and start its agents.
local function start(app, def, variant, number)
    local id = os.date("%Y%m%d-%H%M%S") .. "-" .. slug(variant.name)
    local dir = ("%s/runs/%s/%s"):format(ROOT, def.name, id)
    local run = { id = id, dir = dir, variant = variant, number = number, started = os.time(), quiet = 0, nudges = 0, retries = {}, retry_at = {} }
    -- Cargo's downloads are shared by the runs but kept apart from yours.
    local cargo = ROOT .. "/cache/cargo"
    -- Short, because tmux's socket path has to fit in 108 characters.
    run.tmp = sh("mktemp", "-d", "/tmp/gbench-XXXXXX"):gsub("%s+$", "")
    sh("mkdir", "-p", dir .. "/project", dir .. "/check", dir .. "/agents", cargo)
    -- A repository of its own, so git never looks further up.
    sh("git", "init", "-q", dir .. "/project")
    run.place = {
        root = dir .. "/project",
        writable = { cargo, run.tmp },
        reads = "project",
        -- TMUX is emptied so that tmux doesn't talk to the server you may be in.
        env = { CARGO_HOME = cargo, TMPDIR = run.tmp, TMUX_TMPDIR = run.tmp, TMUX = "" },
    }
    -- Every agent gets the benchmark's reply limit, a team's members too.
    local spawner = setmetatable({
        spawn = function(name, opts)
            opts.max_tokens = def.max_tokens or MAX_TOKENS
            app.spawn(name, opts)
        end,
    }, { __index = app })
    if variant.team then
        if not gauntlet.team_start then error("team variants need modules/team.lua: run /team once to allow it", 0) end
        gauntlet.team_start(spawner, {
            layout = variant.team.layout, goal = def.prompt, counts = variant.team.counts, model = variant.model, models = variant.team.models,
            reasoning = variant.team.reasoning, board = variant.team.board, place = run.place,
        })
    else
        spawner.spawn("solo", {
            prompt = def.prompt, model = variant.model, reasoning = variant.reasoning,
            root = run.place.root, writable = run.place.writable, env = run.place.env, reads = run.place.reads,
        })
    end
    return run
end

-- Note what the agents have used so far.
local function measure(run, app)
    local sum = { requests = 0, failed = 0, prompt = 0, completion = 0, cost = 0, unpriced = 0 }
    run.agents = {}
    for _, a in ipairs(app.agents) do
        for key in pairs(sum) do sum[key] = sum[key] + a.usage[key] end
        run.agents[#run.agents + 1] = { name = a.name, model = a.model, usage = a.usage, error = a.error }
    end
    run.usage = sum
end

-- Why the agents' part of the run is over, or nil while it isn't.
local function finished(run, app, limits)
    local elapsed = os.time() - run.started
    if #app.agents == 0 then return elapsed > 5 and "agents gone" or nil end
    measure(run, app)
    if elapsed >= limits.minutes * 60 then return "time limit" end
    if limits.cost > 0 and run.usage.cost >= limits.cost then return "cost limit" end
    local quiet, failed = true, nil
    for _, a in ipairs(app.agents) do
        if a.status == "stopped" then
            -- A failed request: try again a few times (a rate limit, a hiccup).
            local tries = run.retries[a.name] or 0
            if tries < #RETRY_WAITS then
                quiet = false
                run.retry_at[a.name] = run.retry_at[a.name] or os.time() + RETRY_WAITS[tries + 1]
                if os.time() >= run.retry_at[a.name] then
                    run.retries[a.name], run.retry_at[a.name] = tries + 1, nil
                    app.resume(a.name)
                end
            else
                run.invalid = true
                failed = ("%s failed: %s"):format(a.name, a.error or "stopped")
            end
        elseif a.status ~= "idle" then
            quiet = false
        elseif (a.cut or a.silent) and run.nudges < MAX_NUDGES then
            quiet = false
            run.nudges = run.nudges + 1
            gauntlet.wake(a.name, a.cut and "Your reply was cut off at the output limit. Continue, in smaller steps: write long files in parts."
                or "Your last reply was empty. Continue with the task using your tools, or say that you are finished.")
        end
    end
    run.quiet = quiet and run.quiet + 1 or 0
    if run.quiet >= QUIET then return failed or "done" end
end

-- Score the check's output: `@key=value` lines, against the points in
-- def.checks ("1" earns them).
local function grade(def, output)
    local values = {}
    for key, value in output:gmatch("@([%w_]+)=([^\n]*)") do values[key] = value end
    local score, total, failed = 0, 0, {}
    for _, c in ipairs(def.checks) do
        total = total + c.points
        if values[c.key] == "1" then score = score + c.points else failed[#failed + 1] = c.key end
    end
    return math.floor(100 * score / total + 0.5), failed, values
end

local function record(def, run, output)
    local score, failed, values = grade(def, output)
    local result = {
        benchmark = def.name, variant = run.variant.name, models = models_of(run.variant), id = run.id, time = os.date("!%Y-%m-%dT%H:%M:%SZ", run.started),
        outcome = run.outcome, score = score, failed_checks = failed, values = values, lines = tonumber(values.lines) or 0,
        seconds = run.seconds, requests = run.usage.requests, failed_requests = run.usage.failed, prompt_tokens = run.usage.prompt,
        completion_tokens = run.usage.completion, tokens = run.usage.prompt + run.usage.completion, cost = run.usage.cost,
        unpriced = run.usage.unpriced, nudges = run.nudges, invalid = run.invalid, agents = run.agents,
    }
    -- An empty table would be written as {}.
    if #failed == 0 then result.failed_checks = nil end
    local line = gauntlet.json.encode(result)
    write_file(run.dir .. "/result.json", line .. "\n")
    write_file(run.dir .. "/check/output.txt", output)
    write_file(("%s/runs/%s/results.jsonl"):format(ROOT, def.name), line .. "\n", "a")
    return result
end

-- Keep what's worth keeping, drop the build output (hundreds of MB).
local function tidy(run)
    gauntlet.exec({ "cp", "-r", run.tmp .. "/check/.", run.dir .. "/check" })
    gauntlet.exec({ "rm", "-rf", run.tmp, run.dir .. "/project/target" })
end

-- Work through `queue` (variants), driven by a timer.
local function launch(app, def, queue, limits)
    sh("mkdir", "-p", ROOT .. "/runs/" .. def.name)
    os.remove(STOP)
    local n, run, phase, check_output = 0, nil, "next", nil

    local function finish(text)
        os.remove(STATE)
        os.remove(STOP)
        app.badge(nil)
        app.info(text)
        return false
    end

    local function leave_agents(a)
        for _, agent in ipairs(a.agents) do a.save_agent(agent.name, ("%s/agents/%s.json"):format(run.dir, agent.name)) end
        a.dismiss()
        gauntlet.board(nil)
        gauntlet.progress(nil)
    end

    local function step(a)
        local variant = run and run.variant.name or "starting"
        write_file(STATE, gauntlet.json.encode({ time = os.time(), benchmark = def.name, variant = variant, n = n, of = #queue, phase = phase, dir = run and run.dir, started = run and run.started }))
        if read_file(STOP) and phase ~= "checking" then
            if phase == "working" then
                leave_agents(a)
                tidy(run)
            end
            return finish(("benchmark %s stopped; the run in progress isn't recorded"):format(def.name))
        end
        if phase == "next" then
            if n == #queue then return finish(("benchmark %s finished\n%s"):format(def.name, report(def.name))) end
            n = n + 1
            run = nil
            run = start(a, def, queue[n], n)
            phase = "working"
            a.badge(("▣ %s %d/%d %s"):format(def.name, n, #queue, queue[n].name))
        elseif phase == "working" then
            local why = finished(run, a, limits)
            if not why then return end
            run.outcome, run.seconds = why, os.time() - run.started
            run.usage = run.usage or { requests = 0, failed = 0, prompt = 0, completion = 0, cost = 0, unpriced = 0 }
            if run.variant.team and a.data_dir then
                gauntlet.exec({ "cp", a.data_dir .. "/team/mail.jsonl", a.data_dir .. "/team/board.json", run.dir })
            end
            leave_agents(a)
            phase, check_output = "checking", nil
            a.info(("%s: %s after %s, checking the result"):format(run.variant.name, why, duration(run.seconds)))
            local place = run.place
            place.env.OUT = run.tmp .. "/check"
            a.bash("mkdir -p \"$OUT\"\n" .. def.script, {
                root = place.root, writable = place.writable, env = place.env, reads = place.reads, timeout = def.check_seconds or 900,
                done = function(output) check_output = output end,
            })
        elseif phase == "checking" and check_output then
            tidy(run)
            local r = record(def, run, check_output)
            a.info(("▣ %s %d/%d %s: score %d, %s, %s tokens, %s\nplay it (it's model-written code, run outside the sandbox): cd %s/project && cargo run --release")
                :format(def.name, n, #queue, r.variant, r.score, duration(r.seconds), tokens(r.tokens), money(r), run.dir))
            phase = "next"
        end
    end

    app.every(TICK, function(a)
        local ok, result = pcall(step, a)
        if ok then return result end
        if #a.agents > 0 and run then leave_agents(a) end
        return finish(("benchmark %s failed: %s"):format(def.name, tostring(result)))
    end)
    local names = {}
    for i, v in ipairs(queue) do names[i] = v.name end
    app.info(("benchmark %s: %d runs, one after another: %s\nat most %d min%s each · ctrl+t shows the agents · /benchmark status, stop")
        :format(def.name, #queue, table.concat(names, ", "), limits.minutes, limits.cost > 0 and (" and $%d"):format(limits.cost) or ""))
end

-- Why a benchmark can't start now, or nil.
local function blocked(app)
    local s = running()
    if s then return ("%s is already running (%s); /benchmark stop"):format(s.benchmark, s.variant) end
    if not app.agent then return "it needs the agent (gauntlet.agent in the config)" end
    if #app.agents > 0 then return "background agents are working: /team clear first" end
    local sandbox = type(gauntlet.agent) == "table" and gauntlet.agent.sandbox
    if sandbox == "podman" or sandbox == "vm" then return ("it doesn't support sandbox = %q"):format(sandbox) end
end

local function run(arg, app)
    local words = {}
    for w in arg:gmatch("%S+") do words[#words + 1] = w end
    local name = words[1]

    if not name then
        local lines = { "benchmarks (/benchmark <name> picks variants and starts):" }
        for _, d in ipairs(definitions()) do
            local ok, def = pcall(load_definition, d)
            lines[#lines + 1] = ("  %-12s %s"):format(d, ok and (def.description or "") or ("broken: " .. tostring(def)))
        end
        if #lines == 1 then lines[1] = "no benchmarks in " .. definitions_dir() end
        return app.info(table.concat(lines, "\n"))
    elseif name == "status" then
        local s = running()
        if not s then return app.info("no benchmark is running") end
        return app.info(("%s %d/%d: %s, %s%s\n%s"):format(s.benchmark, s.n, s.of, s.variant, s.phase,
            s.started and (" for " .. duration(os.time() - s.started)) or "", s.dir or ""))
    elseif name == "stop" then
        if not running() then return app.info("no benchmark is running") end
        write_file(STOP, "")
        return app.info("stopping the benchmark")
    elseif name == "report" then
        local out = {}
        for _, d in ipairs(words[2] and { words[2] } or definitions()) do out[#out + 1] = report(d) end
        return app.info(table.concat(out, "\n\n"))
    end

    local why = blocked(app)
    if why then return app.info("/benchmark: " .. why) end
    local def = load_definition(name)
    local variants, missing = usable(def, app)
    local by = {}
    for _, v in ipairs(variants) do by[v.name] = v end
    local limits = { minutes = def.minutes or 60, cost = def.cost or 5 }

    if words[2] then
        local queue = {}
        for i = 2, #words do
            queue[#queue + 1] = by[words[i]] or error(("no variant %s, or its models aren't in gauntlet.models"):format(words[i]), 0)
        end
        return launch(app, def, queue, limits)
    end
    if #variants == 0 then return app.info("/benchmark: none of the variants' models are in gauntlet.models") end

    local fields = {}
    for _, v in ipairs(variants) do
        fields[#fields + 1] = {
            name = v.name, choices = { "skip", "run" }, value = (v.hosted or v.optional) and "skip" or "run",
            hint = (v.hosted and "costs money · " or "") .. (v.description or table.concat(models_of(v), ", ")),
        }
    end
    fields[#fields + 1] = { name = "repeat", label = "runs of each", value = 1, min = 1, max = 20 }
    fields[#fields + 1] = { name = "minutes", label = "minutes per run", value = limits.minutes, min = 1, max = 600, hint = "stopped and checked as it is after this" }
    fields[#fields + 1] = { name = "cost", label = "dollars per run", value = limits.cost, min = 0, max = 500, hint = "the same, for models with a price (0: no limit)" }
    if #missing > 0 then app.info("not offered, their models aren't in gauntlet.models: " .. table.concat(missing, ", ")) end
    app.form({
        title = "benchmark: " .. name,
        fields = fields,
        submit = function(values)
            local queue = {}
            for _ = 1, values["repeat"] do
                for _, v in ipairs(variants) do
                    if values[v.name] == "run" then queue[#queue + 1] = v end
                end
            end
            if #queue == 0 then return app.info("/benchmark: no variant picked") end
            launch(app, def, queue, { minutes = values.minutes, cost = values.cost })
        end,
    })
end

gauntlet.command("benchmark", {
    usage = "/benchmark [<name> [variant ...] | status | stop | report [name]]",
    description = "agents build something (pacman), alone or as a team and on different models; compares the results",
    run = run,
})
