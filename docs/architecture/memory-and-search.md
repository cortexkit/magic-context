# Memory and search

Magic Context keeps a durable knowledge layer beside the context window: project memories, workspaces that share them across repositories, embeddings, and indexes over raw messages and git commits. `ctx_search` queries all of it in one call, and the transform surfaces new memories through `m[1]` without busting the cached prefix.

Paths are relative to `packages/plugin/`.

## Where the code is

- `src/features/magic-context/memory/storage-memory.ts`, `storage-memory-fts.ts`, `storage-memory-embeddings.ts`: memory rows and their indexes.
- `src/features/magic-context/memory/constants.ts`: categories.
- `src/features/magic-context/memory/project-identity.ts`, `storage-identity-merge.ts`: project identity.
- `src/features/magic-context/memory/memory-visibility.ts`, `src/features/magic-context/workspaces.ts`: who can see and change which memories.
- `src/features/magic-context/storage-memory-mutation-log.ts`: the cache-neutral change log behind `<memory-updates>`.
- `src/tools/ctx-memory/`, `src/tools/ctx-search/`, `src/tools/ctx-note/`, `src/tools/ctx-expand/`: the agent tools.
- `src/features/magic-context/memory/embedding*.ts`, `src/features/magic-context/project-embedding-registry.ts`, `compartment-chunk-embedding.ts`: embeddings.
- `src/features/magic-context/search.ts`: unified search.
- `src/features/magic-context/message-index.ts`, `message-index-undo.ts`, `message-index-sweep.ts`, `message-fts-rowid-map.ts`, `message-time-backfill.ts`: the raw-message index.
- `src/features/magic-context/git-commits/`: the git-commit index.
- `src/hooks/magic-context/auto-search-runner.ts`, `auto-search-hint.ts`: search hints on new user prompts.

## Memories

A memory is a short project-scoped fact. New writes use five categories: `PROJECT_RULES`, `ARCHITECTURE`, `CONSTRAINTS`, `CONFIG_VALUES` and `NAMING`. Older rows may carry legacy categories, which stay readable and are mapped to the current set as the dreamer's curate task touches them. Rows carry a normalised-content hash for exact deduplication, an importance and scope classification, retrieval counts, and verification state maintained by the dreamer.

A project is identified by `git:<root commit sha>` when the directory is a git repository and `dir:<hash>` otherwise (`project-identity.ts`). Transient git errors get a cooldown instead of flipping identity; `storage-identity-merge.ts` merges rows when two identities turn out to be the same project, with an audit log, and the CLI exposes it as `doctor merge-identity`.

Memories come from three writers: the historian's fact promotion (when `memory.auto_promote` is on), the agent through `ctx_memory`, and the dreamer. `ctx_memory` offers `write`, `update` (optionally with a new category), `archive`, `merge` and `get` to primary agents; `list` is reserved for dreamer tasks. Primary agents can only mutate their own project's memories. Duplicate detection on `update` is scoped to the target project, category and hash inside one immediate transaction. When `memory.enabled` is false, `ctx_memory` is not registered on OpenCode (Pi registers it but refuses for memory-off projects), memory guidance is removed from the system prompt, and every memory-derived prompt surface is suppressed.

### How memories reach the prompt without a bust

The baseline memory block lives in `m[0]`. Changes made during a session go through `m[1]`:

- Additions surface through a `maxMemoryId` watermark: anything newer than what `m[0]` rendered is shown in `m[1]`.
- `update`, `archive` and `merge` write a row to `memory_mutation_log`, rendered in `m[1]` as a `<memory-updates>` delta.

Both are folded into `m[0]` on the next natural HARD fold. Only changes made from outside a running session (the dashboard) bump `project_memory_epoch`, which does force a fold, because an external editor has no other way to signal a live session. `ARCHITECTURE.md` (the protected `m[0]`/`m[1]` section) is the authority on this contract.

## Workspaces

