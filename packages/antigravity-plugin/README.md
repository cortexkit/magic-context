# `@cortexkit/antigravity-magic-context`

Google Antigravity plugin for Magic Context — shared cross-session project memory, unified semantic + FTS5 search, background historian, dreamer maintenance, and a native MCP App side-pane context summary synced with OpenCode, Pi, and OMP.

## Architecture

- **Shared `context.db`**: reads and writes the same SQLite store (`~/.local/share/cortexkit/magic-context/context.db` or `$XDG_DATA_HOME/cortexkit/magic-context/context.db`) and shared config (`~/.config/cortexkit/magic-context.jsonc` + `<project>/.cortexkit/magic-context.jsonc`) as the other harnesses. Memories, compartments, notes, and `message_history_fts` are shared across Antigravity conversations and companion harnesses.
- **Project-scoped memory parity**: `m[0]`/`m[1]` selection uses the shared `createMemoryVisibilityPolicy(db, projectIdentity)` so each project sees all of its own active/permanent memories (including `USER_DIRECTIVES`) and foreign workspace memories only when active/permanent, unexpired, shareable, and in a workspace-shared category. Project-scoped memories and directives never leak across projects; `<user-profile>` stays global as in OpenCode/Pi.
- **Cache-stable lifecycle hooks** (`plugin/hooks.json` → `dist/hook-runner.js`):
  - `SessionStart` injects the baseline `<magic-context harness="antigravity" slot="m0">` block once — `<project-docs>` (`ARCHITECTURE.md` / `STRUCTURE.md`), `<user-profile>`, `<project-memory>`, `<primers>`, `<session-history>`, and `<active-notes>` — so the provider prompt cache stays stable for the entire conversation.
  - `PreInvocation` returns `{}` immediately on tool-loop continuations (`invocationNum > 0`) and when nothing changed. When deltas appear on a new user turn (`invocationNum === 0`), it injects `<magic-context harness="antigravity" slot="m1">` containing `<project-memory-delta>`, `<memory-updates>`, `<session-history-delta>`, new `<active-notes>`, and optional `<ctx-search-hint>` fragments. Auto-search suppresses same-session self-echoes so `<ctx-search-hint>` does not repeat the user's current turn back at them.
  - `Stop` incrementally indexes new transcript turns from Antigravity's `transcript.jsonl` (merging `transcript_full.jsonl` for truncated fields) into `message_history_fts` and may spawn the detached historian worker.
  - `SessionStart`, `PreInvocation`, and `Stop` also atomically write the active conversation pointer (`active-session.json` under the Antigravity temp dir) so the long-lived MCP server knows the user's live `conversationId`, workspace `cwd`, and `transcriptPath` when Antigravity launches the side pane with `ctx_panel({})`.
  - Per-conversation watermark state lives in `<artifactDirectoryPath>/scratch/.mc_hook_state.json`. `MAGIC_CONTEXT_SUBAGENT=1` short-circuits all hooks to `{}` to prevent recursion.
- **MCP server** (`plugin/mcp_config.json` → `dist/mcp-server.js`): stdio JSON-RPC 2.0 server exposing **10 tools** (`tools: {}`, `resources: {}`):
  - `ctx_memory` — write, list, get, update (supersedes + logs mutation), delete, archive project memories.
  - `ctx_search` — unified search across memories, indexed Antigravity/OpenCode/Pi messages, compartments, git commits, primers, and notes; supports `#id` memory lookups.
  - `ctx_note` — session notes and condition-triggered smart notes (`surface_condition`).
  - `ctx_expand` — recover original transcript messages by ordinal or inclusive `start..end` range.
  - `ctx_status` — inspect database path, schema version, project identity, memory/compartment/indexed-message counts, embeddings, and historian/dreamer config.
  - `ctx_historian` — run the historian on demand (`run`, `recomp`, `wrapup`).
  - `ctx_dream` — run dreamer maintenance tasks (`verify`, `curate`, `classify-memories`, `map-memories`, `retrospective`, `maintain-docs`, `promote-primers`, `refresh-primers`, `evaluate-smart-notes`, `review-user-memories`).
  - `ctx_panel` — open or refresh the Magic Context MCP App sidebar (`ui://magic-context/sidebar.html`). Declares `aux_pane` ("+" menu) and `global` (left sidebar) entrypoints and renders inline when called in conversation. Entrypoint launches pass `{}` and resolve the active session/workspace via the active-session pointer (falling back to the most recent Antigravity session).
  - `ctx_panel_data` — app-only (`visibility: ["app"]`) tool that returns a fresh structured snapshot (usage, token breakdown, historian, memories, notes, dreamer, indexing, recent sessions).
  - `ctx_panel_action` — app-only (`visibility: ["app"]`) tool for quick actions: `search`, `historian_wrapup`, `historian_recomp`, `dream_verify`, `dream_curate`, `dismiss_note`.
