---
name: ctx-recomp
description: Rebuild Magic Context historian compartments from raw conversation history (extraction-free structural recomp).
---

# `/ctx-recomp`

Call the `ctx_historian` tool from the `magic-context` MCP server with `{ "mode": "recomp", "force": true }` for the current conversation, then report how many compartments were created and the message range covered.