A project belongs to at most one workspace (`workspaces`, `workspace_members`). Member sessions read the union of all members' memories, labelled with their repository, but only for the categories the workspace shares (`share_categories`, default `["CONSTRAINTS"]`). Sharing is read-only: an agent can never mutate another project's memory. A workspace fingerprint (sorted member identities, epochs and shared categories) is cached with `m[0]` (`cached_m0_workspace_fingerprint`), so a membership or policy change causes one HARD fold.

## Embeddings

Vectors are stored as plain SQLite blobs and compared in memory with `Float32Array` cosine similarity. There is no vector extension because `bun:sqlite` cannot load extensions. `saveEmbeddingIfHashMatches` stores a vector only if the memory's content has not changed while the provider call was in flight.

Providers (`embedding.provider`):

- **`local`** (default): Transformers.js with ONNX. `embedding.local_runtime` chooses the runtime: `auto` uses the native `onnxruntime-node` under Node and on Bun 1.4.0 or later, and WASM on older Bun, where native teardown can crash on quit. If native loading fails the plugin falls back to WASM; the WASM runtime is pinned to one thread so idle worker threads cannot starve the host event loop. If both fail, local embeddings are disabled for the rest of the process with a warning that points at `doctor`.
- **`openai-compatible`**: any endpoint with that API; requires `endpoint` and `model`.
- **`synapse`**: the certified local embedding service in the subc daemon, reached over RPC (`embed.batch`, `models.list`), with batching, polling and restart handling. It requires a `fallback_provider` (`local`, `openai-compatible` or `off`) for when it cannot initialise, and records batches in `synapse_batch_ledger`.
- **`off`**.

The provider is resolved per project (`project-embedding-registry.ts`). A substitution guard rejects a response from a model other than the one requested, and a registration retired mid-embed discards the vectors it produced. Provider failures are classified (substitution, HTTP, envelope, transport, empty result, certification refusal, missing credential) so `/ctx-embed` can say what to fix. In tests, constructing a network-capable provider without an explicit test factory fails closed.

Memories and git commits are embedded as they are written. Compartment-chunk embeddings (windows of compartment transcripts used by search) are embedded on demand: `/ctx-embed start` drains the backlog, `/ctx-embed pause` stops it, and the active session is drained once per process automatically. Chunk-window settings are part of each chunk's identity, so changing them does not invalidate memory or commit vectors. Backfill selection prefers missing windows over stale ones, and a persistent latch stops the same stalled batch being resubmitted for an hour.

## Unified search (`ctx_search`)

`search.ts` runs one query across up to five sources: memories, raw message history, indexed git commits, compartment summaries (through chunk embeddings) and notes. It combines full-text and embedding scores, and only explicit tool calls use multi-probe message search (extracting literal symbols, commands and paths from the query and fusing their results).

Results the agent can already see are hidden: memories already rendered in `<session-history>`, and message hits newer than the last compartment boundary (still in the live tail). The tool reports how many were suppressed. `from` and `to` bound every source by date (`YYYY-MM-DD` or full ISO; `src/tools/ctx-search/date-range.ts`), backed by a per-message timestamp in the message index. Explicit tool calls increment memory retrieval counts; automatic surfacing does not, so it cannot skew promotion.

**Auto-search.** When a new user message arrives, `auto-search-runner.ts` may run a search for it and append a short, compressed "vague recall" hint to that same user message, nudging the agent to call `ctx_search` rather than injecting content. It attaches only to the triggering user message and is idempotent across passes, so it never changes the cached prefix. The hint fires only when the top score exceeds `auto_search.score_threshold`.

## The raw-message index

`message-index.ts` keeps an FTS5 index of raw message text, maintained outside the search path: live `message.updated` events write incrementally, and an asynchronous reconciler fills gaps. On OpenCode 1, `message.part.updated` and `message.part.removed` do the same for a text part of a finished message, because editing a part sends no `message.updated`; while an answer is written these events end at a lookup in memory.

