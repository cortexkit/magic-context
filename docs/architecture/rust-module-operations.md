# Operations of the Rust module (ck-mc)

What apps, runners and other modules can rely on when they call `ck-mc`, and what an operator sees in the rarer cases. The page for people who use Magic Context is [`docs/module/magic-context.md`](../module/magic-context.md); the design is in [`rust-module.md`](rust-module.md).

## Chat tool versions

Raise the middle number when changing a tool description or adding an optional argument, and the last number for a correction that changes neither what the model sees nor what a call means. Raise the first number only for a change in meaning, after discussing it with the module owner: chats pinned to the old major can no longer call that tool. Publishing a new version does not rewrite a running chat's prompt; the runner decides when to pick up a newer definition of the same major.

## Summarizer status and "Summarize history"

Apps read one chat's status with `session_data.read`, section `summarizer`, and can reread it when `context.watch` names the chat. The status is `idle`, `running`, `waiting`, or `paused`. When waiting, `on: "account"` means a model account hit its limit, `on: "person"` means a person must sign in, and `on: "capacity"` means no model can take the run right now. No one needs to act then, unless the row has a `cause`. `on: "spend_limit"` means a spending limit the person set holds the summary back. Its `until_ms` is when that limit starts anew, or the next try when the runner named no such time; until then the module tries again every hour, and at once on “Summarize history”, because the limit can be raised at any time. A summary or nightly task asks a runner that declares `on_spend_limit` to refuse at the limit, so it raises no card for the person. With the `cause` code `totals_unsynced` the module only couldn't check the limit, because the spending of the other computers couldn't be read: an app must not say that the limit is reached, and `until_ms` is the next try. An app that doesn't know a value of `on` shows a plain wait. Account and capacity waits show `until_ms` when known. A person wait has no end time: it stays until the person signs in, also after the time of the next scheduled retry has passed. When paused, `until_ms` is the next scheduled wrap-up retry. A pause without `until_ms` goes on with the chat's next message. A pause or a capacity wait has a `cause` with the code `no_model` when the newest run ended because AI Model Routing had no model for it for a reason that waiting doesn't end, such as a key the settings keep out of background work. Its `message` is Routing's own sentence for the person, when Routing gave one. Every `cause` also has `causes`, the same reason as codes that an app shows in the person's language: first the module's own entry, then the ones Routing sent. The `cause` goes away once a run gets a model, the pause or wait ends, or the chat loses its summarizer. Raw message and token counts are absent when a live chat's transcript index is not ready; a chat that is not live may show the counts the module saved when it last counted them. The read also shows the progress of “Summarize history” and keeps its result until both the next user turn and ten minutes after it ended. The progress shows `stopped` if the history the run was to summarize changes or the chat loses its summarizer. After a module restart, Setup reconciles committed summaries with the saved progress; the run that committed last before the restart may be missing from the recorded run count.

On a quiet chat, “Summarize history” can retry a failed or empty run, or retry storing a held result without another model run. The timer can start at most six paid runs between publications. Any publication resets that count. Runs refused before a model is called back off too, and all timer retries stop 24 hours after the module accepted the command or after the latest publication, whichever is later. Apps do not receive past retry times; a retry may fire late after a computer sleep. If you stop “Summarize history” while the chat is being moved (to another computer or another harness), the stop is kept in memory and applied if the move is called off and the chat stays where it was, but a module restart before the move ends loses that stop along with the other jobs held for the chat.

A summary run in flight when the module restarts is not wasted when its answer arrives. When the chat is set up again, the module reads that run's answer instead of asking again. It publishes the answer as usual if the run finished with a complete, valid answer to the question the module would ask now. While it reads the answer, the chat's status shows `running`; before the chat's Setup, a read shows no run. Any other run is dropped, and the chat's next summary pass sends that part of the history again: a run that failed, met an account limit or another wait, was cut off, gave an invalid answer, or can no longer be read, and a retry after a failed first attempt. The dropped run costs one more model run, its usage is not reported to the model router, and its share of the summary budget stays spent. When the dropped run was one that “Summarize history” started from its own retry timer, it counts toward that command's retries.

