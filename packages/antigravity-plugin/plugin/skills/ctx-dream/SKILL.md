---
name: ctx-dream
description: Run Magic Context Dreamer maintenance on demand (verify, curate, classify-memories, map-memories, retrospective, maintain-docs, promote-primers, refresh-primers, evaluate-smart-notes, review-user-memories).
---

# `/ctx-dream`

Run Dreamer maintenance for the current project by calling the `ctx_dream` tool from the `magic-context` MCP server.

- If the user named a specific task (e.g. `verify`, `curate`, `evaluate-smart-notes`, `maintain-docs`), pass `task: "<name>"`.
- Otherwise default to `task: "verify"` (or report available tasks if they asked for a list).
- Present the Dreamer's summary and any changed/verified memories concisely.