- **Historian & Dreamer via `agy -p`**: `AntigravitySubagentRunner` invokes `agy --model <model> --output-format json --disable-slash-commands --print-timeout <N>s -p=<prompt>` (with optional `--effort <level>`), sets `MAGIC_CONTEXT_SUBAGENT=1`, records accounting in `subagent_invocations`, and best-effort deletes ephemeral child conversations.
- **Skills** (6 under `plugin/skills/`): `/ctx-status`, `/ctx-dream`, `/ctx-recomp`, `/ctx-wrapup`, `/ctx-embed`, `/ctx-panel`.
- **Agent rules** (`plugin/rules/AGENTS.md`): guides Antigravity agents on reading `m0`/`m1` slots and using the MCP tools (including `ctx_panel`).

## Magic Context Sidebar (Native MCP App)

`packages/antigravity-plugin` ships a single self-contained MCP App resource at `ui://magic-context/sidebar.html` (`text/html;profile=mcp-app`), built into `dist/sidebar.html` and `dist/plugin/dist/sidebar.html` using `@modelcontextprotocol/ext-apps` with `applyDocumentTheme` / `applyHostStyleVariables`. No external URLs, fonts, CDNs, or network fetches are used (strict default CSP `default-src 'none'`).

- **Open it**: click **Magic Context** in Antigravity's side-pane **"+" menu** (`aux_pane`), open it full-page from the **left sidebar** (`global`), run `/ctx-panel`, or ask the agent to call `ctx_panel` (which also renders inline in conversation).
- **What it shows**: compact `Magic Context` header with project basename + version + session selector + refresh; Context Usage card (`inputTokens / contextLimit` or total tokens, color-coded %, cache-hit %, segmented proportional bar with OpenCode palette, 2-column legend); Historian card (status, compartments + range, last run, full model ID, Wrap Up / Recomp); Memory card (injected/project, shared count across OC/Pi/AGY, category chips, primers, embedding badge); Notes & History card (session/ready/pending counts, indexed messages, dismissable note list); Dreamer card (status, full model ID, last run, Verify / Curate); Quick Search with scrollable hits; footer with project identity, schema version, last refreshed time, and optional 15s auto-refresh toggle (paused while hidden).
- **Active session tracking**: entrypoint launches call `ctx_panel({})`. The server resolves the active `conversationId`, `cwd`, and `transcriptPath` from `active-session.json` (written by hooks), falling back to the most recently modified Antigravity brain session when no pointer exists. Selecting a session in the dropdown calls `ctx_panel_data` with that `session_id` and keeps refreshing it.
- **Dev override**: set `MC_SIDEBAR_HTML=/path/to/sidebar.html` to serve an unbundled HTML file for fast UI iteration without rebuilding.

## Configuration

Antigravity model selection is configured under `historian.antigravity` and `dreamer.antigravity` in `~/.config/cortexkit/magic-context.jsonc` (or project `.cortexkit/magic-context.jsonc`). Bare model IDs (for example `gemini-4-carbon-low`) and provider-prefixed IDs (for example `companion/ocgo-deepseek-v4.1-flash-low`) are both accepted, along with `effort`, ordered `fallback_models`, and per-task `dreamer.antigravity.tasks.<task>` overrides:

```jsonc
{
  "historian": {
    "antigravity": {
      "model": "gemini-4-carbon-low",
      "effort": "high",
      "fallback_models": ["companion/ocgo-deepseek-v4.1-flash-low"]
    }
  },
  "dreamer": {
    "antigravity": {
      "model": "gemini-4-carbon-low",
      "effort": "low",
      "tasks": {
        "verify": { "model": "companion/ocgo-deepseek-v4.1-flash-low", "effort": "high" }
      }
    }
  }
}
```

You can also set the user-level global **`default_model`** once for all harnesses; it applies whenever a harness block (including `historian.antigravity` / `dreamer.antigravity`) omits its own primary `model`. Store only the **environment variable name** in `api_key_env` — never paste a raw API key into config:

```jsonc
{
  "default_model": {
    "model": "gemini-4-carbon-low",
    "provider": "google",
    "api_key_env": "GEMINI_API_KEY",
    "fallback_models": ["companion/ocgo-deepseek-v4.1-flash-low"],
    "apply_to": ["historian", "dreamer"]
  }
}
```

`default_model` is user-level only (ignored in project config). Setting `embedding.provider` to `"off"` disables embeddings and keeps `ctx_search` on SQLite FTS5 fallback.

## Build, Validate, and Install

Run from the repository root:

```bash
bun run --cwd packages/antigravity-plugin typecheck
bun run --cwd packages/antigravity-plugin test
bun run --cwd packages/antigravity-plugin lint
bun run --cwd packages/antigravity-plugin build
agy plugin validate --strict packages/antigravity-plugin/dist/plugin
mkdir -p ~/.gemini/config/plugins/magic-context
cp -R packages/antigravity-plugin/dist/plugin/. ~/.gemini/config/plugins/magic-context/
```

Tests use isolated temporary SQLite databases (`mkdtempSync(join(tmpdir(), "mc-agy-test-"))`) and temporary `XDG_CONFIG_HOME` / `XDG_DATA_HOME` / `HOME` trees so they never open or mutate `~/.local/share/cortexkit/magic-context/context.db`, `~/.config/cortexkit/magic-context.jsonc`, or the user's live Antigravity brain directory.