The step after a summary, in which a model decides which of its facts become memories, also survives a restart. If the module restarts before that answer arrived, the facts go back to the project's queue and a later summary of the project asks about them again. If the answer had already been saved, it is kept: when the chat is set up again and its memory pack is known, the answer is checked and applied as if it had just arrived, and nothing is asked twice. If the chat stays away for a day, the facts go back to the queue. A saved answer does not stop a move: when a chat with facts in it moves to another computer, the answer is dropped, its facts go back to the queue, and the moved chat's facts travel with it. Deleting a chat drops such an answer in the same way, so that the other chats' facts in it are not lost. A fact is tried three times before it is left for review. A restart does not count as a try, with two exceptions: the module ended while it was working on that very fact, or restarts have interrupted the same fact more than ten times.

When routing ends a run in a wait and no model really failed (an account limit, a needed sign-in, or no capacity), and the run reported token counts, the summarizer keeps that wait and charges the attempt. It keeps its reservation spent and starts the short failure hold, even for an ordinary summary started by chat activity. While the chat's context is not yet near full, the spent reservation can keep its next ordinary summary from starting until the 10-minute budget window ends. Other routing results are not affected by this rule; unreported steps alone do not count as usage. When routing returns a real failure instead of a fallback's wait, the app shows the failure, not that the fallback needs sign-in or an account. The first model can then try again after the short failure pause. Free retries are spaced out and the timer still gives up 24 hours after acceptance or the latest publication. Stopping a wrap-up disables its retries without hiding a wait the summarizer has reported.

"Summarize history" also works for an idle chat that is not in memory, such as a quiet chat of a Fonso, your long-lived AI partner. Its preview of a chat that is not in memory answers from the chat's saved state alone, without reading the runner: it offers Run, but cannot show how many messages are still unsummarized. The run then reads the chat's transcript from the runner before it starts, so its answer takes as long as that read. If the read does not succeed, the run answers `not_ready` (nothing started; try again); a chat in memory whose transcript is not read yet answers the same. `not_managed` means Magic Context does not summarize the chat.

## Diagnostic findings

`diagnostics.findings` is a management query for Basal's authorized flow routes, not for chat tools, direct callers, or app relays. Omit `window_ms` (or send null) for six hours; otherwise send an integer from 1 ms through seven days. The reply sorts findings by severity, descending count, check and key. It stays below 65,536 bytes by omitting whole findings from the end and reporting `findings_omitted`. Samples contain only identifiers, codes and times, not stored error or refusal text.

| Check | What it reports |
| --- | --- |
| `summary_failures` | Warn by summary task and failure class after at least eight runs of that task end in the window and at least a quarter fail. Error when a chat's three newest ended runs of that task all failed and the newest ended in the window. An intentional stop or account wait is not a failure. The time index excludes runs that started more than seven days before the window, even if they ended in it. The streak check visits at most 200 chats, selected by newest failure; `coverage.summary_failures.chats_omitted` reports any not checked. |
| `nightly_task_failures` | Warn when a scheduled project's task most recently ended in failure in the window. Error if the previous run also failed. Losing a lock or lease counts as failure; a skip is not a failure and breaks the streak. |
| `view_refused` | Warn from the first refusal of a published view, grouped by runner, harness and code. Error when one chat has at least three refusals of that code in the window without a later acceptance. |
| `index_write_failures` | Warn after three background search-index writes give up in the window. Recent messages may not appear in search. |
| `evidence_unavailable` | Error naming any check whose source could not be read. Other checks still report their findings. |

The query opens `mc.db` read-only and does not fall back to the chat writer. Refusal and index evidence each keep at most 2,000 events and seven days, in memory only. `coverage` identifies the start of available ring evidence and whether events were evicted. Restarting Magic Context resets these two histories.

A run that waits for a full account after using tokens can be stored under the runner's failure class; when the store does not mark the wait, it can count as a summary failure.

## Moving a chat to another harness

