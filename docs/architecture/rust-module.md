# The Rust module (ck-mc)

`ck-mc` is Magic Context for sessions that live in an llm-runner instead of a host with the plugin (see [Where the transform runs](../../ARCHITECTURE.md#where-the-transform-runs)). It is a module of the subconscious daemon (subc), built from `crates/mc-module`. The runner holds the conversation and renders every request. ck-mc decides how the history is shortened and says so as a **view**: a list of edits (the history head, drops, placeholders, the cut) that the runner applies to every request until a newer view replaces it.

The TypeScript transform is the specification. ck-mc must make the same decisions, lane for lane; the differences it is allowed are listed, with their reasons, in `crates/mc-module/src/pass_decision_tests.rs`, which checks ck-mc against a decision table generated from the TypeScript gates.

## What it talks to

ck-mc reaches a runner only through published contracts, and no Magic Context policy runs in the runner:

- **Compaction provider** (`cortexkit-role-compaction`): Setup when a session attaches, a notice after each step, a ride when the runner is about to rewrite the provider cache anyway or the next request would not fit, and the views ck-mc publishes in reply.
- **Step-transform provider**: the `pre_user` hook, which adds a time marker and a memory hint to a person's message before the runner stores it (`pre_user.rs`).
- **Tool provider**: `tool.catalog` and `role.describe` declare the five tools (`ctx_reduce`, `ctx_expand`, `ctx_note`, `ctx_memory`, `ctx_search`) and the guidance text; the runner forwards the tool calls (`catalog.rs`).
- **llm-runner** (`cortexkit-role-llm-runner`), called by ck-mc: `session.entries` to read messages it has not seen, `session.applied_view` and `session.apply_view` to learn and set the view outside a step, and `session.send` to run its summarizer in a child session on the same runner.
- **Another tool provider's `reader` preset**, for the nightly tasks that read the project's code (`dreamer/plan.rs`): read and search tools only. When the provider can confine them to the project folder (`tool-catalog-confine-reader/v1` in its `role.describe`), both ck-mc's own request and the child's plan ask for that, and a refusal means the task has no reader, never an open one.
- **Routing** (`routing/v1`): ck-mc never picks a model. It states what a run needs, and the routing provider answers a model (`routing.rs`).

Two read-only services answer other modules without touching a session's work: app reads for the desktop and phone apps (`app_read/`: the context map, summaries, search, the reason for the last cache rewrite) and context reads for the speech module (`context_read/`).

## Where the code is

Paths are under `crates/mc-module/src/` unless a crate is named explicitly. `mc-module` serves the daemon and re-exports the lower crates. `mc-summary` owns the historian and history head; `mc-view` owns the request view. `mc-search` owns search, message indexing and upkeep; `mc-ports` owns settings and the runner, service and provider interfaces they use. `mc-db` owns the context store, migrations and memory writers; it uses `mc-base` for text, token, clock, and storage utilities. A lower crate never depends on a higher one.

| File | Role |
|---|---|
| `lib.rs`, `main.rs` | Crate overview and the binary: serve under subc, or run an offline command (`move-in`, `rekey-runner`). |
| `transport.rs`, `module.rs` | The subc handler and the router. Every session has one worker that runs its jobs in order, so session state needs no lock. Notices are acknowledged before their work runs; rides and tool calls wait for their answer. |
| `session.rs` | One session's state and everything that happens to it: Setup, notices, rides, refusals, summaries arriving. |
| `mc-view/src/pass.rs` | The pass decision: when a session may build a new view. |
| `mc-view/src/lanes.rs` | The kinds of reduction a view carries: queued drops, the age sweep (old tool output and old notices), duplicate and superseded output, reasoning clearing, text compression of old messages, the emergency drop. |
| `mc-view/src/view_builder.rs` | Builds the next view from the previous one and checks it with the functions the runner uses (`cortexkit-compaction-view`), so ck-mc never publishes a view the runner would refuse. |
| `mc-view/src/index.rs` | A compact index of the transcript from the last cut on. It grows from notices and reads; ck-mc never walks the whole conversation per step. |
| `mc-dreamer/src/` | Scheduled maintenance, the keeper, the dreamer lab, and documentation proposals. |
| `mc-summary/src/summary/` | The summarizer: trigger, chunking, prompt, validation, the history head (`head.rs`), and the two-pass run that reconciles new facts with the project's memories (`two_pass/`). |
| `mc-view/src/reduce.rs`, `expand.rs`, `notes.rs`, `memory_tool.rs`, `mc-search/src/search/` | The five tools. Argument rules and reply text are the TypeScript tools', so an agent reads the same in both. |
| `mc-view/src/nudges.rs` | Reminders to call `ctx_reduce`. |
| `store.rs`, `mc-db/src/store_text.rs` | ck-mc's own store, `sessions.db`, and its content-addressed text references. |
| `mc-db/src/context_db.rs` | Access to `mc.db`, the module's knowledge and history store. |
| `mc-ports/src/memory_context/`, `memory_sync/`, `mc-db/src/memory_profile/`, `mc-db/src/workspace.rs` | A session's project, workspace and memory profile; sync of new memories to the backup service. |
| `mc-search/src/upkeep.rs`, `mc-ports/src/embedding.rs`, `mc-db/src/chunk_embedding.rs` | Background project work: memory and commit vectors, commit indexing. |
| `signed_floor.rs`, `move_floor.rs` | Two entries a view must respect. The signed floor: some models sign their reasoning against the bytes before it, so the runner strips that reasoning up to a recorded entry whenever the request's tool list changes, and ck-mc must not count or edit what is already gone. The move floor: the entry a moved session's first view cut through. |
| `move_in.rs`, `move_renumber.rs`, `rekey.rs` | Offline tools: move a session from a standalone host or another runner, and rename a runner in the store. |
| `agent_data/` | The `agent-data/v1` participant: moving a runner session's data to another machine (below). |
| `harness_switch.rs`, `harness_switch/` | The `mc-harness-switch/v1` service, admitted only to Agent Coordination (prefrontal, the module that runs a harness switch, when a person moves an agent's chat to another harness on the same computer): `move.check` and `move.run` run the `move_in` mover on its own task and connections, for a move list read page by page from the runner that sealed it, while both chat names are held in the agent-data gate (`agent_data/gate.rs`, the in-memory list of chats a move holds, which every request for a chat checks first; while a chat is held no other move may take it, and during `move.run` it is not served at all). Before the mover starts, the chats' workers finish their jobs and are discarded, and the serving store refuses their saves while the move holds them. A finished move's answer is the mover's receipt in `sessions.db`. A repeat of a finished move is answered from that receipt by a read-only read (`stored_reply`), the same in the running process and after a restart, without reading the list again, holding the chats or touching their workers. A `mc_harness_switch:<harness>:<session>` row in `schema_migrations_meta` ties a started move to its list's SHA-256 and to the mover's checksum of the list's messages (a row without that checksum, written by an earlier build, sends a repeat through the full path); retire (`retire/`, which deletes a retired agent's chat data) classes it as a move record, owned through the mover's fence of the same name and deleted with it (the fence is the mover's own row for the chat in the same table, keyed by `move_in::fence_key`, which marks the chat as moving or moved; a `mc_harness_switch` row left by a crash before the mover's first write has no fence, stays, and is counted by `ck doctor`). A switch hold counts for retire as a move that holds the chat, and a chat a retire holds or closed is refused before any switch hold (`session_retired`, or `chat_held` with `retire_deciding`). Which `switch_id` asked is remembered only in the running process, and never answers before the questions a first call asks: every operation first asks `first_call_questions` (a retire of either chat, an old chat that moved away and whose new chat no longer holds the saved reply, another holder, the agent-data journal's word for a move operation, and the gate's word for `wrapup.start`); a move operation asks its in-memory questions again last (`last_look`), with no await before the memory answers. A finished move is not remembered in memory at all, and a check only when it passed; a work's entry is settled before its answer is handed out. Switch holds in the gate are keyed by the chat's harness and session as two fields. `summarizer.watch` registrations are keyed by the chat's runner, harness and session as separate fields. Gate changes made under the journal's lock are told to their followers after that lock is released. `wrapup.start` (in `harness_switch/wrapup.rs`) hands the chat to its session worker (`Job::SwitchWrapup`), which restores a cold chat from its saved state, brings it up to date with the shared read-and-adopt step (`Session::switch_bring_up`, reads only) and accepts a wrap-up that keeps no recent message (keep 0) through `Session::accept_wrapup`, the same acceptance a person's "Summarize history" command goes through (`session/wrapup_switch.rs`). `summarizer.read` is the apps' `summarizer` section; `summarizer.watch` follows the chat's watch for the desktop and phone apps and the gate's own change channel (every hold taken or let go, by a switch, a retire or an agent-data move, and every move the gate learns), and hints only when that object changes, or the gate's answer for the name (its refusal for the chat, if any) changes. |
| `mc-base/src/calibration.rs`, `mc-base/src/count.rs`, `mc-base/src/tokens.rs`, `mc-view/src/prompt_notes.rs` | Token estimates and window geometry, including the notes a runner sends outside the transcript. |

`crates/mc-tokenizer` is the token estimator. `crates/mc-mock-runner` is a runner used only by tests.

## How a pass runs

A pass runs on a Setup, a notice or a ride, never on every step. A step that gets no new view is a cache hit by construction, because the runner re-applies the same view.

1. The notice or ride brings the newest usage reading and names the entries that changed. ck-mc reads only what it has not seen and updates its index.
2. `pass.rs` decides whether this pass may rebuild: usage at the execute threshold with no summary on its way, a ride that says the request's bytes change anyway or the request would not fit, or usage in the force band (at or above `max(85%, execute threshold + 2)`), where a pass stops waiting for a summary. A ride that only says the provider lost its cache permits nothing. A reading taken under an older view than the one the runner now applies is treated as stale.
3. On a permitted pass every lane with work contributes its edits, and `view_builder.rs` publishes them as one view. A summary that finished earlier lands in the same view: the history head is re-rendered, and the runner leaves out the messages covered by the summary. The two cleanup rules below contribute only when other edits change the view or the runner says the request prefix is changing anyway.
4. The runner accepts or refuses the view. A refusal names its reason; ck-mc sets aside only what the refusal names and keeps everything else queued.

A file read outside the protected tail of recent tool calls can go whole when a later successful read of the same path was returned whole and covers the lines the older read asked for, or when the later read repeats the same request. Neither result may have file attachments. A failed `read`, `edit`, or `write` can also go whole after a successful retry of the same tool on the same path. For lookup tools the retry must have identical arguments; command failures such as `bash` are kept. The later result must still be visible in the view. As with other drops, `ctx_expand` recovers the original.

The summarizer runs beside the session's worker, since a run can take minutes. Its result comes back as a job of its own.

## Stores

- **`mc.db`** is the module's store for summaries, memories, notes and the search index. ck-mc runs its own schema migrations there. Writes are short `BEGIN IMMEDIATE` transactions. The standalone plugin keeps a separate `context.db`.
- **`sessions.db`** is ck-mc's own (`store.rs`, schema version in `SCHEMA_VERSION`): per session, the decisions that are not in the runner's transcript or view and must survive a restart, such as held drops and the state of the last view. Views themselves are not kept: after a restart ck-mc takes the runner's current view from the runner. A `sessions.db` newer than the build is refused without being changed. A running module holds a shared lock on `sessions.db.lock`, so an offline tool refuses to run while the module does. A chat starts afresh only when the store has no row of it. While its row, or its summaries in `mc.db`, can't be read, its Setup and notices wait in order, tool calls and commands are refused, nothing is saved for it, and the read is tried again after 1 to 60 seconds. The wait ends after ten minutes, or at once when SQLite says the file is damaged: the waiting jobs are dropped and the runner's next notice is answered `setup_required`, as after a crash that lost them (`module/saved_state.rs`). One summary that can't be decoded stops nothing: it is left out and named in the log, and if it is the newest, its messages are summarized again and it is copied to a file before the new summary replaces it (`context_db_damaged_summaries.rs`). A row that can never be decoded is copied unchanged to `unreadable_states`, a table made with the first such row, with the texts it refers to, and the chat goes on with the members that still decode (`store/saved_state.rs`).

Back up and restore the two together. A backup still copies them, and the runner's own chats, minutes apart, so after a restore the three can be from different moments. The chat's next Setup sorts that out, and every message is then in a summary the model sees, sent as it is, or removed by an edit that names it. The cut never lies beyond the summaries `mc.db` holds: if `sessions.db` names newer ones, ck-mc trusts `mc.db`, moves the cut back to the summaries that exist, rebuilds the head, and lets the summarizer cover those messages again, once. Summaries past the saved cut are shown with the next rebuild. If the runner's chat is the older one, the view it applies is taken over, with the head rendered afresh when that view is from before the last fold, and summaries of messages it no longer has are forgotten: up to three always, and more only when all of them were written within an hour of the newest summary and the transcript is recognizably the same chat. Any larger loss looks like a runner fault rather than a restore, and the chat is held, with nothing forgotten, until the runner has the messages again.

After taking the serving lock, ck-mc uses `mc.db` if it exists. Otherwise it checks `context.db` read-only. Schema 106 or later belongs to the module: ck-mc checkpoints and closes it, renames the main file to `mc.db`, removes the empty SQLite companions and syncs the directory. Schema 105 or earlier belongs to the standalone plugin: ck-mc leaves its main file and WAL unchanged, and creates a fresh `mc.db`. `MAGIC_CONTEXT_DB` still selects the module's store path; a path ending in `context.db` selects `mc.db` in the same directory.

Engram's `magic-context/context-db` entry keeps its ID. A backup generation can record either filename; Engram must validate that the entry is at least schema 106 and restore it to the current catalog path `mc.db`, not beside an existing `mc.db`. If an older module backup lands as `context.db` on an empty target, startup adopts it. A plugin store at schema 105 or earlier is not a valid restore for this entry.

### Memory keeper storage

Schema 116 adds these tables to `mc.db`. They stay on the keeper's computer: chat moves, agent-data archives and memory sharing do not carry them. One thing does travel: `keep`, with or without a proposal number, also writes `keeper_kept` into the memory's metadata, with the hash of its text and the date of the next look. The keeper of another computer then leaves that text alone until the same date. Dates are the keeper host's local `YYYY-MM-DD`; deadlines are Unix milliseconds. A pass keeps its start date even if a session resumes after midnight.

A legacy project rekey leaves keeper records under the original key, and the keeper judges memories under the new key afresh.

| Table | Key and state |
| --- | --- |
| `keeper_memory_state` | `memory_id`. Next look, interval, the last verdict, confidence and revision, a revision-specific too-large deferral, and watched files. A memory is due before its next look when somebody other than the keeper changed its text or a watched file changed; a new importance or a checked date raises its revision without making it due. |
| `keeper_passes` | `run_id`. Stores the project, start date and project folder (for recovery). `open` can run sessions; `finalized` finished normally, including an empty pass; `closed` will start no more sessions. |
| `keeper_sessions` | `(run_id, session_index)`. `planned` has not shown its group of memories; `started` has shown it and can be recovered, once the project was seen in this process and its memory pack is known; `finalized` finished processing saved verdicts; `closed` does not run or finalize further work. Stores the deadline, shown lines (name, worktree path and commit), facts submitted for later sessions of the pass, and the number of memories judged without an embedding vector from the configured model. |
| `keeper_session_memories` | `(run_id, session_index, memory_id)`. A position identifies a memory selected for judgement, with a slot reserved until shown or released. A null position is search-only. `shown` means the keeper sent that memory to its model session for judgement; `revision` is the recorded revision, and `conflicting` marks a different revision observed later. |
| `keeper_verdicts`, `keeper_receipts` | Both keyed by `(run_id, session_index, memory_id)`. Resubmission replaces the saved verdict, route and watched files. A receipt is `applied` for a committed change or keep/unsure state, `proposed` for an opened proposal, and `refused` for a verdict that will not be retried. |
| `keeper_proposals` | `proposal_id`, a never-reused number. Stores the subject and optional survivor revisions, payload, evidence, watched files and date last listed. At most one `open` proposal per memory; `accepted`, `declined` and `superseded` are closed. Two open proposals can contradict each other, such as a merge in each direction. The daily list and the `ctx_memory` pages offer only the newer one; the older stays `open`, is not marked as listed, and is offered again once the newer one is answered, if it still applies. |
| `keeper_daily_slots`, `keeper_daily_slot_counts` | `(project_id, pass_date, memory_id)` for charged slots; `(project_id, pass_date)` for their count. Inserting a new slot increments the count, capped at 240. A repeated show inserts nothing. The count survives a permanent deletion of the charged memory. |
| `keeper_list_items`, `keeper_list_item_memories` | `item_id` and `(item_id, memory_id)`. Items are `proposal`, `change` or `undecided`, ordered by insertion. Null `list_date` means queued. Keep links to every memory the item names or quotes, including a merge survivor or a member of a refused group, even after assigning the item to a list. |
| `keeper_daily_lists` | `(project_id, list_date)`. Unsealed rows can collect items. A sealed row without publication state emitted nothing. `pending` has an immutable body and digest awaiting acknowledgement, `published` was acknowledged, and `removed` is a sealed date whose body was purged. |

Watched files record a line name, line-relative path and SHA-256. End conditions and their prior expiries remain on the memory, not in these tables. Permanent memory deletion, including a permanent deletion received from a replica, removes the matching keeper rows in the same transaction. If an assigned item contains that memory, the sealed list keeps its date but loses its body and digest. Reading the daily list event then reports that the deletion removed the list; no replacement is published.

To rehearse on a copy, first make a separate schema-115 database with SQLite `VACUUM INTO`. Open the copy with the schema-116 module to migrate it, then stop the module. Run `ck-mc rollback-context-116 --db PATH --check` and `ck-mc rollback-context-116 --db PATH` against that copy. If the copy contains keeper state, both commands require `--give-up-keeper`. The downgrade discards local keeper records, not changes already written to memories or their history. To check the result with a schema-115 binary, run its `rollback-context-115 --db PATH --check --give-up-imports`; the check opens the store at exactly schema 115 without performing another downgrade.

## Memory read limits

Agent memory reads intersect ownership with the reader's checked memory-pack
chain. The full-text index's relevance score (`bm25`) uses statistics from
its whole corpus, including rows the reader cannot see. Hidden text and ids are not
returned, but changes in term rarity can affect the order of readable rows.

A same-owner, same-category write can still encounter SQLite's uniqueness
constraint on the normalized text. For an unreadable match, the tool says
`not saved: this text is already stored` without naming, describing or
refreshing the other row. This is a residual signal for a caller who already
guesses the text and filing category in the same owner.

The keeper reads only its project's memories, never workspace or agent memories.
Scheduled work uses the project's validated memory-pack chain, and reviews the
categories that the chain's keeper task names. Startup recovery needs both, so
the saved verdicts of a stopped session wait until the project was seen in this
process; they are applied before its next keeper run. A verdict on a row that
the present pack hides is dropped unread. Facts
carried between keeper sessions are replayed only under the memory-pack digest
that produced them.

Person review checks the recorded package origin of pending observations
before it reads them into a prompt. An observation without an origin counts
as a base observation: no restricted pack existed before origins were
recorded. The review's filing rules are unchanged.

On upgrade, an unanswered historian first turn whose old prompt included an appended search hint may be sent once more: the new render omits the hint, and restart recovery still requires an exact prompt identity.

## Moving a session to another machine

`agent_data/` lets ck-mc take part when Entorhinal moves an agent to another machine (the `agent-data/v1` contract). Per runner session it carries, through Engram's session door (the per-session export and import that Engram runs for every module when an agent moves), the session's `mc.db` rows: summaries with their events, scores and facts, session notes, the project link, the committed publications that still hold facts waiting for the summarizer's second turn, and what the memory and note numbers in the chat mean (below). `sessions.db` state, search indexes and project memories stay behind; the runner carries its applied view, and ck-mc adopts it at the first Setup on the destination.

- **Old numbers.** Each computer numbers its memories and notes itself, so a number in a moved chat can be another memory on the destination. A snapshot lists the number and global id of every memory the chat can name, and the install keeps the pairs that mean another memory there, or none, in `session_moved_numbers` (`moved_numbers.rs`, schema 122); a note is kept with the number it got. `ctx_memory` and `ctx_note` look numbers up there inside the transaction that changes the row: a number with one clear meaning works, any other is refused with the texts it can mean, and nothing is changed. A pair is deleted when an answer or a head the runner confirmed shows the model what the number means here. The list is left out of the move's baselines, so it never makes a copy look changed.
- **The flag.** Serving moves is off unless the build says otherwise. The `agent-data` Cargo feature (off by default) turns it on. A build with debug assertions or with the feature also reads `MAGIC_CONTEXT_AGENT_DATA` (`1` or `0`). A release build without the feature ignores the variable and never serves a move. With the flag off, the manifest declares no `agent-data` service and its requests are refused.
- **The gate.** Every move is recorded in `agent-data/journal.json` beside `mc.db`, and the journal is enforced in every build, flag on or off. A session frozen at the source, or staged or being installed at the destination, is refused `session_moving`. A session released to another machine is refused `session_moved`, and the refusal names the new holder. Both refusals apply to Setup, notices, rides, tool calls, app and context reads, `ck-mc move-in` and `ck-mc rekey-runner`. A journal that cannot be read refuses every session. At startup an install the journal records as started is finished, and the files of ended moves are deleted. Jobs a frozen session's worker holds live only in memory, so a crash loses them: after the move is aborted, the runner's next notice is answered `setup_required`.
- **Accepted losses.** Note numbers change on the destination, since a note's number is its row id there. A publication travels only while it holds a waiting fact. If the destination decides all of a moved publication's waiting facts, a later move back leaves that publication out, and the original machine's install deletes its hidden copy, decided facts included. The destination keeps the decided rows, and the memories they made sync through Engram on their own.

For app reads and watches, `session_moved` and `session_moving` include `detail.session`, the first refused session reference exactly as the request supplied it.

## Moving a runner session on the same machine

`ck-mc move-in` reads a JSON request on standard input. For a runner-to-runner move, set `source_runner_entries: true`, give the destination `session` (runner, harness, session id), and name the old key with `source_harness` and `source_session`. Hold both chats against writes until the move finishes. Other chats can keep running. A translated move requires a different, unused harness/session key and opens both stores at their current schema versions without migrating them. A refusal may still leave a new `sessions.db.lock` file.

Give the destination's `preset` (`head`, `worker`, or `reader`) and `model` (an object with string `provider` and `model` members, and optional string `variant` and `service_tier`). `context_window` and `output_reserve` are unsigned token counts; `now` is unsigned milliseconds since the Unix epoch. Set `rules` to the destination provider's rules, with two string members: `history_edit_cost` (`suffix` re-reads from the first edit, `full_resend` re-reads the whole prompt) and `signed_parts` (`none` adds no constraint, `bound` requires the rendered history before a kept signed or encrypted part to stay unchanged).

The `messages` array is in transcript order. Each row has:

| Field | Meaning |
| --- | --- |
| `source_entry` | The old ordinal, or explicit `null` when the source has no entry. Required on every row. |
| `entry` | The new ordinal, or `null` when the destination does not keep this row. Numbered entries start at 1 and have no gaps. |
| `mid` | The destination's exact id, including any `.<n>` suffix on a repeated id. If there is no destination entry, use the source id as a placeholder. |
| `source_mid` | Optional. The exact id stored by the source for a row with a `source_entry`. If absent, the old id is `mid`. |
| `added` | `true` for a destination-only entry owned by the preceding numbered source row, such as a tool-results entry. Set `source_entry` to `null` and omit `source_mid`. |
| `merged_into` | Optional on a numbered source row with `entry: null`. Names the numbered, non-added destination entry carrying its text. A row without this field and without a destination entry is left out. |

`newest` names the last numbered destination entry: its unsigned, JSON-safe `ordinal`, its message id `mid` (a string), and its `digest` (a string from the runner). Optional top-level `tag_floor` is the highest tag number the source runner exported. Sample requests, including forward and reverse translations and a refusal, are in `crates/mc-module/testdata/harness-change-move/`.

The reply returns a versioned `view` with its checksum and a `tag_checkpoint` at least as large as `tag_floor`; the destination runner installs both. A runner-to-runner reply also includes `source_state_kept: true`: the source's saved state remains available for rollback, but the destination does not reuse the source's edits. An old worker may leave rows during the move. The mover deletes derived search rows under the old name and reports other remaining rows as `late_source_rows` (table names and counts). Unmapped full-text rows under the old name stay where they are and are not counted. `source_advanced: true` means a late row named a message absent from the source list; the runner should not install the view.

A move is translated if the harness/session key changes or any row has `source_mid`. When it is translated, every destination entry before `newest` must fall inside a mapped summary range. The mover refuses an uncovered entry rather than hide an unsummarized message. It cuts through at most the predecessor of `newest`; the caller must ensure that the newest message does not contain tool results for calls the cut would hide. The previous runner's edits to individual message parts, such as dropped tool output or replaced text, are not carried.

For `merged_into`, search joins the indexed text in source transcript order into one row for that destination entry. Its stored runner digest is empty: the joined index text did not come from a runner read, and a later read replaces that row with the runner's text rather than appending to it. Citation ranges can use the merged entry; summary and super-summary ranges cannot. A fact block, observation, or chunk embedding with no destination entry of its own uses a merged entry where available, else the nearest earlier entry, else the first. Nonzero `fallback_ranges` and `consolidated_blocks` in the reply count those ranges and the fact blocks absorbed into another block of the same publication, respectively.

The mover stages an executable plan without changing the chat, then rechecks the source and destination and writes provisional `state: "moving"` fences under both harness/session keys in `mc.db`. Startup and Setup refuse both keys with `session_moving`; an old worker also checks the fence around a view rebuild. A read of an already-running old chat may still show incomplete data until Setup discovers the hold. Once the provisional fences exist, a failure is reported on standard error as JSON with `code: "move_incomplete"` and `detail: {"rerun": true}`. Keep the source held and rerun the same request; resumption gives the same rows and reply, not necessarily the same SQLite file bytes.

### What the operator does on each outcome

Both chats stay held from before `move-in` until the last step of this table: the operator's tooling stops new turns and sends for the old chat and does not start the new one, so that nothing writes to either while the move runs. The table is for a move to a new harness/session key.

Do not run `ck-mc move-in` for a chat that the app is moving to another harness (the `mc-harness-switch/v1` service). The command cannot see that service's hold on the chat. If both run, whichever first commits the mover's staging write (the transaction that checks the move records and publishes the move plan) goes ahead, and the other is refused. The service will not finish or answer for a move the command started: it answers `chat_held` (cause `started_outside_service`) for an unfinished one and `session_already_moved` for a finished one.

| Outcome of `ck-mc move-in` | What it means | What to do |
| --- | --- | --- |
| Exit 0, reply without `source_advanced: true` | The move is recorded. | Install the reply's `view` and `tag_checkpoint` on the destination, then let the destination take over. `late_source_rows` is information only. |
| Exit 0, reply with `source_advanced: true` | The move is recorded, but the old chat was written to while it moved, so the prepared view may not show its newest message. | Stop. Do not install the view, do not let the destination take over, and do not undo anything. Keep both chats held and tell the person. |
| Error with `code: "move_incomplete"` and `detail.rerun: true` | The move has started and is not finished. | Run the identical request again: same source name, same full destination key including the runner, same message list. Try a few times, seconds apart. Never abort here and never send a different request. If it still does not finish, keep both chats held and tell the person. |
| `chat_held` naming an install or archive restore | One of the chat names is already held. Nothing of either chat was changed. | No move needs cleanup. Run the same request again after the install or restore finishes. |
| Any other error | Nothing of the chat was changed. The mover's own unfinished preparation may remain in the store; the next attempt replaces it. A refusal may also leave a new, empty `sessions.db.lock` file. | Abort is safe: release the hold, and the chat continues under its old name. |
| No reply arrived (the command was killed, or its output was lost) | Unknown. | Run the identical request again. A finished move returns its saved reply byte for byte and writes nothing. Once the destination saves its own state or an install replaces it, the answer is `session_already_moved`; the old saved reply no longer applies. |

Finish an unfinished move with the build that started it before upgrading. The search indexer checks the local move fence before each write transaction. Once the provisional fences commit, indexing stops under both names until the destination is ready. Index writes that committed during planning can still leave rows for the final cleanup. Running the mover alongside a module from an older build, or with another program writing directly to the store, is not supported.

Writes that add or rewrite message search text are sized to keep write-lock holds under 100 ms, but a rare SQLite index merge can exceed it (one step took 115 ms on a copy of a real store).

A harness change that keeps the session ID, which no shipped converter produces, reads an indexed range of that chat's own message IDs under the write lock and grows with the chat's indexed messages rather than the store size (about 154 ms at 300,000 messages in a fixture with 20 million unrelated search rows).

A harness change may keep the session id only when every message keeps its id and position, with nothing added, omitted, reordered, or merged. Otherwise use a new session id; `refuse-kept-session.json` shows a request that answers `session_id_kept` before changing the chat. When all ids and positions are unchanged, the full-text search rows, rowid map, and oversized-message markers are shared by both harness names and are left intact; only the harness-owned metadata needs to move.

For a kept session id, the mover checks every message id the store's search metadata holds and each summary's first and last message ids against the list. An id stored only in a search row and its map is not checked, and the mover does not rewrite those shared rows.

Final fences replace the provisional fences. They record `version`, `state`, `runner`, `harness`, `session` (the destination), `source_harness`, `source_session`, `source_runner_entries`, `tag_checkpoint` (the same high-water mark returned to the runner), `cut`, `view_version`, `view_checksum`, and `moved_at`. The source fence also records any late-row result so a retry can return it. An incoming runner move is a valid source for another move only after its fence commits and then only to a fresh destination. The next fence's `previous_move` is the whole overwritten incoming runner fence, including any earlier `previous_move`. A first runner move after import from the standalone Magic Context 0.49 plugin does not include that import's fence. The original source state in `sessions.db` stays where it was.

A score selection written after planning can move with the revision it names; the prepared first view does not change to reflect work that arrived later.

If the reply is lost after a name-changing move commits, resend the same source name, complete destination key (including runner), and message list. The mover returns the saved reply from the destination's session state, byte for byte and without writing. Once the runner saves the destination state or an install replaces it, or if the keys or list checksum differ, retry can answer `session_already_moved` instead.

A move of a chat already on a runner must change its harness (such as OpenCode 2 or Claude Code) or its session name within that harness. Use `ck-mc rekey-runner` to change only the runner. A host import, whose request does not carry source runner entries, can still keep the same name.

To rehearse on closed SQLite copies outside the module's live data directory, provide the directory holding `mc.db` and `sessions.db`, both harness/session keys, and the complete request:

```sh
cargo run -p mc-module --example renumber_rehearsal --locked -- \
  --runner-move /path/to/closed-store-copies opencode2/old-id claude-code/new-id request.json
```

The rehearsal works on a second disposable copy. Its read-only pass checks the same preconditions as the move and reports coordinate obstacles, unmapped search rows, and repaired ranges before staging any writes. On success it reports the destination's row counts by table, the cut, and the tag checkpoint.

### Limits of the summary boundary checks

- The pre-check accepts removing a row and inserting an equal number between the two matching boundary ids that pin the range (one from the summary and one from its neighbour): no surviving summarized message is lost, but the inserted rows are covered by a summary that never summarized them.
- The legacy renumbering path that keeps the chat key and message ids, which no public move reaches, heals a missing end id to the highest covered row, which can be an added results row.

## Reminder limits

- The module keeps only the last send of each reminder kind, so an ordinary reminder that was superseded while queued can be lost when its replacement also expires unread.
- Rolling back to a build without reminder tracking discards the send records when it saves the session, so reminders already recorded as sent are no longer checked or retried on expiry.

## Testing and placing

- `cargo test -p mc-module` runs the unit tests and the scenario suite (`tests/scenarios/`), which drives whole sessions against the mock runner.
- `scripts/wire-gate.sh` runs `tests/wire.rs` against a real subc daemon and the mock runner.
- Pinned bytes: `testdata/` holds goldens generated from the TypeScript plugin (the summarizer prompt, the history head, decay, the tool catalog) and the sample replies the apps decode. A change that moves one of them is a change to what models or apps receive.
- `scripts/place-ck-mc.sh` places a signed build: it keeps the previous binary as rollback, checks both store versions, restarts the module and verifies what is running.
