---
name: ctx-embed
description: Check Magic Context embedding status and verify local or remote semantic search readiness.
---

# `/ctx-embed`

Call `ctx_status` from the `magic-context` MCP server to inspect the configured embedding provider, model, and project memory / history counts. If the user wants to verify semantic recall, run a targeted `ctx_search` query and report the result.