**One rule holds for every writer: the index of a chat is a copy of one history, without a gap, from the first message to its end.** A live write may only replace the text of the same message at its position, or append behind the end when the message in front of it on the host is also the last one of the index. It reads that message's id together with the message, and compares the index side in the write transaction. Up to 20 messages missing in front are written with it, because OpenCode 2 announces an answer but not its question. A repair position in front of the end does not stop an append: it stands for an old text, not for a missing message. A page of the reconciler is refused when the index has another message at one of its positions. Whatever does not fit writes nothing, leaves the repair position behind, and asks for a reconciliation, which reads the messages from the host.

Because of this rule one equal id at one position proves every position before it. The common part of index and host is found that way, with a logarithmic number of single reads.

**An undo is proven by only two things:** the host announced it, or the host has another message at an indexed position. A host that merely has less of the chat proves nothing: it can be an older copy of the store. The same holds for a host without the chat. An undo that a crash hid is found when the chat goes on, because the next message does not fit. A host that shares no message with the index is another history from position 1 on, and the index follows it.

An announced undo that names a message uses the position the index has for it. For one without a name (a tree change in Pi), or with an unknown name, the host is asked; Pi compares the ids of the branch, also while its positions cannot be placed. A host that cannot be read or placed answers nothing. The undo then stays remembered in the process, and the search of that chat stays closed, until it can.

The last kept ordinal is stored first, as a `message_index_undone:<session>` key in `schema_migrations_meta` (`message-index-undo.ts`). From that commit on, searches in every process skip rows above it, so the kept part stays searchable, and no process indexes anything for the session above it. The rows are then deleted in steps of at most 100 messages or 256 KB, in the index worker on OpenCode 2 and with an event-loop turn between steps elsewhere, and the last step drops the key. Recording and removing hold the session's lock and do not wait for the quiet period after a start, because no message that follows the undo can be indexed before they are over; only the reconciliation after them waits. A live write that finds an unfinished removal, also one of an earlier process, finishes it first. So does any later reconciliation.

A reconciliation that ends before the end the host had when it began, for example because the host changed under it or could not be read, is followed by exactly one more after a second. If that one ends early as well, the session rests until the next event. A busy store is tried again every second, and a host that is not ready every minute.

A failed incremental write lowers a per-session dirty floor (`dirty_floor_ordinal`) so the reconciler rewinds and covers it. A repair replaces rows one position at a time and never deletes a row at a position the host cannot give. The floor holds only the lowest failed position, so a process takes back only the mark it set itself and that nobody changed since: every change raises `updated_at` of the progress row. The floor cannot serve as the mark of an undo, because rows above it are still valid results. The first reconciliation of a chat in a process reads the last indexed message again, because the process before may have ended while it was written.

Versions up to 0.49.162 could leave a message's old text in its search row while its source row held the hash of the new one, and could mix messages of two histories. Once per chat, after a complete reconciliation, `message-index-sweep.ts` compares every stored text with that hash and every id with the host's. It reads only the messages whose text differs; an id that differs is an undo from there on. A step ends after 100 host reads, 256 KB or 25 ms, whichever comes first, though it always finishes one read. The key `message_index_swept:<session>` holds the last compared position, or `done`. On OpenCode 2 the index worker does this, and reads before it takes the write permit.

Known limits: an edit that is not written yet dies with the process. An undo or leaving the chat drops such a write into memory, until the next reconciliation. An undo that no process recorded stays findable until the chat goes on.

## The git-commit index

With `memory.git_commit_indexing.enabled` (opt-in, independent of `memory.enabled`), the dream timer indexes commits reachable from `HEAD`, skipping merges, up to a configured age and count (defaults 365 days and 2,000 commits), and embeds their messages for `ctx_search`. Directories that are not git repositories, or have no commits yet, are parked on a 24-hour re-probe cooldown instead of logging an error every tick.

## Notes and expand

`ctx_note` stores session notes and smart notes. A smart note carries a condition that the dreamer's `evaluate-smart-notes` task compiles into a check and evaluates in a sandbox; when the condition holds, the note is surfaced to the session. Reads without ids return a one-line summary per note; reads with `note_ids` return full bodies.

`ctx_expand` recovers original content from `source_contents` and raw history, for a single tag or a range, which is why no drop or compression on the reclaim page ever loses information.
