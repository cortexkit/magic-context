---
name: ctx-wrapup
description: Summarize older turns of the current Antigravity session into Magic Context compartments and promote durable facts to project memory while keeping recent messages raw.
---

# `/ctx-wrapup`

Call the `ctx_historian` tool from the `magic-context` MCP server with `{ "mode": "wrapup", "force": true }` (passing `keep_tail` if the user specified how many newest messages to keep raw, default 2). Report the compartmentalized range and how many facts were promoted to project memory.
