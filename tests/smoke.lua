-- Smoke test for gauntlet itself: one task per feature (plain prompt,
-- repeated runs, JSON + Lua check, tool calling with a handler, scripted
-- history). Needs the local llama.cpp server (tool calling needs `--jinja`):
--
--   cargo run -- tests/smoke.lua            # TUI
--   cargo run -- --plain tests/smoke.lua    # exit code 0 = all passed
--
-- Results go to tests/results/. See ../gauntlet.lua for every task option.

gauntlet.server = "http://127.0.0.1:8081"
gauntlet.model  = "qwen4-35b-a3b"

task("hello", {
    prompt     = "Hello!",
    max_tokens = 128,
})

task("capital", {
    prompt     = "What is the capital of Finland? Answer with one word.",
    max_tokens = 1024,
    runs       = 3,
    expect     = { contains = "Helsinki", finish = "stop" },
})

task("json", {
    system     = "Reply with JSON only.",
    prompt     = 'Give {"name": string, "year": number} for the Rust language, where year is the year of its 1.0 release.',
    max_tokens = 1024,
    expect     = {
        json = true,
        function(reply)
            local year = reply:match('"year"%s*:%s*(%d+)')
            return year == "2015", "year = " .. tostring(year)
        end,
    },
})

task("weather", {
    prompt     = "What's the weather like in Helsinki right now?",
    max_tokens = 1024,
    tools      = { {
        name        = "get_weather",
        description = "Current weather for a city",
        parameters  = {
            type = "object",
            properties = { city = { type = "string" } },
            required = { "city" },
        },
        handler = function(args)
            return { city = args.city, celsius = -3, conditions = "light snow" }
        end,
    } },
    expect     = {
        called   = "get_weather",
        contains = "-3",
        function(_, info)
            local city = info.tool_calls[1].arguments.city
            return city == "Helsinki", "city = " .. tostring(city)
        end,
    },
})

task("recall", {
    messages   = {
        { role = "user",      content = "My favourite number is 42. Just say ok." },
        { role = "assistant", content = "ok" },
        { role = "user",      content = "What is my favourite number? Answer with the number only." },
    },
    max_tokens = 1024,
    expect     = { matches = [[^\s*42\s*\.?$]] },
})
