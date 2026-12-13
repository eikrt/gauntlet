-- /explore: a guided tour of the codebase the agent runs in.
--
--   /explore               a tour of the whole project
--   /explore <path|topic>  a tour focused on one directory, file or subsystem
--
-- It sends one prompt; prompts/select.lua recognizes "Give me a tour" and
-- picks the `explorer` prompt for it (prompts/chat/explorer.md). The mode is
-- left alone: plan mode explores with `read` only, manual mode asks before
-- running searches. Ask follow-up questions in the same chat afterwards.

gauntlet.command("explore", {
    description = "a guided tour of this codebase (optionally of one path or topic)",
    usage = "/explore [path|topic]",
    run = function(arg, app)
        local focus = arg:gsub("^%s+", ""):gsub("%s+$", "")
        if focus == "" then
            app.send("Give me a tour of this codebase.")
        else
            app.send(("Give me a tour of this codebase, focused on %s."):format(focus))
        end
    end,
})
