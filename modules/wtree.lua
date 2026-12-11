-- /wtree: run a prompt in its own git worktree, then merge it back.
--! needs: files, exec, workspace
--
--   /wtree <prompt>        new worktree + branch from HEAD; the agent works there
--   /wtree                 list worktrees with their commits and changes
--   /wtree merge           commit leftovers, merge into the main checkout, clean up
--   /wtree leave           back to the main checkout, keeping the worktree
--   /wtree enter <name>    back into a worktree
--   /wtree drop [name]     delete a worktree and its branch
--
-- Worktrees live in <repo>/.gauntlet/worktrees/<name> on branch gauntlet/<name>;
-- /.gauntlet/ goes into .git/info/exclude so it never shows up as changes.
-- Which worktree is active is read from the agent's root (app.root), so it
-- survives config reloads; the prompt is kept as the branch description.

local DIR = ".gauntlet/worktrees"
local USAGE = "/wtree <prompt> · /wtree merge · /wtree leave · /wtree enter <name> · /wtree drop [name]"

-- git in `dir`: its output, or nil and a readable error.
local function git(dir, ...)
    local args = { ... }
    local r = gauntlet.exec({ "git", "-C", dir, table.unpack(args) })
    if r.ok then
        return (r.stdout:gsub("%s+$", ""))
    end
    local err = r.stderr:gsub("%s+$", "")
    return nil, ("git %s: %s"):format(table.concat(args, " "), err ~= "" and err or "failed")
end

-- The shared .git directory (worktree commits are written there).
local function common_dir(repo)
    local dir = git(repo, "rev-parse", "--git-common-dir") or ".git"
    return dir:sub(1, 1) == "/" and dir or (repo .. "/" .. dir)
end

