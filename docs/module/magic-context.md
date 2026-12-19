# Context and Memory Manager

The Context and Memory Manager, Magic Context, keeps a long-running agent session inside the model's context window without losing its history, and gives agents a memory of your project that lasts across sessions and across your computers. It does this while keeping the provider's prompt cache stable, because on a long session the cached part of the prompt is most of the cost.

## What it does

**It keeps a session inside its window.** A session that runs for days produces far more text than a model can read at once. Magic Context decides what the model sees on each request:

- The agent marks tool output and messages it no longer needs. Marked items leave the prompt at the next moment the prompt is being rebuilt anyway.
- A background model summarizes older history into short summaries, each covering one stretch of work. Old summaries are themselves condensed as they age, so months of work stay readable in a few thousand tokens.
- Near the limit it removes old tool output and reasoning in one step, and it refuses a request that is proven not to fit instead of sending it.

Nothing is lost by any of this. The original text of a dropped or summarized message can be brought back by the agent at any time.

**It protects the prompt cache.** Providers bill a cached prompt at a fraction of the price, but only while its beginning stays byte for byte the same. Magic Context therefore changes the prompt rarely and in batches: reductions wait for a rebuild that happens for another reason, and several changes land in one rebuild instead of several.

**It remembers.** Agents save durable facts about a project (rules, architecture, constraints, configuration values, naming) as memories. Memories exist at four levels: for you on every project, for a workspace, for one project, and for one agent. They are shown to agents at the start of every session, and the ones that do not fit are searchable. Agents also keep notes: work they intend to return to, including notes that wait for a condition, such as a pull request being merged.

In the apps' Memories list, type all the words you want to find in a personal, workspace or project memory, in any order. Parts of words work too: `subscri` finds `subscription`, regardless of case. Workspace and project memories also match related word forms, such as `running` for `run`.
When matching parts of words, the filter treats dotted and dotless `i` as the same letter, so `istanbul` matches `İstanbul`, without ignoring other accents.

**It searches everything.** One search covers memories, the full history of every session of the project, notes, stored answers to recurring questions, and, when switched on, the project's git commits. Search works by words and, with an embedding model, by meaning.

**It maintains itself.** A set of scheduled background tasks, called the dreamer, keeps the memory true: it checks memories against the code, merges duplicates, retires what a newer memory replaced, learns from moments where you corrected an agent, and proposes updates to the project's architecture documents.

| Task | Runs by default | What it does |
| --- | --- | --- |
| Map memories to files | daily, 02:00 | Finds the files each memory is about, so a later check knows what to read. |
| Check recent memories | daily, 03:00 | Reads the code behind memories that are new or whose files changed, and corrects or retires the ones that are no longer true. |
| Check all memories | Sundays, 04:00 | The weekly full check: every memory is read against the code, not only the recent ones. |
| Tidy memories | Sundays, 04:00 | Merges memories that say the same thing and retires those a newer memory replaced. |
| Tidy workspace memories | Sundays, 04:00 | The same tidy-up for the memories shared by every project of the workspace. |
| Shorten memory cues | daily, 04:00 | Writes the short cue of each memory that the memory mural shows. |
| Classify memories | daily, 06:00 | Sets each new memory's kind and importance, which decide where it appears in the prompt. |
| Learn from corrections | daily, 05:00 | Reads the day's work for moments where the person corrected the agent, and proposes memories from them. |
| Review notes about the person | daily, 03:00 | Checks what was noted about how the person works and keeps what recurs. |
| Write primers | daily, 03:00 | Turns a question that keeps coming up into a stored answer. |
| Refresh primers | daily, 03:00 | Checks stored answers against the project and rewrites the ones that are out of date. |
| Maintain project documents | daily, 05:30 | Proposes updates to the project's architecture and structure documents when the code has moved on. |

Times are in the computer's time zone. Every schedule except "Write primers" is a setting; an empty schedule switches a task off.

**It shares memory between your computers.** When your computers are joined in one fleet, memories written on one appear on the others. Records travel sealed with the fleet's keys.

**Who uses it.** The modules that run agent sessions ask Magic Context what each request should contain: the Model Runner for CortexKit's own agents, and the Third-Party Harnesses module for sessions in OpenCode, Pi and Claude Code. The desktop and phone apps read from it to show a session's context, your memories, notes and the dreamer's work, and send it your commands. Magic Context in turn uses the Local AI Engine for search by meaning, the Credential Vault for API keys, and the runners for its own model calls (summaries and background tasks), with the model chosen by AI Model Routing.

## How to use it

Magic Context starts with CortexKit and needs no setup. Every session a runner hosts is managed from its first message.

**In a chat.** Three commands are available in any session that Magic Context manages:

- `/ctx-status` shows context usage, what is waiting to be dropped, and how far summaries have progressed.
- `/ctx-flush` applies everything that is waiting (drops, routine cleanup, new summaries) at the next request, in one rebuild.
- `/ctx-wrapup` summarizes older history now and keeps the newest messages as they are: the newest 20, or the number you give.

The apps offer Flush context and Summarize history on a session. For status, open the session's context pane.

**What agents do with it.** Agents get these tools and use them without being asked:

| Tool | What the agent uses it for |
| --- | --- |
| `ctx_reduce` | Mark an item as no longer needed for the work ahead. |
| `ctx_expand` | Bring back original content that is no longer in the prompt. |
| `ctx_search` | Search everything that ever happened in the project. |
| `ctx_memory` | Save, update, merge or retire a durable fact about the project. |
| `ctx_note` | Keep a note for work it intends to return to. |

You can tell an agent to "remember that" or "take a note"; it uses the same tools.

**In the apps.** The Magic Context place shows, for each project:

- A session's context: what the next request contains, what was dropped or summarized, why the cache was last rewritten, and whether the summarizer is working or waiting.
- Memories at every level. You can edit a memory, archive it (agents no longer see it), restore it, delete it for good, and undo one change from its history.
- Observations about how you work, which you can save as a memory or dismiss.
- Notes, which you can edit, dismiss or delete.
- The dreamer: each task's schedule, its last runs and what each run did to each memory. You can run a task now, undo everything one run changed, and set a proposed document update aside.

