-- /team: agents that work on a plan together and email each other.
--! needs: files, exec
--
--   /team <steps>                  one agent per line (alt+enter between lines):
--                                    1. Write the parser in src/parse.rs
--                                    tests: Write tests for the parser   (name: step)
--                                    review@opus-5: Review it   (name@model: step)
--   /team scrum [goal]             a ready-made team: architect, scrummaster (runs the
--                                    task board), developer, tester and e2e (tries
--                                    the result by hand)
--   /team pair [goal]              a pair: senior (designs, plans, reviews; a strong
--                                    model that thinks) and junior (writes the code,
--                                    one step at a time; a small model with
--                                    thinking off or low)
--   /team research [question]      a research team: lead (splits the question into
--                                    sub-questions, writes research/REPORT.md),
--                                    researchers (search the web, write
--                                    research/notes/*.md with sources) and checkers
--                                    (verify each claim against the saved source).
--                                    They work in files under research/ and email
--                                    only pointers; research/web.sh (written when
--                                    the team starts) searches and fetches pages
--                                    through bash, so the sandbox's network rules
--                                    apply (gauntlet.agent.network)
--                                  All open a form: ←→ on `layout` switches between
--                                    them, then how many of each role (e.g. 4
--                                    developers: developer-1 .. developer-4; mail to
--                                    "developer" reaches all of them), then each
--                                    member's model and reasoning. Without a goal,
--                                    architect, senior or lead asks you for one
--   /team default [goal]           the layout in gauntlet.team_layout (else scrum)
--   /team                          with no team: /team default; else who's on the
--                                    team and the latest mail
--   /team board                    the task board (TODO, INPROGRESS, BLOCKED, DONE)
--   /team mail [name]              the mailbox (or one agent's mail)
--   /team say <name|all> <text>    email agents as "user"
--   /team model <name|all> <m>     run agents on model m (a gauntlet.models name),
--                                    or "chat" to follow the chat's model again
--   /team stop [name]              stop one agent or all
--   /team resume [name]            resume one agent (stopped or paused), or all stopped ones
--   /team clear                    stop and remove everyone, archive mailbox and board
--
-- Each agent gets the whole plan, its own step and two tools,
-- send_message(to, subject, body) and read_inbox(). Mail to an agent wakes it
-- with the message (even when idle); mail to "user" appears in your chat. The
-- mailbox is a JSON-lines file in gauntlet's data folder for this directory,
-- outside the project, so the sandboxed agents can't edit it. Agents run
-- without approvals (read-only when the chat is in plan mode); ctrl+t shows
-- them working.
--
-- A team with a step called scrummaster gets a task board (board.json next to
-- the mailbox): everyone can read_board(), but only the scrummaster changes it
-- (board_add, board_move). The others' board_move only emails it the change, so
-- their updates can't overwrite each other. DONE has to be earned: it's refused
-- unless the member changed a file or ran a command successfully since its last
-- DONE, and so is an email claiming a task is done that wasn't reported that
-- way (small models otherwise "complete" the whole board without doing anything).
-- The scrummaster gives each task story points (how much time it takes);
-- the Team view shows the points done / total under the agent list, and a
-- green check once every task is DONE.
-- How developers, testers and e2e testers treat it is the board mode, picked in
-- /team's form (default gauntlet.team_board or "follow"): follow (only their
-- board tasks, plus small direct requests; with no task they stop instead of
-- exploring), strict (board tasks only; other requests are sent back through
-- the scrummaster, except the user's) or ignore (tracking only, free hand).
--
-- Agents follow the chat's model unless they have their own: name@model in a
-- plan, gauntlet.team_models for the layouts' roles (e.g. { architect =
-- "opus-5", developer = "sonnet-5", tester = "haiku-4.5" }), or /team model.
-- The same form sets each member's reasoning level (default: the server's own;
-- off, low, high), with defaults from gauntlet.team_reasoning (e.g.
-- { architect = "high", e2e = "off" }); the pair's are high for senior and off
-- for junior unless set there.

local function team_dir(app)
    return (app.data_dir or (app.cwd .. "/.gauntlet")) .. "/team"
end

local function mailbox(dir)
    return dir .. "/mail.jsonl"
end

local function post_mail(dir, msg)
    gauntlet.exec({ "mkdir", "-p", dir })
    msg.time = os.date("%H:%M:%S")
    local f = assert(io.open(mailbox(dir), "a"))
    f:write(gauntlet.json.encode(msg), "\n")
    f:close()
end

local function read_mail(dir)
    local list = {}
    local f = io.open(mailbox(dir), "r")
    if not f then return list end
    for line in f:lines() do
        local ok, m = pcall(gauntlet.json.decode, line)
        if ok and type(m) == "table" then list[#list + 1] = m end
    end
    f:close()
    return list
end

-- The task board: { next_id, tasks = { { id, title, owner, points, state, notes, updated } } }
-- in board.json. Only the scrummaster's tools write it; the others report
-- state changes to it by email, so their updates can't overwrite each other.
-- `points` are story points, the scrummaster's estimate of how much time a
-- task takes; the Team view shows the DONE share as a progress bar.
local STATES = { "TODO", "INPROGRESS", "BLOCKED", "DONE" }
local SCRUM = "scrummaster"

local function board_path(dir)
    return dir .. "/board.json"
end

local function read_board(dir)
    local f = io.open(board_path(dir), "r")
    if not f then return { next_id = 1, tasks = {} } end
    local text = f:read("a")
    f:close()
    local ok, b = pcall(gauntlet.json.decode, text)
    if not ok or type(b) ~= "table" then return { next_id = 1, tasks = {} } end
    b.tasks = type(b.tasks) == "table" and b.tasks or {}
    b.next_id = b.next_id or (#b.tasks + 1)
    return b
end

local function write_board(dir, b)
    gauntlet.exec({ "mkdir", "-p", dir })
    -- Write a temp file and rename it, so a reader never sees half a board.
    local tmp = board_path(dir) .. ".tmp"
    local f = assert(io.open(tmp, "w"))
    f:write(gauntlet.json.encode(b))
    f:close()
    assert(os.rename(tmp, board_path(dir)))
end

-- Story points a task counts for (tasks from before points count as 1).
local function points_of(t)
    return type(t.points) == "number" and math.tointeger(t.points) or 1
end

local POINTS_HINT = "story points: your estimate of how much time it takes, on 1, 2, 3, 5, 8, 13 (1: a few minutes, a one-line change; 3: an hour-ish, a function or two; 8: most of a day, several files; 13: too big, split it)"

local function parse_points(v)
    local n = tonumber(v)
    n = n and math.tointeger(n)
    if not n or n < 1 or n > 100 then return nil end
    return n
end

local function find_task(b, id)
    id = tonumber(tostring(id or ""):match("%d+"))
    for _, t in ipairs(b.tasks) do
        if t.id == id then return t end
    end
    return nil, id
end

-- How the members who take board tasks (developers, testers, e2e testers) treat
-- the board; chosen in /team's form (gauntlet.team_board sets the default).
-- `member` goes into their system prompt, `scrum` into the scrummaster's.
local BOARD_MODES = { "follow", "strict", "ignore" }
local BOARD_RULES = {
    follow = {
        member = "Board mode: follow. Work only on tasks assigned to you on the board. Whenever you're woken, check read_board() first; if nothing is assigned to you, say so in one line and stop (no exploring or coding \"just in case\") - you'll be woken when there's work. You may also act on small direct requests from teammates or user (e.g. a bug report on your task), but tell " .. SCRUM .. " what you took on so it can track it.",
        scrum = "Board mode: follow. Members work only on board tasks, plus small direct requests from teammates (they tell you about those; add them to the board if they\x27re real work). Make sure everyone with work to do has a task, and tell members with nothing to do that they can rest.",
    },
    strict = {
        member = "Board mode: strict. Work only on tasks assigned to you on the board; nothing else. Whenever you're woken, check read_board() first; if nothing is assigned to you, say so in one line and stop (no exploring or coding \"just in case\"). If a teammate asks you to do something that isn't one of your board tasks, don't do it: reply that it needs to go through " .. SCRUM .. " (who can add it as a task), then stop. Send bug reports and requests for work to " .. SCRUM .. ", not to the teammate. Only messages from user may override this.",
        scrum = "Board mode: strict. Members do nothing but their board tasks, so every piece of work, including fixes for reported bugs, must become a task assigned to someone. Bug reports and requests come to you; turn each into a task (or decline it), and tell the owner its id.",
    },
    ignore = {
        member = "Board mode: ignore. The board is for tracking only: work on your part of the plan as you see fit, without waiting for tasks. Still report state changes of any tasks you do have to " .. SCRUM .. ".",
        scrum = "Board mode: ignore. Members work on their parts freely; keep the board as a record of what they report, and fill in tasks for work they mention.",
    },
}

-- Story points: (done, total), counting DONE tasks as done.
local function points(b)
    local done, total = 0, 0
    for _, t in ipairs(b.tasks) do
        total = total + points_of(t)
        if t.state == "DONE" then done = done + points_of(t) end
    end
    return done, total
end

local function format_board(b)
    if #b.tasks == 0 then return "the board is empty" .. (b.mode and (" (mode: " .. b.mode .. ")") or "") end
    local done, total = points(b)
    local out = { b.mode and ("mode: " .. b.mode) or nil, ("story points: %d/%d done"):format(done, total) }
    for _, state in ipairs(STATES) do
        local lines = {}
        for _, t in ipairs(b.tasks) do
            if t.state == state then
                local notes = type(t.notes) == "table" and t.notes or {}
                local last = notes[#notes]
                lines[#lines + 1] = ("  #%d [%s] %s (%d pts)%s"):format(t.id, t.owner, t.title, points_of(t), last and (" — " .. last) or "")
            end
        end
        out[#out + 1] = ("%s (%d)"):format(state, #lines)
        for _, l in ipairs(lines) do out[#out + 1] = l end
    end
    return table.concat(out, "\n")
end

-- Show the board in the Team view: one column per state, each task as
-- "#id title" with its owner, points and latest note on a second line, and
-- the story points done so far as the view's progress bar.
local function show_board(dir)
    local b = read_board(dir)
    local columns = {}
    for _, state in ipairs(STATES) do
        local items = {}
        for _, t in ipairs(b.tasks) do
            if t.state == state then
                local notes = type(t.notes) == "table" and t.notes or {}
                local last = notes[#notes]
                items[#items + 1] = ("#%d %s\n%s · %d pts%s"):format(t.id, t.title, t.owner, points_of(t), last and (" — " .. last) or "")
            end
        end
        columns[#columns + 1] = { title = state, items = items }
    end
    gauntlet.board(columns)
    -- The clock runs from the team's start (the architect's prompt) until every
    -- story point is done; new work after that starts it again.
    local done, total = points(b)
    local complete = total > 0 and done >= total
    if b.started and complete ~= (b.finished ~= nil) then
        b.finished = complete and os.time() or nil
        write_board(dir, b)
    end
    if #b.tasks == 0 and not b.started then
        gauntlet.progress(nil)
    else
        gauntlet.progress(done, total, "story points", { started = b.started, finished = b.finished })
    end
end

-- "board: 2 todo · 1 inprogress · 0 blocked · 3 done · 8/21 points", or nil without tasks.
local function board_counts(b)
    if #b.tasks == 0 then return nil end
    local parts = {}
    for _, state in ipairs(STATES) do
        local n = 0
        for _, t in ipairs(b.tasks) do
            if t.state == state then n = n + 1 end
        end
        parts[#parts + 1] = ("%d %s"):format(n, state:lower())
    end
    parts[#parts + 1] = ("%d/%d points"):format(points(b))
    return "board: " .. table.concat(parts, " · ")
end

local function has(list, x)
    for _, v in ipairs(list) do
        if v == x then return true end
    end
    return false
end

-- Roles with several members (developer-1, developer-2, ...): mail to the
-- role name reaches all of them.
local function groups_of(names)
    local groups = {}
    for _, n in ipairs(names) do
        local role = n:match("^(%a[%w_]*)%-%d+$")
        if role and not has(names, role) then
            groups[role] = groups[role] or {}
            table.insert(groups[role], n)
        end
    end
    return groups
end

local function group_names(groups)
    local list = {}
    for g in pairs(groups) do list[#list + 1] = g end
    table.sort(list)
    return list
end

local function format_mail(m)
    return ("[%s] %s → %s: %s\n%s"):format(m.time or "", m.from, m.to, m.subject, m.body)
end

-- Store a message and hand it to its recipients. Returns how many got it.
local function deliver(dir, names, from, to, subject, body)
    local recipients = {}
    if to == "all" then
        for _, n in ipairs(names) do
            if n ~= from then recipients[#recipients + 1] = n end
        end
    elseif groups_of(names)[to] then
        for _, n in ipairs(groups_of(names)[to]) do
            if n ~= from then recipients[#recipients + 1] = n end
        end
    else
        recipients = { to }
    end
    post_mail(dir, { from = from, to = to, subject = subject, body = body })
    for _, r in ipairs(recipients) do
        if r == "user" then
            gauntlet.post(("📧 %s → you: %s\n%s"):format(from, subject, body))
        else
            gauntlet.wake(r, ("📧 New message from %s\nSubject: %s\n\n%s\n\n(Reply with send_message if needed.)")
                :format(from, subject, body))
        end
    end
    return #recipients
end

-- "in progress" → "INPROGRESS"; nil if it isn't a state.
local function parse_state(v)
    local state = tostring(v or ""):upper():gsub("[%s_%-]", "")
    return has(STATES, state) and state or nil
end

-- Which of the tasks `mine` (unfinished ones) a text says are done: the ids in
-- sentences like "I've completed task #2", or all for "all 8 tasks are complete".
-- Sentences about later ("when #2 is done") or the opposite ("#2 isn't done") don't count.
local DONE_WORDS = { "done", "complete", "completed", "finished", "implemented" }
local NOT_YET = { "when", "once", "after", "until", "before", "if", "not" }
local function claimed_done(text, mine)
    local claimed = {}
    for line in (text:lower():gsub("[%.!%?;]%s", "\n") .. "\n"):gmatch("(.-)\n") do
        local function any(words)
            for _, w in ipairs(words) do
                if line:find("%f[%w]" .. w .. "%f[%W]") then return true end
            end
            return false
        end
        if (any(DONE_WORDS) or line:find("✅", 1, true)) and not any(NOT_YET) and not line:find("n['’]t%f[%W]") and not line:find("n’t", 1, true) then
            local all = line:find("%f[%w]all%f[%W].-%f[%w]tasks%f[%W]") ~= nil
            local ids = {}
            for id in line:gmatch("#(%d+)") do ids[tonumber(id)] = true end
            for id in line:gmatch("%f[%w]task%s+(%d+)") do ids[tonumber(id)] = true end
            for _, t in ipairs(mine) do
                if (all or ids[t.id]) and not has(claimed, t) then claimed[#claimed + 1] = t end
            end
        end
    end
    return claimed
end

-- send_message / read_inbox for agent `me`, plus the board tools when the
-- team has a scrummaster: read_board for everyone, board_add / board_move for
-- the scrummaster, and for the others a board_move that asks it by email. (The
-- plan they all see names board_move, so small models call it whether or not
-- they have it.) `told` is the team's: task states reported to the scrummaster
-- that aren't on the board yet (id → state).
local function tools_for(me, names, dir, told)
    local valid = { all = true, user = true }
    for _, n in ipairs(names) do valid[n] = true end
    local groups = groups_of(names)
    for g in pairs(groups) do valid[g] = true end
    local everyone = table.concat(names, ", ") .. (next(groups) and (", " .. table.concat(group_names(groups), ", ")) or "")
    local my_group = me:match("^(%a[%w_]*)%-%d+$")

    -- File changes + commands at the last DONE, and how many claims were refused since.
    local counted, refused = { changes = 0, commands = 0 }, 0
    -- My tasks that are neither DONE nor reported DONE.
    local function unfinished(b)
        local mine = {}
        for _, t in ipairs(b.tasks) do
            if t.owner == me and (told[t.id] or t.state) ~= "DONE" then mine[#mine + 1] = t end
        end
        return mine
    end
    local function refuse(text)
        refused = refused + 1
        if refused == 5 then
            gauntlet.post(("⚠ %s keeps reporting tasks as done without doing them (5 reports refused); a bigger model may be needed (/team model %s <m>)"):format(me, me))
        end
        return "error: " .. text
    end

    local tools = {
        {
            name = "send_message",
            description = "Email a teammate (by name), \"all\" teammates, or \"user\" (the human lead). It's delivered right away.",
            parameters = {
                type = "object",
                properties = {
                    to = { type = "string", description = "a teammate's name, a role with several members (e.g. \"developer\" for all developers), \"all\" or \"user\"" },
                    subject = { type = "string" },
                    body = { type = "string" },
                },
                required = { "to", "subject", "body" },
            },
            handler = function(args)
                if type(args) ~= "table" then return "error: send JSON arguments: {\"to\", \"subject\", \"body\"}" end
                local to = args.to or ""
                if to == me then return "error: that's you; send to a teammate, \"all\" or \"user\"" end
                if not valid[to] then
                    return ("error: unknown recipient '%s'; send to one of: %s, all, user"):format(to, everyone)
                end
                if me ~= SCRUM and has(names, SCRUM) then
                    local text = tostring(args.subject or "") .. "\n" .. tostring(args.body or "")
                    local t = claimed_done(text, unfinished(read_board(dir)))[1]
                    if t then
                        return refuse(("not sent: it says #%d is done, but you haven't reported it DONE. Do the work for #%d (%s) with your tools first, then call board_move(%d, \"DONE\", note); that tells %s, no email needed."):format(t.id, t.id, t.title, t.id, SCRUM))
                    end
                end
                local n = deliver(dir, names, me, to, args.subject or "(no subject)", args.body or "")
                return (to == "all" or groups[to]) and ("sent to %d teammates"):format(n) or ("sent to " .. to)
            end,
        },
        {
            name = "read_inbox",
            description = "Your mail so far, oldest first (what you received and sent).",
            handler = function()
                local out = {}
                for _, m in ipairs(read_mail(dir)) do
                    local to_me = m.to == me or ((m.to == "all" or (my_group and m.to == my_group)) and m.from ~= me)
                    if to_me or m.from == me then out[#out + 1] = format_mail(m) end
                end
                return #out == 0 and "no mail yet" or table.concat(out, "\n\n")
            end,
        },
    }
    if not has(names, SCRUM) then return tools end
    tools[#tools + 1] = {
        name = "read_board",
        description = "The team's task board (TODO, INPROGRESS, BLOCKED, DONE) with task ids and owners. Only " .. SCRUM .. " changes it.",
        handler = function() return format_board(read_board(dir)) end,
    }
    if me ~= SCRUM then
        tools[#tools + 1] = {
            name = "board_move",
            description = "Report that a task changed state (TODO, INPROGRESS, BLOCKED or DONE): emails " .. SCRUM .. ", who updates the board. Don't also send_message about it. DONE is only accepted after you did the work with your tools.",
            parameters = {
                type = "object",
                properties = {
                    id = { type = "integer" },
                    state = { type = "string", enum = STATES },
                    note = { type = "string", description = "what you did (files, how to run it), or why it's blocked" },
                },
                required = { "id", "state" },
            },
            handler = function(args, _, work)
                if type(args) ~= "table" then return "error: send {\"id\", \"state\", \"note\"?}" end
                local state = parse_state(args.state)
                if not state then return "error: state must be one of " .. table.concat(STATES, ", ") end
                local b = read_board(dir)
                local t, id = find_task(b, args.id)
                if not t then return ("error: unknown task #%s (read_board lists them)"):format(id or tostring(args.id)) end
                -- Reported DONE, sent back by email and worked on since: that's a new report.
                local again = state == "DONE" and work and work.changes + work.commands > counted.changes + counted.commands
                if told[t.id] == state and not again then return ("you already reported #%d as %s; %s will update the board"):format(t.id, state, SCRUM) end
                if not told[t.id] and t.state == state then return ("#%d is already %s on the board"):format(t.id, state) end
                local change = ("#%d → %s"):format(t.id, state)
                local note = type(args.note) == "string" and args.note ~= "" and (": " .. args.note) or ""
                if state == "DONE" then
                    if t.owner ~= me then return ("error: #%d is %s's task; only %s reports it DONE"):format(t.id, t.owner, t.owner) end
                    -- `work` is nil in plan mode, where nothing can be changed or run.
                    if work then
                        local changes, commands = work.changes - counted.changes, work.commands - counted.commands
                        if changes + commands == 0 then
                            return refuse(("#%d isn't done: you changed no file and ran no command successfully since your last DONE (or since you started). Do the task now (%s): write or edit the files, then build or test with bash. If earlier work already covers it, run a command that shows that. Then report DONE."):format(t.id, t.title))
                        end
                        counted, refused = work, 0
                        note = note .. ("\n[counted by gauntlet since %s's last DONE: %d file changes, %d successful commands]"):format(me, changes, commands)
                    end
                end
                deliver(dir, names, me, SCRUM, change, change .. note)
                told[t.id] = state
                local reply = ("reported %s to %s, who updates the board"):format(change, SCRUM)
                if state == "INPROGRESS" then
                    return reply .. ("; now do #%d with your tools (write/edit the files, build or test with bash), and report DONE only after that"):format(t.id)
                elseif state == "DONE" then
                    local nxt = unfinished(b)[1]
                    return reply .. (nxt and ("; your next task is #%d %s: report it INPROGRESS, then do it (or stop if it has to wait for a teammate)"):format(nxt.id, nxt.title) or "; that was your last task")
                end
                return reply
            end,
        }
        return tools
    end
    tools[#tools + 1] = {
        name = "board_add",
        description = "Add a task to the board in TODO, with its story points (how much time it takes). Returns its id.",
        parameters = {
            type = "object",
            properties = {
                title = { type = "string", description = "short, e.g. \"Parse the --version flag\"" },
                owner = { type = "string", description = "the teammate who does it" },
                points = { type = "integer", description = POINTS_HINT },
                details = { type = "string", description = "optional: what done means, files" },
            },
            required = { "title", "owner", "points" },
        },
        handler = function(args)
            if type(args) ~= "table" or not args.title or args.title == "" then return "error: send {\"title\", \"owner\", \"points\", \"details\"?}" end
            if not has(names, args.owner) or args.owner == SCRUM then
                return ("error: owner must be a teammate who does the work: %s"):format(table.concat(names, ", "))
            end
            local estimate = parse_points(args.points)
            if not estimate then return "error: points must be a whole number from 1 to 100 (" .. POINTS_HINT .. ")" end
            local b = read_board(dir)
            local t = { id = b.next_id, title = args.title, owner = args.owner, points = estimate, state = "TODO", notes = {}, updated = os.date("%H:%M:%S") }
            if args.details and args.details ~= "" then t.notes[1] = args.details end
            b.tasks[#b.tasks + 1] = t
            b.next_id = b.next_id + 1
            write_board(dir, b)
            show_board(dir)
            return ("added #%d [%s] %s (%d pts)"):format(t.id, t.owner, t.title, estimate)
        end,
    }
    tools[#tools + 1] = {
        name = "board_move",
        description = "Move a task to TODO, INPROGRESS, BLOCKED or DONE, with an optional note (why it's blocked, what was done) and, if it turned out bigger or smaller than estimated, new story points.",
        parameters = {
            type = "object",
            properties = {
                id = { type = "integer" },
                state = { type = "string", enum = STATES },
                note = { type = "string" },
                points = { type = "integer", description = "optional re-estimate; " .. POINTS_HINT },
            },
            required = { "id", "state" },
        },
        handler = function(args)
            if type(args) ~= "table" then return "error: send {\"id\", \"state\", \"note\"?, \"points\"?}" end
            local state = parse_state(args.state)
            if not state then return "error: state must be one of " .. table.concat(STATES, ", ") end
            local estimate = args.points ~= nil and parse_points(args.points)
            if estimate == nil then return "error: points must be a whole number from 1 to 100" end
            local b = read_board(dir)
            local t, id = find_task(b, args.id)
            if not t then return ("error: unknown task #%s (read_board lists them)"):format(id or tostring(args.id)) end
            local from = t.state
            t.state, t.updated = state, os.date("%H:%M:%S")
            -- The report has arrived, or the task is reopened and has to be reported again.
            if told[t.id] == state or from == "DONE" then told[t.id] = nil end
            if estimate then t.points = estimate end
            t.notes = type(t.notes) == "table" and t.notes or {}
            if args.note and args.note ~= "" then t.notes[#t.notes + 1] = args.note end
            write_board(dir, b)
            show_board(dir)
            return ("#%d %s → %s (%d/%d points done)"):format(t.id, from, state, points(b))
        end,
    }
    return tools
end

-- Groups (roles with several members), and for such a member, how to share
-- the work with the others.
local function group_note(me, names)
    local groups = groups_of(names)
    if not next(groups) then return "" end
    local parts = {}
    for _, g in ipairs(group_names(groups)) do
        parts[#parts + 1] = ("\"%s\" = %s"):format(g, table.concat(groups[g], ", "))
    end
    local note = "\nGroups: " .. table.concat(parts, "; ") .. " (mail to a group name reaches all of its members)."
    local mine = me:match("^(%a[%w_]*)%-%d+$")
    if mine and groups[mine] then
        note = note .. ("\nYou're one of %d %ss: do the tasks assigned to you by name, and agree with the other %ss before editing a file one of them is working on."):format(#groups[mine], mine, mine)
    end
    return note
end

-- The board mode's line for a step of a layout (none for hand-written plans,
-- the architect, or a team without a scrummaster).
local function board_rule(step, names)
    local rules = step.board_mode and BOARD_RULES[step.board_mode]
    if not rules or not has(names, SCRUM) then return "" end
    if step.name == SCRUM then return "\n" .. rules.scrum end
    return step.on_board and ("\n" .. rules.member) or ""
end

-- How the members hand work over, unless their layout has its own `flow`.
local FLOW = "Work only on your part; don't redo teammates' parts. If your part needs a teammate's work first, say so in one line and stop: you'll be woken when their email arrives. When your part is done, email the teammates whose steps depend on it (what you did, which files) and send \"user\" a short summary. Then stop."

local function system_for(k, step, names, plan)
    local others = {}
    for _, n in ipairs(names) do
        if n ~= step.name then others[#others + 1] = n end
    end
    return ([[You are "%s", one of %d agents working together as a team on this plan:
%s
Your part is step %d: %s
Teammates: %s.
Coordinate by email: send_message(to, subject, body) with `to` = a teammate's name, "all", or "user" (the human lead); read_inbox() shows your mail. New mail is delivered to you automatically as a message, even when you're idle.
%s]])
        :format(step.name, #names, plan, k, step.task, #others > 0 and table.concat(others, ", ") or "none", step.flow or FLOW)
    .. (step.waits and ("\nYou begin when %s emails you; that email is your go-ahead. Until then, don't start your part (no reading around or testing on your own)."):format(step.waits) or "")
        .. group_note(step.name, names)
        .. ((has(names, SCRUM) and step.name ~= SCRUM) and ("\nThe task board is owned by %s: read_board() shows it, but only %s changes it. Whenever one of your tasks changes state, call board_move(id, state, note), which emails the change to %s (INPROGRESS when you start, DONE with what you did, BLOCKED with why); don't assume a change is on the board until it's confirmed. Take one task at a time: INPROGRESS, do the work with your tools (files, bash), DONE, then the next. Saying a task is done doesn't do it: DONE is refused if you changed no file and ran no command for it."):format(SCRUM, SCRUM, SCRUM)
            .. (step.board_mode ~= "strict" and " Discuss details (bugs, how to run things) directly with the teammate concerned." or "") or "")
        .. board_rule(step, names)
        .. (step.rules and ("\n" .. step.rules) or "")
end

-- One step per non-empty line; "1." / "-" prefixes are dropped, "name: task"
-- names the agent (otherwise step1, step2, ...) and "name@model: task" also
-- puts it on a model from gauntlet.models (otherwise it follows the chat's).
local function parse_steps(arg)
    local steps, seen = {}, {}
    for line in (arg .. "\n"):gmatch("(.-)\n") do
        line = line:gsub("^%s*[%-%*]%s+", ""):gsub("^%s*%d+[%.%)]%s*", ""):match("^%s*(.-)%s*$")
        if line ~= "" then
            local name, model, task = line:match("^(%a[%w_%-]*)@([^%s:]+):%s+(.+)$")
            if not name then
                name, task = line:match("^(%a[%w_%-]*):%s+(.+)$")
            end
            if not name or #name > 20 then name, model, task = nil, nil, line end
            steps[#steps + 1] = { name = name and name:lower(), model = model, task = task }
        end
    end
    for k, s in ipairs(steps) do
        s.name = s.name or ("step" .. k)
        if seen[s.name] then return nil, "two steps are called " .. s.name end
        seen[s.name] = true
    end
    return steps
end


-- The research layout: a lead splits a question into sub-questions,
-- researchers search the web and write what they find, with sources, into
-- files under research/, and checkers verify the claims against the saved
-- sources. The substance lives in those files; emails only say which file
-- changed. Web access is research/web.sh (written there when the team starts),
-- which runs through bash, so it obeys the sandbox's network rules.
local RESEARCH = "research"
local WEB_SH = [==[
#!/usr/bin/env bash
# The research team's web access, through bash (so it stays inside the agent's
# sandbox and its network rules). Needs only curl and awk.
#
#   web.sh search <query...>        numbered results: title, URL, snippet
#   web.sh fetch <url> [from [n]]   the page as text, saved under sources/ next to
#                                   this script; prints lines from..from+n-1
#                                   (default 1, 150) and the saved file's path
#   web.sh show <file> [from [n]]   more lines of a saved page
#   web.sh text < page.html          HTML (e.g. a local file) as text
set -u
here=$(cd "$(dirname "$0")" && pwd)
ua='Mozilla/5.0 (X11; Linux x86_64) gauntlet-research'

# HTML on stdin → readable text: drop scripts, styles and tags, decode the
# common entities, keep links as "text <url>", drop blank lines.
to_text() {
    awk '
    BEGIN { RS = "\001" }
    {
        s = $0
        gsub(/\r/, "", s)
        gsub(/<!--([^-]|-[^-])*-->/, "", s)
        while (match(tolower(s), /<(script|style|noscript|svg|head)[ >]/)) {
            p = RSTART
            tag = tolower(substr(s, p + 1, RLENGTH - 2))
            rest = substr(s, p)
            if (!match(tolower(rest), "</" tag ">")) { s = substr(s, 1, p - 1); break }
            s = substr(s, 1, p - 1) substr(rest, RSTART + RLENGTH)
        }
        out = ""
        while (match(s, /<[Aa][ \t\n][^>]*[Hh][Rr][Ee][Ff]="https?:[^"]*"[^>]*>/)) {
            a = substr(s, RSTART, RLENGTH)
            out = out substr(s, 1, RSTART - 1)
            s = substr(s, RSTART + RLENGTH)
            match(a, /"https?:[^"]*"/)
            url = substr(a, RSTART + 1, RLENGTH - 2)
            if (!match(s, /<\/[Aa]>/)) continue
            label = substr(s, 1, RSTART - 1)
            s = substr(s, RSTART + RLENGTH)
            bare = label; gsub(/<[^>]*>|[ \t\n]/, "", bare)
            out = out label (bare == "" ? "" : " \003" url "\004")
        }
        s = out s
        gsub(/<\/?(p|div|br|li|tr|h[1-6]|section|article|pre|blockquote|table|ul|ol|dd|dt)[^>]*>/, "\n", s)
        gsub(/<\/?(P|DIV|BR|LI|TR|H[1-6])[^>]*>/, "\n", s)
        gsub(/<[^>]*>/, "", s)
        gsub(/\003/, "<", s); gsub(/\004/, ">", s)
        gsub(/&nbsp;/, " ", s); gsub(/&lt;/, "<", s); gsub(/&gt;/, ">", s)
        gsub(/&quot;/, "\"", s); gsub(/&#39;|&#x27;|&apos;|&rsquo;|&lsquo;/, "\x27", s)
        gsub(/&ldquo;|&rdquo;/, "\"", s); gsub(/&mdash;/, "—", s); gsub(/&ndash;/, "–", s)
        gsub(/&amp;/, "\\&", s)
        n = split(s, lines, "\n")
        for (i = 1; i <= n; i++) {
            l = lines[i]
            gsub(/[ \t]+/, " ", l); sub(/^ /, "", l); sub(/ $/, "", l)
            if (l != "") print l
        }
    }'
}

urldecode() { local s=${1//+/ }; printf '%b' "${s//%/\\x}"; }
urlencode() {
    local s=$1 out= c i
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $c in [a-zA-Z0-9.~_-]) out+=$c ;; ' ') out+=+ ;; *) out+=$(printf '%%%02X' "'$c") ;; esac
    done
    printf '%s' "$out"
}

show() {
    local file=$1 from=${2:-1} n=${3:-150} total
    total=$(wc -l < "$file")
    sed -n "${from},$((from + n - 1))p" "$file"
    if (( from + n - 1 < total )); then
        echo "--- lines $from-$((from + n - 1)) of $total; more: $0 show ${file#"$PWD"/} $((from + n))"
    else
        echo "--- end ($total lines)"
    fi
}

case ${1:-} in
search)
    shift
    [ $# -gt 0 ] || { echo "usage: $0 search <query>"; exit 2; }
    html=$(curl -sSL --max-time 20 -A "$ua" "https://lite.duckduckgo.com/lite/?q=$(urlencode "$*")") || { echo "search failed (no network?)"; exit 1; }
    # Each result: a result-link anchor (title, redirect URL) then a result-snippet cell.
    printf '%s' "$html" | tr '\n' ' ' | sed 's/<a /\n<a /g; s/<td class=.result-snippet.>/\nSNIPPET:/g' | awk '
        /class=.result-link./ {
            if (match($0, /uddg=[^&"]*/)) url = substr($0, RSTART + 5, RLENGTH - 5); else url = ""
            t = $0; sub(/^[^>]*>/, "", t); sub(/<.*/, "", t)
            k++; print k ". " t; print "   URL " url; next
        }
        /^SNIPPET:/ { s = $0; sub(/^SNIPPET:/, "", s); sub(/<\/td>.*/, "", s); gsub(/<[^>]*>/, "", s); gsub(/  +/, " ", s); print "   " s; print "" }
        END { if (!k) print "no results (or the search page changed)" }
    ' | while IFS= read -r line; do
        if [[ $line == "   URL "* ]]; then printf '   %s\n' "$(urldecode "${line#   URL }")"; else
            line=${line//&amp;/&}; line=${line//&lt;/<}; line=${line//&gt;/>}; line=${line//&#x27;/\'}; line=${line//&quot;/\"}; printf '%s\n' "$line"; fi
    done
    ;;
fetch)
    url=${2:-}
    [[ $url == http://* || $url == https://* ]] || { echo "usage: $0 fetch <http(s) url> [from [n]]"; exit 2; }
    mkdir -p "$here/sources"
    name=$(printf '%s' "$url" | sed -E 's#^https?://##; s#[^A-Za-z0-9._-]+#_#g' | cut -c1-80)
    file="$here/sources/$name.txt"
    tmp=$(mktemp)
    meta=$(curl -sSL --max-time 30 --max-filesize 20000000 -A "$ua" -o "$tmp" -w '%{http_code} %{content_type}' "$url") || { echo "fetch failed: $url"; rm -f "$tmp"; exit 1; }
    code=${meta%% *} type=${meta#* }
    {
        printf 'Source: %s\nFetched: %s (HTTP %s)\n\n' "$url" "$(date -u +%Y-%m-%dT%H:%MZ)" "$code"
        case $type in
        *html*|'') to_text < "$tmp" ;;
        text/*|*json*|*xml*) cat "$tmp" ;;
        *) echo "(not text: $type; $(wc -c < "$tmp") bytes)" ;;
        esac
    } > "$file"
    rm -f "$tmp"
    [[ $code == 2* ]] || echo "warning: HTTP $code (an error page?)"
    echo "saved: ${file#"$PWD"/}"
    show "$file" "${3:-1}" "${4:-150}"
    ;;
text)
    to_text
    ;;
show)
    [ -f "${2:-}" ] || { echo "usage: $0 show <saved file> [from [n]]"; exit 2; }
    show "$2" "${3:-1}" "${4:-150}"
    ;;
*)
    sed -n '2,11p' "$0"
    exit 2
    ;;
esac
]==]

-- Write research/web.sh into the team's project (once per start, so a newer
-- gauntlet updates it) and make it executable.
local function install_web(app, step)
    local root = (step.place and step.place.root) or app.root or app.cwd
    local dir = root .. "/" .. RESEARCH
    gauntlet.exec({ "mkdir", "-p", dir .. "/notes", dir .. "/sources", dir .. "/checks" })
    local f = assert(io.open(dir .. "/web.sh", "w"))
    f:write(WEB_SH)
    f:close()
    gauntlet.exec({ "chmod", "+x", dir .. "/web.sh" })
end

local RESEARCH_FLOW = [[The research lives in files under research/, not in email:
  research/QUESTION.md       the question and its sub-questions, each with its owner and notes file (lead writes it)
  research/notes/<topic>.md  the findings for one sub-question, with sources (only its owner writes it)
  research/sources/          web pages saved as text by web.sh fetch; cite these
  research/checks/<topic>.md a checker's verdict on each claim of notes/<topic>.md
  research/REPORT.md         the final answer (lead writes it)
Every file has one writer. Don't edit a teammate's file: write your own and email them.
An email is a pointer, two or three lines: which file changed, the one-line gist, and what you want from the recipient. Never paste findings into an email; the reader opens the file.
The web, through bash:
  research/web.sh search <query>        results: title, URL, snippet
  research/web.sh fetch <url>           saves the page as text in research/sources/ and prints its first 150 lines
  research/web.sh show <file> <line>    reads a saved page further; rg -n <word> research/sources/<file> finds the part you need
A search snippet isn't a source: fetch the page and read the relevant part before citing it. If web.sh reports no network, email user once (the sandbox may block it: gauntlet.agent.network) and stop.
When your part is done, email whoever waits on it, then stop: new mail wakes you.]]


-- Ready-made teams: /team <layout> <goal>. Each role is { name, task, waits,
-- min, max, hint, rules, prompt, reasoning } (`rules` goes into that member's system prompt
-- only; `prompt` names a file in prompts/team/ that's used instead, see role_prompt;
-- `reasoning` is its default level), and a layout's `flow` replaces FLOW: /team asks how many of each to start (min..max, see
-- start_layout), and a role with several members becomes name-1, name-2, ...;
-- the goal is put at the top of the plan every agent sees. A step with `waits`
-- starts idle and begins when that teammate's email wakes it, so it can't
-- jump ahead (e.g. test the wrong thing before there is anything to test).
local LAYOUTS = {
    scrum = {
        { "architect", "Work out how to reach the goal: read the relevant code, then decide the design (files to change, interfaces, behaviour, and the UI if there is one). Email it, with the goal and where the work happens (files, directories), to scrummaster, who turns it into tasks, and to developer for context. Don't write the code yourself.", min = 1, max = 1, hint = "works out the design" },
        { "scrummaster", "Run the task board. From architect's design, add small tasks with board_add, each owned by the teammate who does it (developer builds, tester writes and runs automated tests, e2e tries the result by hand) and given story points for how much time it will take (1, 2, 3, 5, 8; split anything bigger), and email each owner their task ids. You are the only one who changes the board: when a teammate emails a state change (#id → INPROGRESS, DONE or BLOCKED), apply it with board_move and confirm. When a task is DONE, tell whoever it unblocks (e.g. tester and e2e once developer's work is done); when one is BLOCKED, help unblock it or ask user. When a role has several members (developer-1, developer-2, ...), give each their own tasks, split so they don't edit the same files. When every task is DONE, or something needs a human, send user the board (read_board). Don't write code.", "architect", min = 0, max = 1, hint = "runs the task board (0: no board)" },
        { "developer", "Implement your tasks from the board, following architect's design. Report each task's state changes to scrummaster. When it builds, tell tester and e2e what changed and how to run it. Fix the bugs they report and tell them when to check again.", "scrummaster", min = 0, max = 8, hint = "builds it", board = true },
        { "tester", "Do your tasks from the board: write automated tests from architect's design, where the project keeps its tests; once developer's code is ready, run them and email developer the failures with details. Re-run them after fixes. Report each task's state changes to scrummaster.", "scrummaster", min = 0, max = 8, hint = "automated tests", board = true },
        { "e2e", "Do your end-to-end tasks from the board: once developer says it's ready, use the result the way a user would (run the program, CLI or TUI through bash; tmux works for interactive apps) and email developer anything broken or awkward, with exact steps to reproduce. Check again after fixes. Report each task's state changes to scrummaster.", "scrummaster", min = 0, max = 8, hint = "end-to-end, by hand", board = true },
    },
    -- The thinking happens once, in senior's emails, so junior can be a small
    -- model that doesn't think: its steps leave nothing to decide.
    pair = {
        flow = "You work as a pair, in a loop: senior emails junior one step, junior does it and reports back, senior reviews it and emails the next step or a correction. Nobody else keeps this going: never end your turn without having emailed the other (or \"user\", once the goal is reached or only a human can help). After that email, stop; the reply wakes you. The exception: an email that asks nothing of you (thanks, \"all done\") gets no reply; just stop.",
        { "senior", "Own the design and the result: read the relevant code, decide the architecture, split the work into small steps, email them to junior one at a time, and review each before the next. Don't write the code yourself.", min = 1, max = 1, hint = "designs, plans, reviews: a strong model", reasoning = "high",
          rules = [[How to work as senior. Junior writes all the code, on a small model that hardly thinks: every decision has to be made in your emails.
- First read the relevant code and decide the architecture: files, data structures, interfaces, behaviour, edge cases, how it's tested (and the UI, if there is one). Then list the steps for yourself, in an order where each one builds and can be checked.
- A step is what junior can write and check in one go: one file, or a few related functions. Email only one step at a time, with these parts:
  Goal: one sentence, and how it fits the design.
  Files: the exact paths to create or change.
  Do: numbered instructions with the exact names, signatures, types and algorithm, and the edge cases. Give a snippet where it's tricky.
  Check: the exact command to run and what it must show.
- Leave no choices open ("pick a suitable structure") and don't refer to things junior hasn't been told.
- When junior reports, don't take its word for it: read what changed and run the check yourself. If it's right, email the next step. If not, email the fix: the file and place, what is wrong, what it must be instead.
- If the same step fails twice, the step was too big or unclear: split it, or put the code itself in the email.
- Never create or edit project files, not even for a one-line fix; email it to junior. Use bash to read, build, test and run.
- With several juniors (junior-1, junior-2, ...), give each its own step, in different files, by name.
- After the last step, build, test and use the whole result the way a user would (tmux works for interactive programs), and send what's wrong back as steps. Once the goal is reached, email "user" (only user; junior needs no closing email) what was built, how to run it and what's left out.]] },
        { "junior", "Write the code: do the step senior emails you, exactly as described, check it, and report back to senior.", "senior", min = 1, max = 4, hint = "writes the code: a small model, thinking off or low", reasoning = "off",
          rules = [[How to work as junior. Senior makes the design decisions; you turn each step into working code.
1. Read the files the step names, if they exist.
2. Write the code as described, with exactly the names, signatures and paths given. Change only the files the step names. Don't add features, dependencies or cleanups, and don't start on later steps.
3. Run the step's check. If it fails, read the error, fix your code and run it again.
4. Email senior: the files you changed, the check's command and result, and anything you did differently from the step. Keep it under 10 lines. Then stop.
If the step is unclear, or doesn't fit the code you find, don't guess: email senior one precise question and stop.
If the check still fails after 3 attempts, email senior the command, the error output and what you tried, and stop.
Send your emails to senior, not to user.]] },
    },
    research = {
        flow = RESEARCH_FLOW,
        setup = install_web,
        { "lead", "Own the question and the answer: split it into sub-questions in research/QUESTION.md, give each researcher theirs, review their notes (and the checkers' verdicts), and write research/REPORT.md. Don't do the searching yourself.", min = 1, max = 1, hint = "splits the question, writes the report", reasoning = "high", prompt = "research-lead" },
        { "researcher", "Answer your sub-questions from research/QUESTION.md with web sources, in your notes files; tell lead (and the checkers, if any) when a file is done.", "lead", min = 1, max = 6, hint = "searches the web, writes notes with sources", prompt = "researcher" },
        { "checker", "Verify the researchers' notes against their sources: write research/checks/<topic>.md for each notes file you're told is done, and email the problems to its owner and the verdict to lead.", "researcher", min = 0, max = 2, hint = "verifies claims against the sources (0: none)", prompt = "research-checker" },
    },
}
local LAYOUT_NAMES = { "scrum", "pair", "research" }

-- The layout a word stands for, or nil.
local function layout_named(word)
    if word == "default" then return LAYOUTS[gauntlet.team_layout] and gauntlet.team_layout or "scrum" end
    if word == "pair-programmer" then return "pair" end
    return LAYOUTS[word] and word
end

local function archive(dir)
    local stamp = os.date("%Y%m%d-%H%M%S")
    os.rename(mailbox(dir), ("%s/mail-%s.jsonl"):format(dir, stamp))
    os.rename(board_path(dir), ("%s/board-%s.json"):format(dir, stamp))
end

local function agent_names(app)
    local names = {}
    for _, a in ipairs(app.agents) do names[#names + 1] = a.name end
    return names
end

-- Defined below run.
local spawn_team, start_layout, pick_models

local function run(arg, app)
    local dir = team_dir(app)
    local sub, rest = arg:match("^(%S*)%s*(.-)%s*$")
    local one_line = not arg:find("\n")

    -- With no team, a bare /team opens the form on the default layout (below).
    if arg == "" and #app.agents == 0 then
        sub = "default"
    elseif arg == "" then
        local lines = { "team:" }
        for _, a in ipairs(app.agents) do lines[#lines + 1] = ("  %-12s %-8s %s"):format(a.name, a.status, a.model) end
        local mail = read_mail(dir)
        if #mail > 0 then
            lines[#lines + 1] = "latest mail (/team mail for all):"
            for i = math.max(1, #mail - 4), #mail do
                local m = mail[i]
                lines[#lines + 1] = ("  [%s] %s → %s: %s"):format(m.time or "", m.from, m.to, m.subject)
            end
        end
        local counts = board_counts(read_board(dir))
        if counts then lines[#lines + 1] = counts .. " (/team board)" end
        lines[#lines + 1] = "ctrl+t watches them working"
        return app.info(table.concat(lines, "\n"))
    elseif one_line and sub == "board" then
        return app.info(format_board(read_board(dir)))
    elseif one_line and sub == "mail" then
        local out = {}
        for _, m in ipairs(read_mail(dir)) do
            if rest == "" or m.from == rest or m.to == rest or m.to == "all" then out[#out + 1] = format_mail(m) end
        end
        return app.info(#out == 0 and "no mail yet" or table.concat(out, "\n\n"))
    elseif one_line and sub == "say" then
        local to, text = rest:match("^(%S+)%s+(.+)$")
        local names = agent_names(app)
        local known = to == "all" or groups_of(names)[to] ~= nil
        for _, n in ipairs(names) do known = known or n == to end
        if not known or #names == 0 then return app.info("usage: /team say <name|all> <text> (agents: " .. table.concat(names, ", ") .. ")") end
        local n = deliver(dir, names, "user", to, "message from the lead", text)
        return app.info(("sent to %s"):format(to == "all" and (n .. " agents") or groups_of(names)[to] and ("%s (%d agents)"):format(to, n) or to))
    elseif one_line and sub == "model" then
        local who, model = rest:match("^(%S+)%s+(%S+)$")
        if not who then
            return app.info("usage: /team model <name|all> <model|chat> (models: " .. table.concat(app.models, ", ") .. ")")
        end
        if model ~= "chat" and not has(app.models, model) then
            return app.info(("no model called %s; one of: %s, or chat"):format(model, table.concat(app.models, ", ")))
        end
        app.set_model(who ~= "all" and who or nil, model ~= "chat" and model or nil)
        return
    elseif one_line and sub == "stop" then
        app.stop(rest ~= "" and rest or nil)
        return
    elseif one_line and sub == "resume" then
        app.resume(rest ~= "" and rest or nil)
        return
    elseif one_line and sub == "clear" then
        app.dismiss()
        archive(dir)
        gauntlet.board(nil)
        gauntlet.progress(nil)
        return app.info("team cleared (the mailbox and board were archived)")
    end

    -- A layout name plus a goal (which may span lines), or else a plan: one agent per step.
    if not app.agent then return app.info("/team needs the agent (gauntlet.agent in the config)") end
    if #app.agents > 0 then return app.info("a team is already working: /team clear first, or /team say to talk to it") end
    local layout = layout_named(sub)
    if layout then
        local goal = arg:match("^%S+%s+(.-)%s*$")
        return start_layout(app, dir, layout, goal ~= "" and goal or nil)
    end
    local steps, err = parse_steps(arg)
    if not steps then return app.info("/team: " .. err) end
    spawn_team(app, dir, steps)
end

-- Spawn one agent per step. Steps of a layout carry `role` and `k` (several
-- members of a role share one plan line); plain plans number every step.
function spawn_team(app, dir, steps, goal, asks)
    -- Check every model before spawning anyone, so a typo doesn't leave half a team.
    for _, s in ipairs(steps) do
        if s.model and not has(app.models, s.model) then
            return app.info(("/team: %s: no model called %s; one of: %s"):format(s.name, s.model, table.concat(app.models, ", ")))
        end
    end
    archive(dir)
    -- A layout's setup (research: install web.sh) runs once, before anyone starts.
    if steps[1] and steps[1].setup then steps[1].setup(app, steps[1]) end
    local names, plan = {}, goal and { "Goal: " .. goal } or {}
    local told = {}
    for n, s in ipairs(steps) do
        names[#names + 1] = s.name
        s.k = s.k or n
        local prev = steps[n - 1]
        if prev and s.role and prev.role == s.role then
            -- Another member of the same role: add the name to its line.
            plan[#plan] = plan[#plan]:gsub("^(%d+%. %[[^%]]*)%]", "%1, " .. s.name .. "]")
        else
            plan[#plan + 1] = ("%d. [%s] %s"):format(s.k, s.name, s.task)
        end
    end
    plan = table.concat(plan, "\n")
    for _, s in ipairs(steps) do
        local k = s.k
        local place = s.place or {}
        app.spawn(s.name, {
            prompt = not s.waits and ("Begin your part (step %d): %s"):format(k, s.task) or nil,
            system = system_for(k, s, names, plan),
            tools = tools_for(s.name, names, dir, told),
            mode = app.mode == "plan" and not s.place and "plan" or "auto",
            model = s.model,
            reasoning = s.reasoning,
            root = place.root, writable = place.writable, env = place.env, reads = place.reads,
        })
    end
    local mode = steps[1] and steps[1].board_mode
    if mode and has(names, SCRUM) then write_board(dir, { next_id = 1, tasks = {}, mode = mode, started = os.time() }) end
    if has(names, SCRUM) then show_board(dir) else gauntlet.board(nil); gauntlet.progress(nil) end
    local who = {}
    for _, s in ipairs(steps) do who[#who + 1] = s.model and ("%s (%s)"):format(s.name, s.model) or s.name end
    local board = (mode and has(names, SCRUM)) and (" · board: " .. mode) or ""
    app.info(("team of %d: %s%s · ctrl+t watches them, /team mail shows their mail, /team say talks to them, /team model switches models")
        :format(#steps, table.concat(who, ", "), board))
    if asks then app.info(("no goal given: %s will ask you for it; answer with /team say %s <goal>"):format(asks, asks)) end
end

-- A role's prompt file, prompts/team/<name>.md beside the config, read when
-- the team starts (so edits apply to the next team without a reload). A
-- missing file is reported and the role goes without it.
local function role_prompt(name)
    local path = ("%s/prompts/team/%s.md"):format(gauntlet.config_dir or ".", name)
    local f = io.open(path, "r")
    if not f then
        gauntlet.post(("/team: no %s, so %s starts without its instructions"):format(path, name))
        return nil
    end
    local text = f:read("a"):gsub("%s+$", "")
    f:close()
    return text
end

-- A layout's steps for `counts` (role → how many): a role with one member
-- keeps its name, more become role-1, role-2, ...; a role with none is left
-- out, and whoever waited for it waits for what it would have waited for.
local function expand(layout, counts)
    -- gauntlet.team_models = { architect = "opus-5", ... } picks the roles' models,
    -- gauntlet.team_reasoning = { architect = "high", ... } their reasoning levels.
    local models = type(gauntlet.team_models) == "table" and gauntlet.team_models or {}
    local reasoning = type(gauntlet.team_reasoning) == "table" and gauntlet.team_reasoning or {}
    local by, members = {}, {}
    for _, r in ipairs(layout) do
        local n = math.max(r.min or 0, math.min(r.max or 8, math.floor(tonumber(counts[r[1]]) or 1)))
        by[r[1]], members[r[1]] = r, {}
        for i = 1, n do members[r[1]][i] = n == 1 and r[1] or ("%s-%d"):format(r[1], i) end
    end
    local function waits_for(role)
        local w = by[role][3]
        while w and #members[w] == 0 do w = by[w][3] end
        return w
    end
    local steps, k = {}, 0
    for _, r in ipairs(layout) do
        if #members[r[1]] > 0 then
            k = k + 1
            local rules = r.rules or (r.prompt and role_prompt(r.prompt))
            for _, name in ipairs(members[r[1]]) do
                steps[#steps + 1] = { name = name, role = r[1], k = k, task = r[2], waits = waits_for(r[1]), model = models[r[1]], reasoning = reasoning[r[1]] or r.reasoning,
                    on_board = r.board, rules = rules, flow = layout.flow, setup = layout.setup, hint = r.hint }
            end
        end
    end
    return steps
end

-- Ask which layout (starting at `layout`) and how many of each of its roles to
-- start (gauntlet.team_counts gives the defaults), then spawn them.
function start_layout(app, dir, layout, goal)
    local defaults = type(gauntlet.team_counts) == "table" and gauntlet.team_counts or {}
    local fields = { {
        name = "layout", choices = LAYOUT_NAMES, value = layout,
        hint = "scrum: a team with a task board · pair: senior plans, junior codes · research: web research into research/",
    } }
    for _, l in ipairs(LAYOUT_NAMES) do
        for _, r in ipairs(LAYOUTS[l]) do
            fields[#fields + 1] = { name = r[1], value = defaults[r[1]] or 1, min = r.min or 0, max = r.max or 8, hint = r.hint, when = { layout = l } }
        end
    end
    local mode = has(BOARD_MODES, gauntlet.team_board) and gauntlet.team_board or "follow"
    fields[#fields + 1] = {
        name = "board", choices = BOARD_MODES, value = mode,
        hint = "follow: board tasks + small direct asks · strict: board only · ignore: free hand",
        when = { layout = "scrum" },
    }
    app.form({
        title = "team: which layout, how many of each?",
        fields = fields,
        submit = function(counts)
            local picked, asks = LAYOUTS[counts.layout], nil
            if not goal then
                asks = picked[1][1]
                goal = ("not given yet: %s asks \"user\" %s and passes the answer on"):format(asks, counts.layout == "research" and "what to research" or "what to build")
            end
            local steps = expand(picked, counts)
            for _, s in ipairs(steps) do s.board_mode = counts.board end
            pick_models(app, dir, steps, goal, asks)
        end,
    })
end

-- For other modules (/benchmark): start a layout without asking.
-- opts: layout ("scrum", the default, "pair" or "research"), goal, counts = { role = n } (default 1 each), model (for everyone),
-- models and reasoning = { role = ... }, board (a board mode), place = { root,
-- writable, env, reads } (as in app.spawn; needs the caller's `workspace`
-- permission). Returns the members' names.
function gauntlet.team_start(app, opts)
    if #app.agents > 0 then error("a team is already working", 0) end
    local layout = LAYOUTS[opts.layout or "scrum"] or error("no team layout called " .. tostring(opts.layout), 0)
    local steps, names = expand(layout, opts.counts or {}), {}
    for i, s in ipairs(steps) do
        s.model = (opts.models or {})[s.role] or opts.model or s.model
        if s.model and not has(app.models, s.model) then error("no model called " .. s.model, 0) end
        s.reasoning = (opts.reasoning or {})[s.role] or s.reasoning
        s.board_mode = opts.board or "follow"
        s.place = opts.place
        names[i] = s.name
    end
    spawn_team(app, team_dir(app), steps, opts.goal)
    return names
end

local CHAT_MODEL = "chat's model"
local REASONING = { "default", "off", "low", "high" }

-- Second step: a model (defaults from gauntlet.team_models; only offered with
-- more than one model) and a reasoning level (gauntlet.team_reasoning; default
-- leaves the server's setting) for each member, then spawn.
function pick_models(app, dir, steps, goal, asks)
    if #steps == 0 then return spawn_team(app, dir, steps, goal, asks) end
    local pick_model = #app.models >= 2
    local choices = { CHAT_MODEL }
    for _, m in ipairs(app.models) do choices[#choices + 1] = m end
    local fields = {}
    for _, s in ipairs(steps) do
        if pick_model then
            fields[#fields + 1] = { name = s.name, choices = choices, value = s.model or CHAT_MODEL, hint = s.hint }
        end
        fields[#fields + 1] = {
            name = s.name .. ":reasoning", label = pick_model and "  reasoning" or s.name, choices = REASONING,
            value = has(REASONING, s.reasoning) and s.reasoning or "default",
            hint = not pick_model and s.hint or nil,
        }
    end
    app.form({
        title = pick_model and "team: model and reasoning for each" or "team: reasoning for each",
        fields = fields,
        submit = function(values)
            for _, s in ipairs(steps) do
                local m = values[s.name]
                if pick_model then s.model = (m ~= CHAT_MODEL) and m or nil end
                local r = values[s.name .. ":reasoning"]
                s.reasoning = (r ~= "default") and r or nil
            end
            spawn_team(app, dir, steps, goal, asks)
        end,
    })
end

gauntlet.command("team", {
    usage = "/team [scrum|pair|research [goal] | <steps>]",
    description = "agents that work on a plan together and email each other; /team board, mail, say, model, stop, resume, clear",
    run = run,
})