-- `fix-the-login-bug-3f2a` from the prompt's first words.
local function name_for(prompt)
    local words = {}
    for w in prompt:lower():gmatch("%w+") do
        words[#words + 1] = w
        if #words == 5 then break end
    end
    local slug = table.concat(words, "-"):sub(1, 32):gsub("%-+$", "")
    local id = ("%04x"):format(math.random(0, 0xffff))
    return slug ~= "" and (slug .. "-" .. id) or ("task-" .. id)
end

-- Keep .gauntlet/ out of `git status` (local to this clone, unlike .gitignore).
local function exclude(repo)
    local path = common_dir(repo) .. "/info/exclude"
    local f = io.open(path, "r")
    local current = f and f:read("a") or ""
    if f then f:close() end
    for line in current:gmatch("[^\n]+") do
        if line == "/.gauntlet/" then return true end
    end
    gauntlet.exec({ "mkdir", "-p", common_dir(repo) .. "/info" })
    f = io.open(path, "a")
    if not f then return nil, "can't write " .. path end
    if current ~= "" and current:sub(-1) ~= "\n" then f:write("\n") end
    f:write("/.gauntlet/\n")
    f:close()
    return true
end

-- gauntlet's worktrees: { name, path, branch } each.
local function list(repo)
    local out = git(repo, "worktree", "list", "--porcelain") or ""
    local found, path = {}, nil
    for line in (out .. "\n"):gmatch("(.-)\n") do
        path = line:match("^worktree (.+)$") or path
        local branch = line:match("^branch refs/heads/(.+)$")
        if branch and path then
            local name = branch:match("^gauntlet/(.+)$")
            if name then found[#found + 1] = { name = name, path = path, branch = branch } end
            path = nil
        end
    end
    return found
end

local function find(repo, name)
    for _, wt in ipairs(list(repo)) do
        if wt.name == name or (name ~= "" and wt.name:sub(1, #name) == name) then return wt end
    end
end

-- Commits since branching plus uncommitted changes, indented.
local function summary(repo, wt)
    local base = git(repo, "rev-parse", "--abbrev-ref", "HEAD") or "HEAD"
    local commits = git(repo, "log", "--oneline", base .. ".." .. wt.branch) or ""
    local changed = git(wt.path, "status", "--short") or ""
    local out = {}
    out[#out + 1] = commits == "" and "    no commits yet" or ("    commits:\n      " .. commits:gsub("\n", "\n      "))
    out[#out + 1] = changed == "" and "    no uncommitted changes" or ("    uncommitted:\n      " .. changed:gsub("\n", "\n      "))
    return table.concat(out, "\n")
end

local function enter(app, repo, wt)
    app.set_root(wt.path, { writable = { common_dir(repo) } })
    app.clear()
    app.badge("⎇ " .. wt.name)
    app.info(("⎇ in worktree %s on branch %s (%s)\nthe agent works only here; /wtree merge merges it back, /wtree leave returns without merging")
        :format(wt.name, wt.branch, wt.path))
end

local function leave(app)
    app.set_root(nil)
    app.badge(nil)
end

local function run(arg, app)
    if not app.agent then return app.info("/wtree needs the agent (gauntlet.agent in the config)") end
    if app.busy then return app.info("busy — esc first, then /wtree") end

    -- Inside a worktree: the repository is its parent; otherwise ask git.
    local repo, active = app.root:match("^(.*)/%.gauntlet/worktrees/([^/]+)$")
    if not repo then
        repo = git(app.root, "rev-parse", "--show-toplevel")
        if not repo then return app.info("/wtree: " .. app.root .. " isn't inside a git repository") end
    end

    local sub, rest = arg:match("^(%S*)%s*(.-)%s*$")
    if sub == "" or sub == "status" or sub == "list" then
        local all = list(repo)
        if #all == 0 then return app.info("no worktrees yet\n" .. USAGE) end
        local lines = { "worktrees:" }
        for _, wt in ipairs(all) do
            lines[#lines + 1] = ("%s %s  (%s)"):format(wt.name == active and "▶" or " ", wt.name, wt.branch)
            lines[#lines + 1] = summary(repo, wt)
        end
        lines[#lines + 1] = USAGE
        return app.info(table.concat(lines, "\n"))
    elseif sub == "merge" then
        local wt = active and find(repo, active)
        if not wt then return app.info("not in a worktree; /wtree enter <name> first") end
        local prompt = git(repo, "config", "--get", "branch." .. wt.branch .. ".description") or wt.name
        if (git(wt.path, "status", "--porcelain") or "") ~= "" then
            local ok, err = git(wt.path, "add", "-A")
            if ok then ok, err = git(wt.path, "commit", "-q", "-m", "gauntlet: " .. prompt:match("[^\n]*"):sub(1, 72)) end
            if not ok then return app.info("can't commit the worktree's changes: " .. err) end
        end
        local into = git(repo, "rev-parse", "--abbrev-ref", "HEAD") or "HEAD"
        local ok, err = git(repo, "merge", "--no-ff", "-m", "Merge gauntlet worktree " .. wt.name, wt.branch)
        if not ok then
            git(repo, "merge", "--abort")
            return app.info(("merge into %s failed, so it was aborted and nothing changed; the worktree is kept.\n%s\n"
                .. "Resolve it in the main checkout with `git merge %s`, or fix things here and /wtree merge again.")
                :format(into, err, wt.branch))
        end
        local cleanup = ""
        local removed, rerr = git(repo, "worktree", "remove", "--force", wt.path)
        if removed then removed, rerr = git(repo, "branch", "-D", wt.branch) end
        if not removed then cleanup = " (cleanup failed: " .. rerr .. ")" end
        leave(app)
        return app.info(("merged %s into %s%s; back in %s"):format(wt.branch, into, cleanup, repo))
    elseif sub == "leave" then
        if not active then return app.info("not in a worktree") end
        leave(app)
        return app.info(("left worktree %s (kept; /wtree enter %s to go back)"):format(active, active))
    elseif sub == "enter" then
        local wt = find(repo, rest)
        if not wt then return app.info("no worktree '" .. rest .. "' (/wtree lists them)") end
        return enter(app, repo, wt)
    elseif sub == "drop" then
        local wt = find(repo, rest ~= "" and rest or (active or ""))
        if not wt then return app.info("no worktree '" .. rest .. "' (/wtree lists them)") end
        if wt.name == active then leave(app) end
        local ok, err = git(repo, "worktree", "remove", "--force", wt.path)
        if ok then ok, err = git(repo, "branch", "-D", wt.branch) end
        if not ok then return app.info("can't drop " .. wt.name .. ": " .. err) end
        return app.info(("dropped worktree %s and branch %s (its changes are gone)"):format(wt.name, wt.branch))
    end

    -- Anything else is a prompt to run in a new worktree.
    if active then return app.info("already in a worktree: /wtree merge or /wtree leave first") end
    if not git(repo, "rev-parse", "--verify", "-q", "HEAD") then
        return app.info("the repository has no commits yet; commit something first")
    end
    local ok, err = exclude(repo)
    if not ok then return app.info("can't create a worktree: " .. err) end
    local name = name_for(arg)
    local wt = { name = name, path = repo .. "/" .. DIR .. "/" .. name, branch = "gauntlet/" .. name }
    ok, err = git(repo, "worktree", "add", "-q", "-b", wt.branch, wt.path, "HEAD")
    if not ok then return app.info("can't create a worktree: " .. err) end
    git(repo, "config", "branch." .. wt.branch .. ".description", arg)
    enter(app, repo, wt)
    app.send(arg)
end

gauntlet.command("wtree", {
    usage = "/wtree <prompt>",
    description = "run a prompt in a new git worktree; /wtree merge, leave, enter, drop",
    run = run,
})
