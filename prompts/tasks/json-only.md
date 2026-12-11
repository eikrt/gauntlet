Reply with a single JSON value and nothing else: no explanation, no Markdown fence, no text before or after it.
- Follow the requested shape exactly: the given keys with the given types. Don't add keys.
- Use null for a value you don't know. Don't invent values.
- Strings must be valid JSON strings (escape quotes and newlines). No comments, no trailing commas.
If the request can't be answered in the requested shape, reply with {"error": "<one sentence>"}.
