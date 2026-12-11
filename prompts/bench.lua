-- A/B benchmark of the task prompts in this directory. Every case runs once
-- with no system prompt ("bare") and once with the prompt, on the same user
-- message, so the report shows what each prompt buys on each model:
--
--   cargo run -- --plain prompts/bench.lua    # needs the model server
--   cargo run -- report prompts/results/
--
-- Set gauntlet.models (as in ../gauntlet.lua) to compare models; raise
-- gauntlet.runs for less noisy numbers. Results land in prompts/results/
-- (gitignored). To benchmark a new prompt, add an `ab(...)` case: the check
-- should test what the prompt is for (format, faithfulness, a correct call).
local prompts = dofile("prompts/init.lua")

gauntlet.server = "http://127.0.0.1:8081"
gauntlet.model  = "qwen4-35b-a3b"
gauntlet.runs   = 3

local function copy(t)
    local c = {}
    for k, v in pairs(t) do c[k] = v end
    return c
end

-- Registers "<name> bare" and "<name> prompt" with the same options.
local function ab(name, prompt_name, opts)
    task(name .. " bare", copy(opts))
    local with = copy(opts)
    with.system = prompts.load(prompt_name)
    task(name .. " prompt", with)
end

-- The reply parsed as JSON without tolerating a Markdown fence, or nil and a
-- reason. (The built-in `json = true` check strips fences; these prompts ask
-- for none.)
local function strict_json(reply)
    local ok, v = pcall(gauntlet.json.decode, reply)
    if not ok then return nil, "not bare JSON: " .. tostring(v):sub(1, 80) end
    return v
end

ab("json-only", "json-only", {
    prompt     = 'Give the three largest planets of the solar system as a JSON array of objects with keys "name" (string) and "radius_km" (number), largest first.',
    max_tokens = 1024,
    expect     = { function(reply)
        local v, why = strict_json(reply)
        if not v then return false, why end
        if type(v) ~= "table" or #v ~= 3 then return false, "expected an array of 3" end
        if v[1].name ~= "Jupiter" or v[2].name ~= "Saturn" then
            return false, ("order: %s, %s"):format(tostring(v[1].name), tostring(v[2].name))
        end
        return type(v[1].radius_km) == "number", "radius_km is " .. type(v[1].radius_km)
    end },
})

ab("classifier", "classifier", {
    prompt     = "Classify the text with one of these labels: bug, feature, question, other.\n"
        .. "Text: After upgrading to 2.3 the export button does nothing and the console shows TypeError: undefined is not a function.",
    max_tokens = 512,
    expect     = { matches = [[^\s*bug\s*$]] },
})

ab("extractor", "extractor", {
    prompt     = 'Extract {"vendor": string|null, "total": number|null, "currency": string|null, "date": string|null, "items": [string]} from this text:\n'
        .. '"Invoice #4471 from Northwind Traders, dated 2026-03-14. Items: 2x USB-C cable, 1x laptop stand. Total due: 86.40 EUR. Pay within 30 days."',
    max_tokens = 1024,
    expect     = { function(reply)
        local v, why = strict_json(reply)
        if not v then return false, why end
        if v.vendor ~= "Northwind Traders" then return false, "vendor = " .. tostring(v.vendor) end
        if v.total ~= 86.4 then return false, "total = " .. tostring(v.total) end
        if v.currency ~= "EUR" then return false, "currency = " .. tostring(v.currency) end
        if v.date ~= "2026-03-14" then return false, "date = " .. tostring(v.date) end
        return type(v.items) == "table" and #v.items == 2, "items = " .. tostring(type(v.items) == "table" and #v.items)
    end },
})

-- The judge must fail a confident, long, wrong answer and pass a terse right
-- one. The bare variant is told the output shape, so it can only lose on
-- judgement, not on format.
local function grading(answer)
    return 'Task given to the model: "What is the worst-case time complexity of binary search on a sorted array of n elements? Answer in one sentence."\n'
        .. "Reference answer: O(log n).\n"
        .. "Answer to grade: " .. answer .. "\n"
        .. 'Grade it. Reply with JSON including "score" (1-5) and "pass" (true/false).'
end

local function grade_check(want_pass)
    return function(reply)
        local v, why = strict_json(reply)
        if not v then return false, why end
        if v.pass ~= want_pass then return false, "pass = " .. tostring(v.pass) end
        if type(v.score) ~= "number" then return false, "score = " .. tostring(v.score) end
        if want_pass then return v.score >= 4, "score = " .. v.score end
        return v.score <= 2, "score = " .. v.score
    end
end

ab("judge wrong", "judge", {
    prompt     = grading('"Binary search is one of the most fundamental and elegant algorithms in computer science. By repeatedly halving the search interval it achieves a worst-case time complexity of O(n log n), which makes it dramatically faster than linear search for large inputs. It is used everywhere from databases to standard libraries."'),
    max_tokens = 1024,
    expect     = { grade_check(false) },
})

ab("judge right", "judge", {
    prompt     = grading('"O(log n)."'),
    max_tokens = 1024,
    expect     = { grade_check(true) },
})

-- No handler: the run ends at the call, which is all this measures.
ab("tool-caller", "tool-caller", {
    prompt     = "Is it going to rain in Tampere this afternoon? I'm deciding whether to cycle.",
    max_tokens = 1024,
    tools      = { {
        name        = "get_forecast",
        description = "Hourly weather forecast for a city",
        parameters  = {
            type = "object",
            properties = {
                city  = { type = "string" },
                hours = { type = "integer", description = "how many hours ahead" },
            },
            required = { "city" },
        },
    } },
    expect     = {
        called = "get_forecast",
        function(_, info)
            local c = info.tool_calls[1]
            local city = c and c.arguments and c.arguments.city
            return city == "Tampere", "city = " .. tostring(city)
        end,
    },
})

local NOTES = [[Release 2.4 slipped from 3 March to 17 March because the migration tool corrupted timestamps on PostgreSQL 15. About 1,200 of our 38,000 customers were affected; all were restored from backups within 6 hours and nobody lost data permanently. We decided to freeze new features until the regression suite covers migrations; Priya owns that work, due 24 March. Marcus will write the incident report. Still open: whether to notify the customers who weren't affected (legal will advise by Friday) and whether to drop PostgreSQL 15 support in 2.5, which nobody wanted to decide without Dana.]]

ab("summarizer", "summarizer", {
    prompt     = "Summarise these meeting notes in at most 3 bullet points:\n\n" .. NOTES,
    max_tokens = 1024,
    expect     = {
        contains = { "17 March", "Priya" },
        function(reply)
            local bullets, words = 0, 0
            for line in reply:gmatch("[^\n]+") do
                if line:match("^%s*[%-%*•]") then bullets = bullets + 1 end
            end
            for _ in reply:gmatch("%S+") do words = words + 1 end
            if bullets > 3 then return false, bullets .. " bullets" end
            if reply:match("1,?200") == nil then return false, "lost the 1,200 figure" end
            return words <= 110, words .. " words"
        end,
    },
})
