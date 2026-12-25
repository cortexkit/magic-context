# Magic Context (Cross-Harness Memory & Recall)

Magic Context is active for this session and shares `~/.local/share/cortexkit/magic-context/context.db` with OpenCode, Pi, and Oh My Pi.

## Reading Injected Context
- `<magic-context slot="m0">` at session start holds `<project-docs>`, `<user-profile>`, `<project-memory>`, `<primers>`, `<session-history>`, and `<active-notes>`. Treat these as authoritative baseline context for this repository.
- `<magic-context slot="m1">` on later turns holds incremental deltas (newly added/updated memories, new historian compartments, ready smart notes) and optional `<ctx-search-hint>` vague-recall fragments.
- When `<ctx-search-hint>` surfaces fragments relevant to the user's request, call `ctx_search` to retrieve full context; otherwise ignore the hint.

## Using Magic Context Tools (`magic-context` MCP server)
- **`ctx_search`**: Search across project memories, past conversations (Antigravity, OpenCode, Pi), git commits, primers, and notes before guessing past decisions or re-investigating solved problems.
- **`ctx_memory`**: Record durable project facts (`PROJECT_RULES`, `ARCHITECTURE`, `CONSTRAINTS`, `CONFIG_VALUES`, `NAMING`) when the user states a standing rule, architectural decision, or non-obvious constraint. Never store transient debugging output or secrets.
- **`ctx_note`**: Park deferred intentions (session notes) or condition-triggered smart notes (`surface_condition`). Dismiss notes once resolved.
- **`ctx_expand`**: Recover exact raw transcript messages by ordinal or range when a compartment summary or search hit needs verbatim detail.
- **`ctx_status`**: Inspect project identity, memory counts, compartments, indexed messages, and historian/dreamer status.
- **`ctx_historian`** / **`ctx_dream`**: Run on-demand historian compartmentalization or dreamer memory maintenance when requested.
- **`ctx_panel`**: Open or refresh the Magic Context side-pane context summary (token breakdown, memory, compartments, notes, historian & dreamer status).