Moving an agent to another harness on the same computer is started in the app and run by Agent Coordination (the prefrontal module). Only Agent Coordination can ask Magic Context to check whether a chat's memory can move and to move it (the `mc-harness-switch/v1` service); any other caller is refused when it connects. While Magic Context checks or moves a chat, a move of the same chat to another computer waits. While it moves one, neither the old nor the new chat is served until the move is recorded. If the store is locked before the move writes anything, the move answers `move_failed` and nothing is written; Agent Coordination then stops and asks a person to look. A summary run of the old chat that is in flight when a move starts loses its work: the new chat summarizes that range again, and no summary is lost or put in the wrong place. Magic Context keeps a passed check for at most ten minutes, and only among the eight newest finished answers of these operations; once the check is no longer kept, the move answers `not_checked` and Agent Coordination checks again. Asking for a finished move again after the new chat has started answers `session_already_moved` with `moved_to`, the chat the old one moved to, because the move's saved answer, which tells the new chat what its first request contains, is out of date by then. Asking for it again before that answers the move's saved answer, read from the store: the same in the running Magic Context and after a restart, without reading the list again and without touching either chat. Every request, repeated or not, first gets what a first request would get now: a retired chat, a chat another operation holds, a chat that was moved to another computer or archived (`session_moved`, the answer every runner gets for it), or an old chat that already moved and whose new chat has started (`session_already_moved`, for `move.check` too, before the list is read). So an answer Magic Context remembers is never given for a chat that has changed in one of those ways since. Only a check that passed is remembered, and a repeat of it replays the pass; `move.run` asks everything again itself. A check that found obstacles is made again when it is repeated, so a repeat sees an obstacle that has gone since. A chat that was itself moved into can be moved on, for example back to the harness it came from. One limit: if Magic Context stops just before a move's first write, and the same chats are then moved by hand with `ck-mc move-in` and any list with the same messages, a repeated request answers that move as done, with the hand move's own saved answer (including its tag floor, the highest tag number the old chat had used), even when the hand move's list differed from the request's in another field. If the move did not start but Magic Context could not take back the note it writes in its store before a move starts (naming the two chats and the list), both chats stay closed and the move answers `chat_held` with `cleanup_failed`; repeating the request removes the note and frees them. A chat whose agent was retired is never moved: once Magic Context is deleting the chat's data, has deleted it, or set its delete aside, `move.check`, `move.run` and `wrapup.start` answer `session_retired` (the answer `ck-mc move-in` gives) before they hold or write anything; while a retire is still deciding about the chat they answer `chat_held` with `cause: retire_deciding`, which ends within a minute or so. A retire leaves alone a chat that a check or move holds, and considers it again on a later pass over the retired agents' chats. When a retired chat had been moved by this service, its note goes with the move's own records. One limit: if Magic Context stopped between writing that note and the move's first write, and the chat is then retired, the note stays behind. It holds the two chat names, the runner and harness names and a checksum of the list, no message text, and `ck doctor` counts it among move records that name no owner.

Before the move, Agent Coordination asks Magic Context to summarize the chat's whole history (`wrapup.start`), the same as a person's "Summarize history" that keeps no message, and follows the summarizer's progress with `summarizer.read` and `summarizer.watch` (one hint for each change of the chat's summarizer status, or of whether the chat is held). An idle chat is brought up to date first by reading the runner's transcript and the view the runner applies (the edits Magic Context last asked it to make to the history); nothing is sent to the runner for that. When the summaries reach the end of the chat, Magic Context hands the runner the view that shows them, and only then does the wrap-up count as finished or `wrapup.start` answer `nothing_to_do`. So a chat that is closed right afterwards is closed with its summaries in place. The answer `chat_held` means another operation of Magic Context holds the chat (a check or move of another harness switch, or a move to another computer); ask again later. `wrapup.start` does not try to clear a hold left by a move whose records could not be read; only the move operations do that. `summarizer_off` means the chat has no summarizer: it never had one, its preset has none, or (with `cause: runner_refused` and the runner's `reason`) the runner refused Magic Context as its summarizer. `not_ready` with `retry: true` means the chat is still being brought up to date or a read failed; with `retry: false` (`cause: transcript_behind`) the chat has to run once first. If Magic Context cannot save the wrap-up's target (how far the summary must reach), it answers `not_ready` with `retry: true` and writes an error line to the module log. `summarizer.watch` also hints when a move or a retire starts or stops holding the chat. An app watching a chat does not get a notice at the moment a move hold is taken or released; it sees the refusal at its next read or at the next change of the chat's rows.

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