Apps read one chat's status with `session_data.read`, section `summarizer`, and can reread it when `context.watch` names the chat. The status is `idle`, `running`, `waiting`, or `paused`. When waiting, `on: "account"` means a model account hit its limit, `on: "person"` means a person must sign in, and `on: "capacity"` means no model can take the run right now and no one needs to act. Account and capacity waits show `until_ms` when known. A person wait has no end time: it stays until the person signs in, also after the time of the next scheduled retry has passed. When paused, `until_ms` is the next scheduled wrap-up retry. A pause without `until_ms` goes on with the chat's next message. Raw message and token counts are absent when a live chat's transcript index is not ready; a chat that is not live may show the counts the module saved when it last counted them. The read also shows the progress of “Summarize history” and keeps its result until both the next user turn and ten minutes after it ended. The progress shows `stopped` if the history the run was to summarize changes or the chat loses its summarizer. After a module restart, Setup reconciles committed summaries with the saved progress; the run that committed last before the restart may be missing from the recorded run count.

On a quiet chat, “Summarize history” can retry a failed or empty run, or retry storing a held result without another model run. The timer can start at most six paid runs between publications. Any publication resets that count. Runs refused before a model is called back off too, and all timer retries stop 24 hours after the module accepted the command or after the latest publication, whichever is later. Apps do not receive past retry times; a retry may fire late after a computer sleep. If you stop “Summarize history” while the chat is being moved (to another computer or another harness), the stop is kept in memory and applied if the move is called off and the chat stays where it was, but a module restart before the move ends loses that stop along with the other jobs held for the chat.

A summary run in flight when the module restarts is not wasted when its answer arrives. When the chat is set up again, the module reads that run's answer instead of asking again. It publishes the answer as usual if the run finished with a complete, valid answer to the question the module would ask now. While it reads the answer, the chat's status shows `running`; before the chat's Setup, a read shows no run. Any other run is dropped, and the chat's next summary pass sends that part of the history again: a run that failed, met an account limit or another wait, was cut off, gave an invalid answer, or can no longer be read, and a retry after a failed first attempt. The dropped run costs one more model run, its usage is not reported to the model router, and its share of the summary budget stays spent. When the dropped run was one that “Summarize history” started from its own retry timer, it counts toward that command's retries.

When routing ends a run in a wait and no model really failed (an account limit, a needed sign-in, or no capacity), and the run reported token counts, the summarizer keeps that wait and charges the attempt. It keeps its reservation spent and starts the short failure hold, even for an ordinary summary started by chat activity. While the chat's context is not yet near full, the spent reservation can keep its next ordinary summary from starting until the 10-minute budget window ends. Other routing results are not affected by this rule; unreported steps alone do not count as usage. When routing returns a real failure instead of a fallback's wait, the app shows the failure, not that the fallback needs sign-in or an account. The first model can then try again after the short failure pause. Free retries are spaced out and the timer still gives up 24 hours after acceptance or the latest publication. Stopping a wrap-up disables its retries without hiding a wait the summarizer has reported.

**Common tasks.**

- *Stop a memory from being used:* archive it in the apps, or tell the agent it is wrong and it will correct or retire it.
- *Undo a night's maintenance:* open the dreamer's runs for the project and undo the run. A memory that was changed again since the run is left as it is.
- *Choose which projects are maintained:* switch [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance) on or off on the project's page, or set [`/dreamer/maintenance_default`](#/dreamer/maintenance_default) for the projects that follow it. A project maintenance doesn't run for shows no dreamer tasks.
- *Search by meaning:* by default this uses the Local AI Engine's marked embedding lane when one is available. If that lane or its fingerprint changes, Magic Context keeps the old vectors but searches only the current lane's vectors as background upkeep fills them in. To use a hosted embedding service instead, set [`/embedding/provider`](#/embedding/provider), the endpoint and a Credential Vault entry for its key.
- *Summaries in your language:* set [`/language`](#/language).

**Coming from the Magic Context plugin (0.49).** The module uses the same store and upgrades it in place the first time it starts. After that upgrade the 0.49 plugin can no longer open the store; it says so on every turn instead of running without context management.

## Features

| Feature | macOS (Apple silicon) | Linux (x64, arm64) | Windows (x64, arm64) |
| --- | --- | --- | --- |
| Context management, summaries, memories, notes, search | yes | yes | yes |
| Background maintenance (the dreamer) | yes | yes | yes |
| Memory sharing between computers | yes | yes | yes |
| `ck doctor` checks of the stores and of memory sharing | yes | yes | yes |
| `ck doctor` check of file permissions, and `ck doctor --fix` for them | yes | yes | no |
| Reads by the desktop app on the same computer | yes, for a development build you trusted | not yet | not yet |

Some features depend on the session, not the platform:

- **Kind of session.** A main agent gets everything above. A worker or reader that another agent started gets context management and search, but cannot write memories or notes.
- **Model.** The memory mural, an image of the memories that did not fit as text, is sent only to models that read images. On models that sign their reasoning, Magic Context holds a change that would invalidate recent reasoning until it is safe.
- **Provider limits on attachments.** When a provider states a limit on the number or size of images and documents in one request, Magic Context removes the oldest answered ones in one planned step before the limit is reached.

## Security

**What it can reach.**

- *Your sessions.* The runner that hosts a session tells Magic Context about each new message, and Magic Context reads the messages it has not seen. It reads them to count, index, summarize and search them.
- *Your project's files.* Background tasks read the project's code and git history, read-only, to check memories against it.
- *Models.* Summaries and background tasks are model calls made through the runners, with the model chosen by AI Model Routing. Older chat text, memories and excerpts of code are sent to that model.
- *The network.* Magic Context contacts no server by itself. Two settings can make it do so: an OpenAI-compatible embedding endpoint ([`/embedding/provider`](#/embedding/provider)) and a hosted reranker ([`/rerank_backend/provider`](#/rerank_backend/provider)). Search text and chat text go to those endpoints when you configure them. Only you can set them; a workspace or project setting cannot point them elsewhere or supply a key.

**What it stores, and where.** Everything is on your computer, in Magic Context's data folder: `~/.local/share/cortexkit/magic-context/` on macOS and Linux (or under `$XDG_DATA_HOME`), `%LOCALAPPDATA%\cortexkit\magic-context\` on Windows.

| File | Holds |
| --- | --- |
| `mc.db` | Memories and their history, summaries, notes, the search index of chat messages, git commit index, dreamer runs. |
| `sessions.db` | The state of each session Magic Context manages: what was marked, dropped and counted, and what the next request will contain. |
| `agent-data/` | A journal and temporary files while a chat moves between computers or is archived. |
| `logs/magic-context.<date>.log` | The module's log. |
| `settings-view.json` | The settings currently applied. |

The stores are ordinary files, not encrypted on disk. The search index contains the text of your chats. On macOS and Linux, `ck doctor` reports files that others can read, and `ck doctor --fix` tightens them after asking.

Magic Context creates `mc.db` at startup if needed. If only `context.db` exists, it checks that file's schema read-only. Schema 106 or later identifies an earlier module store: Magic Context checkpoints its write-ahead log, closes it, and renames the main file to `mc.db`. It removes the empty SQLite companions. Schema 105 or earlier identifies a standalone plugin store, which the module leaves in place and never migrates. When `mc.db` already exists, the module does not open `context.db`.

On macOS, Magic Context asks the drive to flush its cache when it checkpoints the write-ahead logs for `mc.db` and `sessions.db` and when SQLite writes a new log header after a restart. This protects checkpoints and log restarts against power loss when the flush reaches the disk, but recent writes can still be lost: `mc.db` normally does not sync every commit, and `sessions.db` syncs each commit without asking the drive to flush its cache.

**Secrets.** An API key is not a setting. The setting names a credential in the Credential Vault, and Magic Context asks the vault for the key when it needs it.

**What needs your approval.**

A move of a chat already on a runner must change the harness or the session
name. To change only the runner, use `ck-mc rekey-runner`. The app's move
service and `ck-mc move-in` both refuse a runner-only move without changing
either store.

If an install from another computer or an archive restore holds either chat
name, the local move answers `chat_held`. Nothing of the chat was changed;
repeat the same move after the install ends. An install that replaces the
destination of a completed move also clears its saved reply. Repeating the
old move then answers `session_already_moved` instead of returning a stale view.

| Operator's standalone host import (`ck-mc move-in`) | What to do |
| --- | --- |
| Refused because the module is serving | Stop the module first, then send the same request. The command has not read or changed either store. |
| The module is stopped and the request runs | Leave the module stopped until the command exits. A module that starts during the import cannot take the serving lock until the import ends. |

- Settings saved for Magic Context are used only once approved. Until then it runs on defaults and says so in its health.
- A project's memory pack, which decides the memory categories and maintenance tasks for the project, is used only when it is trusted. A refused pack is reported by `ck doctor`; for that project memories are not saved and nightly tasks do not run.
  Magic Context carries two memory packs of its own, compiled into the module and also published in the CortexKit package catalog. A project of the software kind uses the built-in software pack; the pack a project is given in the catalog is not applied to its chats yet. A chat whose agent is pinned to a pack this computer cannot use saves no memories until that computer can use it, and picks up the pack at its next start. When Entorhinal installs a memory pack from the catalog, Magic Context first reads and checks every file of it on this computer, and refuses a pack it could not use before anything is pinned to it.
  Run `ck-mc packs list` (or `ck-mc packs list --json`) to see the compiled packs without connecting to the daemon or opening a store, for example to compare them with what `ck packages preview-release` shows before a publish. Each entry gives the name, version, role, SHA-256 of `ck.json`, file count and total uncompressed bytes, including `ck.json` in both counts.
- A local app can read from Magic Context only when the daemon confirms it is the CortexKit desktop app. Today that is possible only on macOS, where a development build must first be trusted with `ck app trust`. Other callers are refused. The phone reads through its paired relay.
- Moving an agent to another harness on the same computer is started in the app and run by Agent Coordination (the prefrontal module). Only Agent Coordination can ask Magic Context to check whether a chat's memory can move and to move it (the `mc-harness-switch/v1` service); any other caller is refused when it connects. While Magic Context checks or moves a chat, a move of the same chat to another computer waits. While it moves one, neither the old nor the new chat is served until the move is recorded. If the store is locked before the move writes anything, the move answers `move_failed` and nothing is written; Agent Coordination then stops and asks a person to look. A summary run of the old chat that is in flight when a move starts loses its work: the new chat summarizes that range again, and no summary is lost or put in the wrong place. Magic Context keeps a passed check for at most ten minutes, and only among the eight newest finished answers of these operations; once the check is no longer kept, the move answers `not_checked` and Agent Coordination checks again. Asking for a finished move again after the new chat has started answers `session_already_moved` with `moved_to`, the chat the old one moved to, because the move's saved answer, which tells the new chat what its first request contains, is out of date by then. Asking for it again before that answers the move's saved answer, read from the store: the same in the running Magic Context and after a restart, without reading the list again and without touching either chat. Every request, repeated or not, first gets what a first request would get now: a retired chat, a chat another operation holds, a chat that was moved to another computer or archived (`session_moved`, the answer every runner gets for it), or an old chat that already moved and whose new chat has started (`session_already_moved`, for `move.check` too, before the list is read). So an answer Magic Context remembers is never given for a chat that has changed in one of those ways since. Only a check that passed is remembered, and a repeat of it replays the pass; `move.run` asks everything again itself. A check that found obstacles is made again when it is repeated, so a repeat sees an obstacle that has gone since. A chat that was itself moved into can be moved on, for example back to the harness it came from. One limit: if Magic Context stops just before a move's first write, and the same chats are then moved by hand with `ck-mc move-in` and any list with the same messages, a repeated request answers that move as done, with the hand move's own saved answer (including its tag floor, the highest tag number the old chat had used), even when the hand move's list differed from the request's in another field. If the move did not start but Magic Context could not take back the note it writes in its store before a move starts (naming the two chats and the list), both chats stay closed and the move answers `chat_held` with `cleanup_failed`; repeating the request removes the note and frees them. A chat whose agent was retired is never moved: once Magic Context is deleting the chat's data, has deleted it, or set its delete aside, `move.check`, `move.run` and `wrapup.start` answer `session_retired` (the answer `ck-mc move-in` gives) before they hold or write anything; while a retire is still deciding about the chat they answer `chat_held` with `cause: retire_deciding`, which ends within a minute or so. A retire leaves alone a chat that a check or move holds, and considers it again on a later pass over the retired agents' chats. When a retired chat had been moved by this service, its note goes with the move's own records. One limit: if Magic Context stopped between writing that note and the move's first write, and the chat is then retired, the note stays behind. It holds the two chat names, the runner and harness names and a checksum of the list, no message text, and `ck doctor` counts it among move records that name no owner.
- Before the move, Agent Coordination asks Magic Context to summarize the chat's whole history (`wrapup.start`), the same as a person's "Summarize history" that keeps no message, and follows the summarizer's progress with `summarizer.read` and `summarizer.watch` (one hint for each change of the chat's summarizer status, or of whether the chat is held). An idle chat is brought up to date first by reading the runner's transcript and the view the runner applies (the edits Magic Context last asked it to make to the history); nothing is sent to the runner for that. The answer `chat_held` means another operation of Magic Context holds the chat (a check or move of another harness switch, or a move to another computer); ask again later. `wrapup.start` does not try to clear a hold left by a move whose records could not be read; only the move operations do that. `summarizer_off` means the chat has no summarizer: it never had one, its preset has none, or (with `cause: runner_refused` and the runner's `reason`) the runner refused Magic Context as its summarizer. `not_ready` with `retry: true` means the chat is still being brought up to date or a read failed; with `retry: false` (`cause: transcript_behind`) the chat has to run once first. If Magic Context cannot save the wrap-up's target (how far the summary must reach), it answers `not_ready` with `retry: true` and writes an error line to the module log. `summarizer.watch` also hints when a move or a retire starts or stops holding the chat. An app watching a chat does not get a notice at the moment a move hold is taken or released; it sees the refusal at its next read or at the next change of the chat's rows.
- "Summarize history" also works for an idle chat that is not in memory, such as a quiet chat of a Fonso, your long-lived AI partner. Its preview of a chat that is not in memory answers from the chat's saved state alone, without reading the runner: it offers Run, but cannot show how many messages are still unsummarized. The run then reads the chat's transcript from the runner before it starts, so its answer takes as long as that read. If the read does not succeed, the run answers `not_ready` (nothing started; try again); a chat in memory whose transcript is not read yet answers the same. `not_managed` means Magic Context does not summarize the chat.
- Settings in a project or workspace cover only part of the keys, and cannot widen what Magic Context may do. Either can switch search reranking off for its projects, for example, but neither can change where search text is sent.

**Known limits.**

- Summaries are written by a model and can be wrong or incomplete. The original messages stay with the runner that hosts the session, and the agent can read them again.
- With memory sharing on, every memory is shared with your other computers, including one marked sensitive.
- Deleting a memory in the apps is permanent: its history, embeddings and search entries go with it.
- A hosted embedding or reranking service you configure receives the text it is asked to embed or rank.
- If a local move overlapped an install on an older build, recovering that install can still remove the moved rows or the saved move reply.

## App reads

The desktop app calls `memories.fit` to see which memories a new history
head would show at a token limit. The read does not change the limit or the
session. Use `context.head` to see what the session shows now.
The module also serves this read to a desktop app on a paired device through
the relay.

Send a known `project`. You can also send a `session` that has a history head
and belongs to the project. Its model sets the tokenizer. Without a session,
the read estimates tokens and uses the project's newest saved memory context.
Send an integer `budget_tokens` of at least 500 to try another limit. The preview uses the number as given; a session still limits memories to its history budget's share of the window.
Otherwise the read uses the current project setting.

- `project` and `session` identify the scope. `session` is null when you omit it.
- `memory` is `on` or `off`. With memory off, the candidate list is empty.
- `limit` gives the tokens and their source: `override` for a caller-supplied
  budget, `setting` when the module consulted the project's settings, or
  `setting_without_project_folder` when it could not. Managed settings are
  looked up by project ID; with local files, the module needs the project's
  folder. A project tier can count as consulted even if it sets no limit.
  If the daemon cannot supply a project view, the fit uses the user settings.
- `tokenizer` gives `kind` (`exact` or `estimate`) and `model` (or null).
- `pool` gives the shared total, the fixed user-profile share, each level's
  minimum, and the allowance for new and changed memories. `used_tokens`
  gives the tokens selected at each level and in total.
- `counts` gives the number shown as text, left out, on the mural, and hidden.
  The hidden count includes expired, replaced, archived, and merged memories.
  Hidden memories have no candidate row.
- `mural` reports `off`, `drawn`, `model_without_images`, or `model_unknown`.
  With no session, `on_mural` means that the mural would show the row on a
  model that accepts images.
- `current.chosen_at_ms` gives the time the session's current head was built.
  A head built by an older build of the module, or built when the chat was
  moved to another harness, has a null time until the session rebuilds it. Without a session, `current` is null. `as_of_ms`
  gives the time the read ranked the memories.
- `candidates` lists rows in rank order across the global, workspace and
  project levels. Each row gives `id`, `level`, `category`, `importance`,
  `text`, `tokens`, and `state`. The `text` is the same memory content as in
  `memories.page`. The state is `shown`, `left_out`, or `on_mural`.
  `tokens` counts only the memory's own line. `used_tokens` also counts
  each category heading and block wrapper once.

Each page repeats the header and returns `next`, or null on the last page.
Send `next` as `cursor` to continue. You can set `limit` to 1 through 200
rows per page. Large rows can take more space, so a page can stop sooner.
A page keeps the ranking for another minute, up to 10 minutes after the
count. A memory change drops the saved ranking. After a recount, a cursor
still works if the ranked rows and their states are the same. A cursor never
starts a count: when the saved ranking has expired, the cursor gets
`bad_cursor`. After a recount the header can differ from the header of an
earlier page (`as_of_ms` always; `mural` or `tokenizer.model` when a setting
changed without changing a row), so show the newest page's header.
If the read refuses a stale cursor with `bad_cursor`, start
again without it. An unknown project gives `project_unknown`. A bad budget
or a session of another project or without a history head gives
`invalid_params`. A missing session, or a session that a move to another harness or computer
holds at that moment, gives the
same refusal as other session reads.

While the fit needs a managed settings view that has not arrived, it answers
not ready at once and the app asks again. The refusal is `transient` with
`retry_after_ms` in its detail, as when a selection outlasts the read deadline.

## Settings

In desktop Settings, Simple shows the basics, Advanced adds more controls, and Expert shows every setting.

Settings apply as soon as they are saved; no restart is needed. Each setting below says who can set it: you alone, or also a workspace and a project. Your own settings are in `~/.config/cortexkit/magic-context.jsonc` (`%APPDATA%\cortexkit\magic-context.jsonc` on Windows); a project's are in `.cortexkit/magic-context.jsonc` in the project. The desktop app's Settings screen edits the same keys.

A key that names models, such as the execute threshold, takes `default` for every model plus entries for a provider and model (`anthropic/claude-opus-5-5`) or a model alone.

Several settings mention the *history head*: the block at the very start of the conversation in which Magic Context places the summaries of older history, the project's memories and its architecture documents.

### `/execute_threshold_percentage`

**Execute threshold.** Context usage, as a percentage of the usable window, at which Magic Context starts to shrink the prompt: `default` for every model, plus entries for provider/model or model keys.

Default: `65` for every model. Set by: you, a workspace or a project. Level: Advanced.

### `/execute_threshold_tokens`

**Execute threshold in tokens.** Execute thresholds in tokens for the models a key names; one that applies wins over every percentage.

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/keep_reasoning_tokens`

**Kept reasoning tokens.** Reasoning tokens the newest assistant messages keep: `default`, provider/* and model keys.

Default: `10000` for every model. Set by: you, a workspace or a project. Level: Expert.

### `/protected_tokens`

**Protected tokens.** Tokens of the newest tool output the routine heuristics leave alone. Absent means auto: a size derived from the usable window.

Default: not set. Set by: you, a workspace or a project. Level: Expert.

### `/protected_tools`

**Protected tools.** Tools whose newest results are never dropped automatically, by tool name, with how many results each keeps; added to the built-in todowrite (1) and ctx_reduce (3).

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/history_budget_percentage`

**History budget.** The history head's budget, as a share of the window up to the execute threshold, 0.05 to 0.5.

Default: `0.15`. Set by: you, a workspace or a project. Level: Expert.

### `/memory`

**Memory.** Project memories.

### `/memory/enabled`

**Enable memory.** Project memories, primers and their search.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/auto_promote`

**Save memories from summaries.** After each summary, the summarizer saves the new or changed project memories it found. Off: only agents and the memory keeper change memories.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/injection_budget_tokens`

**Memory injection budget.** Tokens for memories in the history head, at least 500. A fixed 4,000 for the user profile is added, and project memories, workspace memories and the user profile share the total. The total never exceeds the history budget's share of the window.

Default: `4000`. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/auto_search`

**Automatic memory search.** Memory hints on a person's message.

### `/memory/auto_search/enabled`

**Enable automatic search.** Add a memory hint to a person's message when a search finds something related.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/auto_search/score_threshold`

**Search score threshold.** The relevance a fragment needs to appear in the hint, 0.3 to 0.95.

Default: `0.6`. Set by: you, a workspace or a project. Level: Expert.

### `/memory/auto_search/min_prompt_chars`

**Minimum prompt length.** Shorter messages get no hint, 5 to 500 characters.

Default: `20`. Set by: you, a workspace or a project. Level: Expert.

### `/memory/git_commit_indexing`

**Commit indexing.** Commit search.

### `/memory/git_commit_indexing/enabled`

**Enable commit indexing.** Index the project's commits for search.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/git_commit_indexing/since_days`

**Commit indexing lookback.** How far back commits are indexed, 7 to 3,650 days.

Default: `365`. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/git_commit_indexing/max_commits`

**Maximum indexed commits.** Commits kept per project, oldest evicted first, 100 to 20,000.

Default: `2000`. Set by: you, a workspace or a project. Level: Advanced.

### `/mural`

**Memory mural.** The memory mural.

### `/mural/enabled`

**Enable memory mural.** The history head carries an image of the project memories its memory budget left out, on models that read images.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/commit_cluster_trigger`

**Summaries after commit clusters.** Summaries triggered by finished work.

### `/commit_cluster_trigger/enabled`

**Enable commit cluster summaries.** The summarizer runs, at any usage, once enough stretches of work ended in commits.

Default: on. Set by: you, a workspace or a project. Level: Advanced.

### `/commit_cluster_trigger/min_clusters`

**Minimum commit clusters.** How many such stretches, at least 1.

Default: `3`. Set by: you, a workspace or a project. Level: Expert.

### `/caveman_text_compression`

**Text compression.** Older long text compressed by age.

### `/caveman_text_compression/enabled`

**Enable text compression.** Compress older long text, for sessions with a summarizer.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/caveman_text_compression/min_chars`

**Minimum text length.** Shorter text stays as it is, 100 to 10,000 characters.

Default: `500`. Set by: you, a workspace or a project. Level: Expert.

### `/language`

**Summary language.** The language the summarizer writes its prose in. English unless you pick another.

Choices: English (the default, stored as empty), about thirty common languages, then every other language the summarizer can name by its two-letter code, and last "English, stated in the prompt" (`en`), which also tells the summarizer in its prompt to write English.

Default: empty. Set by: you. Level: Simple.

### `/keep_subagents`

**Keep summary sessions.** Keep a summary's child sessions for inspection instead of deleting them once their hold ends.

Default: off. Set by: you. Level: Expert.

### `/clock_note`

**Clock note interval.** How often an agent is told the time: "off", or a whole number of minutes or hours such as "30m" or "1h".

Default: `"30m"`. Set by: you. Level: Simple.

### `/prompt_surface`

**Prompt presets.** What the model is told about Magic Context.

### `/prompt_surface/default`

**Default prompt preset.** The wording every model gets unless a model key says otherwise.

Default: `"full"`. Values: `full`, `light`. Set by: you, a workspace or a project. Level: Expert.

### `/prompt_surface/models`

**Model prompt presets.** The wording for the models a provider/model or model key names.

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/prompt_surface/tool_descriptions`

**Tool description overrides.** Replacement descriptions for Magic Context's tools, by tool name.

### `/prompt_surface/tool_descriptions/ctx_reduce`

**ctx_reduce description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_expand`

**ctx_expand description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_note`

**ctx_note description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_memory`

**ctx_memory description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_search`

**ctx_search description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_keep`

**ctx_keep description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/guidance_override_path`

**Guidance override file.** A file that replaces the built-in guidance section, relative to this settings file; it must hold exactly one "## Magic Context" heading. Empty keeps the built-in guidance.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/guidance_override_text`

**Guidance override text.** Text that replaces the built-in guidance section when no override file is named; empty keeps the built-in guidance.

Default: empty. Set by: you. Level: Expert.

### `/embedding`

**Embeddings.** Embeddings for search by meaning.

### `/embedding/provider`

**Embedding provider.** Who embeds text: the Local AI Engine (`synapse`), an OpenAI-compatible endpoint, or off (search by words only).

Default: `"synapse"`. Values: `synapse`, `openai-compatible`, `off`. Set by: you. Level: Advanced.

### `/embedding/module`

**Embedding module.** The Local AI Engine module that embedding calls: a module id such as `synapse`, or `fed:<fingerprint>:<module id>` for a module another paired computer serves. Shown only with the Local AI Engine provider.

Default: `"synapse"`. Set by: you. Level: Expert.

### `/embedding/endpoint`

**Embedding endpoint.** The OpenAI-compatible endpoint's base URL.

Default: empty. Set by: you. Level: Advanced.

### `/embedding/model`

**Embedding model.** With the Local AI Engine, an empty embedding model uses the computer's default model for this task.

Default: empty. Set by: you. Level: Advanced.

### `/embedding/api_key`

**Embedding API key.** The API key the embedding endpoint sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

Default: not set. Set by: you. Level: Advanced.

### `/embedding/input_type`

**Document input type.** The endpoint's input_type for documents; empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/query_input_type`

**Query input type.** The endpoint's input_type for queries; empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/query_instruction`

**Query instruction.** The query instruction. Absent means auto: the wording the model family calls for.

Default: not set. Set by: you. Level: Expert.

### `/embedding/document_prefix`

**Document prefix.** The document prefix. Absent means auto: the prefix the model family calls for (empty text for none).

Default: not set. Set by: you. Level: Expert.

### `/embedding/truncate`

**Truncation mode.** The endpoint's truncate setting; empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/dimensions`

**Embedding dimensions.** The vector width to ask for, 1 to 8,192; 0 keeps the model's own.

Default: `0`. Set by: you. Level: Expert.

### `/embedding/max_input_tokens`

**Maximum input tokens.** The most tokens one input may hold; 0 uses the provider's limit.

Default: `0`. Set by: you. Level: Expert.

### `/rerank`

**Search reranking.** Reranking an explicit prose search's best candidates.

Magic Context sends at most the Local AI Engine's per-call candidate limit. If the engine refuses a rerank for size, Magic Context can retry once with fewer of the best candidates within the original time limit; scored results come first, and the rest keep their original order.

### `/rerank/enabled`

**Enable search reranking.** Rerank explicit prose searches.

Default: on. Set by: you, a workspace or a project. Level: Advanced.

### `/rerank/timeout_ms`

**Reranking timeout.** How long the hosted reranker may take, 50 to 15,000 ms.

Default: `1500`. Set by: you. Level: Expert.

### `/rerank/top_n`

**Reranking candidate count.** The most candidates sent, 1 to 20.

Default: `20`. Set by: you. Level: Expert.

### `/rerank_backend`

**Reranker backend.** Reranker destination and credentials. Only user settings can select where the reranker sends search text and any vault key.

### `/rerank_backend/provider`

**Reranker provider.** Who reranks: the Local AI Engine (`synapse`), or a hosted /rerank endpoint.

Default: `"synapse"`. Values: `synapse`, `remote`. Set by: you. Level: Advanced.

### `/rerank_backend/module`

**Reranker module.** The Local AI Engine module that reranking calls: a module id such as `synapse`, or `fed:<fingerprint>:<module id>` for a module another paired computer serves.

Default: `"synapse"`. Set by: you. Level: Advanced.

### `/rerank_backend/endpoint`

**Reranker endpoint.** The hosted reranker's base URL.

Default: empty. Set by: you. Level: Advanced.

### `/rerank_backend/model`

**Reranker model.** This model applies only to hosted reranking; the Local AI Engine always uses the computer's default model for this task.

Default: empty. Set by: you. Level: Advanced.

### `/rerank_backend/api_key`

**Reranker API key.** The API key the hosted reranker sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

Default: not set. Set by: you. Level: Advanced.

### `/dreamer`

**Background maintenance.** The dreamer's scheduled background tasks. Tasks that can pick up from saved progress usually go on a few minutes after a restart, with the tokens counted before the restart still charged to the same budget. The dreamer sends the model work that was in flight again instead of waiting for the old answer.

### `/dreamer/enabled`

**Enable background maintenance.** Run the dreamer's tasks.

Default: on. Set by: you. Level: Simple.

### `/dreamer/max_tokens`

**Maintenance token budget.** The most input and output tokens one task run may spend.

Default: `20000000`. Set by: you. Level: Advanced.

### `/dreamer/maintenance_default`

**Nightly maintenance for projects.** Which projects get background maintenance when a project's own setting follows this one. `all` (Every project with chats) runs it for every project that has chats on this computer, except projects switched off on their own page; `listed` (Only projects switched on) runs it only for projects switched on there.

Default: `"all"`. Set by: you. Level: Advanced.

### `/dreamer/project_settings`

**Project settings.** Each project's maintenance settings, by project id (`pj-` and 16 lowercase hex digits). Alfonso Desktop shows them on the project's page. Only your own settings file can hold them: a project's settings file can't switch maintenance on or off for any project.

Default: none. Set by: you. Level: Advanced.

A settings file from before these settings may still say `dreamer.projects` and `dreamer.branches`. Magic Context reads them while neither `/dreamer/maintenance_default` nor `/dreamer/project_settings` is set, and the one-time rewrite of your settings file at startup converts them: a list of projects becomes `listed` with maintenance `on` for each project in it, and each project's branches move into its own `branches`. A file that sets both kinds is read by the new settings alone, and the log says so once.

### `/dreamer/project_settings/maintenance`

**Nightly maintenance.** Whether background maintenance runs for this project: `follow` (the default, shown as Follow the stack setting) leaves it to [`/dreamer/maintenance_default`](#/dreamer/maintenance_default), `on` runs it, `off` never runs it.

Default: `"follow"`. Set by: you. Level: Advanced.

### `/dreamer/project_settings/branches`

**Other live branches.** Branches people run besides the default branch; nightly tasks read them too. Background maintenance never rewrites or archives a memory of a project with more than one live branch, since the memory may describe another line.

Default: none. Set by: you. Level: Advanced.

### `/dreamer/tasks`

**Maintenance task schedules.** The schedule of each nightly task the installed memory packs declare.

Settings list the tasks of the memory packs installed on this computer: the bundled packs, and those of the last install Magic Context acknowledged. A pack installed or removed shows in Settings after Magic Context restarts. The headings below cover every task a pack may declare; memory-swe 1.3 and later declares the keeper in place of `map-memories`, `verify` and `verify-broad`.

A setting for a task no installed pack declares, such as the schedule of `map-memories` left from an older pack, is kept as written and ignored: the task does not run.

### `/dreamer/tasks/schedule`

**Kept schedule.** The schedule a task no installed memory pack declares had, as written. Ignored.

Default: empty. Set by: you. Level: Advanced.

### `/dreamer/tasks/classify-memories`

**Memory classification.** The classify-memories task.

### `/dreamer/tasks/classify-memories/schedule`

**Memory classification schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 6 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/compress-cues`

**Memory cue compression.** The compress-cues task.

### `/dreamer/tasks/compress-cues/schedule`

**Memory cue compression schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 4 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/curate`

**Memory curation.** The curate task.

### `/dreamer/tasks/curate/schedule`

**Memory curation schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/curate-workspace`

**Workspace memory curation.** The curate-workspace task.

### `/dreamer/tasks/curate-workspace/schedule`

**Workspace memory curation schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/keeper`

**Memory keeper.** Review eligible project memories against current evidence.

### `/dreamer/tasks/keeper/projects`

**Memory keeper projects.** Projects whose keeper runs on this computer. Unset means every project maintenance runs for; an empty list switches the keeper off on this computer. A list can narrow the projects maintenance runs for ([`/dreamer/maintenance_default`](#/dreamer/maintenance_default) and each project's [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance)), but cannot add projects excluded from maintenance.

Choose `{"kind":"all"}` to follow maintenance, or `{"kind":"listed","projects":["project-id"]}` to restrict the keeper. To switch it off on this computer, choose `{"kind":"listed","projects":[]}`.

Set by: you. Level: Expert.

### `/dreamer/tasks/keeper/apply`

**Memory keeper applies changes.** Whether the keeper applies the memory changes it is very sure of on its own, or proposes every change for review.

Choices: "Propose every change" (`propose`): nothing is applied on its own. "Apply when very sure (90 or above), propose the rest" (`when_sure`). A file that still sets the older `apply_min_confidence` number, and not `apply`, keeps that number's meaning; when both are set, `apply` wins.

Default: `when_sure`. Set by: you. Level: Advanced.

### `/dreamer/tasks/keeper/schedule`

**Memory keeper schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 2 * * *"`. Set by: you. Level: Expert.

### `/dreamer/tasks/lift-workspace`

**Workspace memory promotion.** The lift-workspace task.

### `/dreamer/tasks/lift-workspace/schedule`

**Workspace memory promotion schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: empty. Set by: you. Level: Advanced.

### `/dreamer/tasks/maintain-docs`

**Documentation maintenance.** The maintain-docs task.

### `/dreamer/tasks/maintain-docs/schedule`

**Documentation maintenance schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"30 5 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/map-memories`

**Memory file mapping.** The map-memories task.

### `/dreamer/tasks/map-memories/schedule`

**Memory file mapping schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 2 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/reflect-events`

**Recurring mistake review.** The reflect-events task.

### `/dreamer/tasks/reflect-events/schedule`

**Recurring mistake review schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 5 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/refresh-primers`

**Primer refresh.** The refresh-primers task.

### `/dreamer/tasks/refresh-primers/schedule`

**Primer refresh schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/review-user-memories`

**User memory review.** The review-user-memories task.

### `/dreamer/tasks/review-user-memories/schedule`

**User memory review schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/verify`

**Memory verification.** The verify task.

### `/dreamer/tasks/verify/schedule`

**Memory verification schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/verify-broad`

**Full memory verification.** The verify-broad task.

### `/dreamer/tasks/verify-broad/schedule`

**Full memory verification schedule.** A five-field cron expression in the machine's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

## Commands

Magic Context adds no `ck` commands of its own. Its commands are run in a chat or from the apps.

**On a session** (in the chat as `/ctx-…`; the apps offer Flush context and Summarize history):

| Command | What it does |
| --- | --- |
| Context status (`/ctx-status`) | Shows context usage, queued drops and summary progress. |
| Flush context (`/ctx-flush`) | Lands queued drops, routine cleanup and new context in one rebuild at the next request. |
| Summarize history (`/ctx-wrapup`) | Summarizes older history with a model, keeping the newest N messages as they are (default 20). The original text stays recoverable; summaries appear on the next rebuild. |

**On memories** (in the apps; the same five at each level: yours, a workspace's, a project's, an agent's):

| Command | What it does |
| --- | --- |
| Edit memory | Changes a memory's text, category or importance. History keeps the old row, and undo restores it. |
| Archive memories | Archives memories, so agents no longer see them. Restore brings them back. |
| Restore memories | Brings archived memories back, so agents see them again. |
| Delete memories | Deletes memories for good, with their history, embeddings and search entries. There is no undo. |
| Undo a memory change | Restores a memory as it was before one revision in its history. |

**On observations, the dreamer and notes** (in the apps):

| Command | What it does |
| --- | --- |
| Save observation as memory | Saves an observation about you as a global memory in the category you pick. The review task skips it. |
| Dismiss observations | Takes observations about you out of review without saving a memory. The review task never sees them. |
| Run dreamer task now | Starts one of the project's dreamer tasks now, unless another task of the project is running. The run counts as the task's scheduled run. |
| Undo dreamer run | Reverts every memory change a dreamer run made, as one undo. A memory changed again since the run is left as it is. |
| Dismiss docs proposal | Sets the dreamer's proposed edits to the project's `ARCHITECTURE.md` and `STRUCTURE.md` aside, so they are not offered again. The documents stay as they are. |
| Edit note | Replaces the text of one of the project's notes. |
| Dismiss notes | Dismisses the project's notes, so agents stop seeing them. |
| Delete notes | Deletes the project's notes for good. |

After a permanent delete is cancelled or refused as busy, trying again starts a new run with a new request ID.

**Going back to an older build.** When a new build upgrades the memory store, it ships a command that takes the store back one version, for the case that you must return to the build before it: `ck-mc rollback-context-<version> --db PATH [--check]`. `--check` verifies that the rollback is possible without changing the store's content. Stop every program that uses the store before you run it.

An older build still enforces the move journal but ignores the newer outgoing chat hold records; if it ends a hold without removing its record, the next start of a build that recognizes the record repairs it.

## Troubleshooting

**Start with `ck doctor`.** It inspects Magic Context's files without changing them. Most of its store checks need Magic Context to be stopped; while it runs, doctor says the stores are in use and reports what it can read from disk.

| `ck doctor` says | What it means | What to do |
| --- | --- | --- |
| The context store is newer than this version of Magic Context can read. Run `ck upgrade` to install the newest release. (Also for the session-state store.) | An older build was put back after a newer one upgraded the store. | Run `ck upgrade` to install the newest release, or roll the store back with the newer build's rollback command. |
| The context store must be opened by Magic Context 0.49 before it can be upgraded. | The store comes from a plugin version older than the last 0.49 release. | Start the newest 0.49 plugin once, then start the module. |
| Magic Context will upgrade the context store the next time it starts. | Nothing is wrong. | Nothing. |
| Magic Context could not read a store as SQLite. | A store file is damaged or is not a database. | Restore the data folder from a backup. |
| Magic Context's stores are in use or were left open by its last run. | Magic Context is running, or it stopped without closing its stores. | Nothing to do. |
| Magic Context cannot read its session-move journal and will refuse to serve sessions. | The record of chats moving between computers is damaged. | Restore the data folder from a backup. Do not delete the journal: it says which computer holds each moved chat. |
| Some Magic Context files or folders are readable by group or other users. | File permissions are wider than they should be (macOS and Linux). | Run `ck doctor --fix`, which asks before each change. Where it says a change by hand is needed, remove group and other permissions yourself. |
| Magic Context's backups and specimens take up more than 2 GB. | Backups, and copies of the stores kept for diagnosis ("specimens"), have piled up in the data folder. | Delete the ones you no longer need. |
| Magic Context could not finish checking some of its files. | A file could not be read, or the check ran out of time. | Run it again; if it repeats, check the files' permissions. |
| A memory pack state and reason, then "memories are not saved and nightly tasks do not run for this project". | The project's memory pack was refused. | See the session's state in the apps for the reason, and trust or correct the pack. |
| The last hub check found no hub on this computer. | Memory sharing is on, but this computer has no hub. | Run `ck hub status`. If it shows no hub, run `ck upgrade` to set one up. |
| Shared records skipped here because this computer's keys could not open them. | Another computer wrote records with keys this one does not have. | Nothing is lost: the records stay on the hub. |
| Memory sharing has been held for more than an hour because a key is missing. | This computer is waiting for the fleet's current key. | Check that the other computers are reachable and the join has finished. |
| Fleet join sequence … Entorhinal's store was probably restored to an earlier point. | This computer's record of fleet joins disagrees with the registry that Agents and Projects keeps (the message names that module's program, Entorhinal). Memory sharing is paused. | Do not delete anything. The registry's state has to be repaired first. |
| Magic Context has changes queued for the other computers. | Changes wait to be sent. | Nothing, unless it stays for hours while the other computers are online. |

**When Magic Context is unhealthy,** `ck` and the apps show one sentence:

| Sentence | What to do |
| --- | --- |
| The memory store could not be opened, so agents work without memory and history. | Run `ck doctor`. |
| The session store could not be opened, so chats are not kept inside their context window. | Run `ck doctor`. |
| Memory sharing is paused: this computer's record of fleet joins disagrees with the registry. | Run `ck doctor`. |
| The memory-sharing state could not be read from the memory store. | Run `ck doctor`. |
| The message bus has been unreachable for over a minute, so memory sharing and background work wait. | Check that CortexKit's daemon is running. Work resumes by itself when the bus is back. |
| Memory sharing has waited over an hour for this computer to catch up with the fleet's keys. | Check that your other computers are online. |
| Memory sharing has waited over an hour for a hub move or fleet join to finish. | Finish or cancel the join. |
| Running with default settings until the saved settings are approved. | Approve the saved settings. |
| The memory-sharing status has not refreshed for 10 minutes; sharing may be stuck. | Restart Magic Context. If the sentence returns, report it with the log. |

**Common problems.**

- *An agent does not seem to know something it was told.* Search for it in the apps' memory list. If it is archived, restore it. If it was never saved, tell the agent to remember it. If no memory is saved for the project at all, run `ck doctor`: a refused memory pack stops saving.
- *No dreamer tasks run for a project.* Background maintenance runs only for the projects [`/dreamer/maintenance_default`](#/dreamer/maintenance_default) and the project's own [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance) switch on, and only while [`/dreamer/enabled`](#/dreamer/enabled) is on.
- *A dreamer task changed a memory wrongly.* Undo the run, or undo the one change in the memory's history.
- *Search finds exact words but not related ones.* Search by meaning needs an embedding model: the Local AI Engine, or a hosted endpoint in [`/embedding/provider`](#/embedding/provider). With `off`, search is by words only.
- *The session was compacted and the agent lost a detail.* Ask the agent to look it up: it can search the history and expand the original messages.
- *A request was refused as too large.* Magic Context refuses a request that is proven not to fit instead of sending it. Run `/ctx-flush`, or `/ctx-wrapup` to summarize older history, and send the message again.
- *The cost of a session jumped once.* A rebuild rewrote the cached prompt. The session's context view in the apps says when and why.
- *The 0.49 plugin says the store is too new.* The module upgraded the store, and the plugin cannot open it any more. Use the module.

**The log** is in the data folder under `logs/`, one file per day. Include the lines around the time of the problem when you report it.