If a local move overlapped an install on an older build, recovering that install can still remove the moved rows or the saved move reply.

An older build still enforces the move journal but ignores the newer outgoing chat hold records; if it ends a hold without removing its record, the next start of a build that recognizes the record repairs it.

## Stores

Magic Context creates `mc.db` at startup if needed. If only `context.db` exists, it checks that file's schema read-only. Schema 106 or later identifies an earlier module store: Magic Context checkpoints its write-ahead log, closes it, and renames the main file to `mc.db`. It removes the empty SQLite companions. Schema 105 or earlier identifies a standalone plugin store, which the module leaves in place and never migrates. When `mc.db` already exists, the module does not open `context.db`.

On macOS, Magic Context asks the drive to flush its cache when it checkpoints the write-ahead logs for `mc.db` and `sessions.db` and when SQLite writes a new log header after a restart. This protects checkpoints and log restarts against power loss when the flush reaches the disk, but recent writes can still be lost: `mc.db` normally does not sync every commit, and `sessions.db` syncs each commit without asking the drive to flush its cache.

When the newest summary of a chat can't be decoded, the chat's next summary takes its number and its row is deleted. Magic Context first writes the row to `damaged-summaries/` beside `mc.db`: one JSON file for each time, readable only by its owner, that names the chat and holds every column with the type SQLite has for it (for example `{"text": "high"}` where a number belongs). The log line `summaries that can't be decoded were copied to a file` gives the row ids, the text lengths and the file. If the file can't be written, the row stays. The new summary can't be stored beside it, because a chat has each number once, so it is held and each later job of the chat tries again. The files go when the chat is erased, its agent is retired or its project is removed, and a start deletes those of chats that are no longer on this computer.

## Memory packs

Magic Context carries two memory packs of its own, compiled into the module and also published in the CortexKit package catalog. A project of the software kind uses the built-in software pack; the pack a project is given in the catalog is not applied to its chats yet. A chat whose agent is pinned to a pack this computer cannot use saves no memories until that computer can use it, and picks up the pack at its next start. When Entorhinal installs a memory pack from the catalog, Magic Context first reads and checks every file of it on this computer, and refuses a pack it could not use before anything is pinned to it.

Run `ck-mc packs list` (or `ck-mc packs list --json`) to see the compiled packs without connecting to the daemon or opening a store, for example to compare them with what `ck packages preview-release` shows before a publish. Each entry gives the name, version, role, SHA-256 of `ck.json`, file count and total uncompressed bytes, including `ck.json` in both counts.

## Permanent deletes

After a permanent delete is cancelled or refused as busy, trying again starts a new run with a new request ID.

`chat.erase` answers `absent` only when nothing of the chat is left in the stores. When an earlier deletion of the chat failed, the call tries it once more; if it fails again, the refusal is `store_unavailable` and the caller can ask again later.

When a chat was once moved to another computer or archived, Engram holds a copy of what Magic Context stored of it. `chat.erase`, a project's removal and the retirement of an agent also ask Engram to discard that copy, for the name a chat had before a harness switch too. The request is written down before the chat is deleted and asked again until Engram has done it. The copy that an archive or another computer still uses is left alone.

An imported chat whose agent or project was deleted can be imported again. It comes as a new chat from the old program's messages; what was written in the deleted chat stays gone. `import.scan` offers it once the deletion has ended, which takes a minute or two after an agent was deleted. A late repeat of the first import is refused with `chat_retired`.

Removing a project deletes the chats that are in the project now: the project a chat was last set up in counts, and the project its newest summary was written for counts only for a chat without a saved state.

## `memories.fit`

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
  If the daemon cannot supply a project view, the fit uses the last good one,
  also after a restart, and the user settings when there is none.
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
