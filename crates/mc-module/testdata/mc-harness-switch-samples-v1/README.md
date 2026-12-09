# mc-harness-switch/v1 samples

Requests, answers and refusals of Magic Context's `mc-harness-switch/v1`
service, recorded from the real code by the test
`harness_switch::tests::the_recorded_samples_are_what_the_code_answers`
(`MC_WRITE_HARNESS_SWITCH_SAMPLES=1` writes them again). Prefrontal calls
this service to check that a chat's memory can move to another harness on
the same computer, and to move it.

The chat is the synthetic one of `../harness-change-move/forward.json`:
`opencode2/oc-synthetic` with one summary, moving to
`claude-code/cc-synthetic` on runner `thalamus-harness`.

## Changes from the previous recording

- `agent-data-busy-chat-held.json`: the reason and message now name both
  harness switches and legacy imports as operations that can hold the chat.
  The refusal code, reason code and ref are unchanged.

## The route

An internal service of the module, id `mc-harness-switch/v1`. Only the
module the daemon attests as `reserved:prefrontal` can open a route to it;
any other caller is refused when the route is opened
(`refusal-caller-forbidden.json`).

A request is `{"method", "params"}`. An answer comes as `{"result": …}`, as
the module's other internal services answer; a refusal comes as an error
frame with `code`, `message` and sometimes `detail`. In each file,
`request` is the request body, `reply` is the answer as it travels, and
`refusal` is the error frame's body. (The list pages the module reads from
a runner follow a different rule, the one `cortexkit-role-compaction` sets
for the `compaction-runner` route: the page is the reply body, bare.)

## Operations

`move.check` and `move.run` take the same params: `switch_id`, `source` and
`destination` (`{harness, session, runner}`), and `list`
(`{id, bytes, sha256, messages, served_by}`). The module reads the list
from the runner that sealed it (`served_by`: `source` or `destination`)
with `harness_move.list_page` on that chat's own route
(`list-page.json`), puts the pages together, and compares length and
SHA-256 before it parses anything.

- `move-check-ok.json`: the chat can move. `messages` counts the list's
  rows that become messages of the new chat; `summaries` counts the old
  chat's summaries.
- `move-check-obstacles.json`: it cannot; every obstacle with its count.
  Only a check that passed is remembered: a repeat of it replays the pass,
  and a repeat of a check with obstacles checks again.
  Every completed check includes `hidden_unsummarized`, even when it is zero.
  It counts entries that have no summary and are already hidden from the
  model. It is not an obstacle.
- `move-check-running.json`, `move-run-running.json`: the work took more
  than 5 seconds. Not a refusal: send the identical request again after
  `retry_after_ms`; it attaches to the same work.
- `move-run-done.json`: moved. `view` and `tag_checkpoint` are what the
  destination installs; `source_advanced: true` would mean the old chat was
  written to while it moved.

## Refusals

Every code below, with every `detail.cause` it can carry:

- `refusal-list-gone.json`, `refusal-list-mismatch.json`,
  `refusal-list-unreadable.json`: the list is no longer there (the runner
  answered `harness_move_list_gone`), differs from the request (length,
  checksum, or other chats), or is not a move list.
- `refusal-list-forbidden.json`: the runner does not let this module read
  the list, because it does not accept this module as the chat's
  compaction provider (the role through which Magic Context shortens and
  summarizes the chat's history). `detail.cause` is the runner's code:
  `compaction_not_permitted` (the compaction contract's code, recorded
  here) or `caller_forbidden` (the code earlier runner builds sent for the
  same refusal), both answered the same way.
- `list_unreadable` causes, each closed (repeating the same request cannot
  help): `refusal-list-served-by-destination.json`
  (`harness_move_served_by_destination`: the list was asked of the old
  chat's runner, but the new chat's runner serves it; `served_by` names the
  wrong runner), `refusal-list-unknown-method.json` (`unknown_method`: the
  runner holds no move lists), `refusal-list-envelope.json`
  (`invalid_reply`: the runner's reply was not a bare page), and from the
  runner `invalid_params`; `deadline` (the whole read took over 120 s) and
  `page_ceiling` (over 4,096 pages) come from the reader itself.
- `refusal-list-name-kept.json`: `list_unreadable` with cause `name_kept`:
  a move must change the harness or the session name. Use `rekey-runner`
  to change only the runner.
- `refusal-busy.json`: two operations are already running in this module;
  retry after `retry_after_ms`. Nothing was read.
- `refusal-session-unknown.json`: the module holds no saved state of the
  chat (and no move of it is recorded).
- `chat_held`:
  - `refusal-chat-held.json` (no cause): another check or move of the same
    chat runs on this computer (another switch, or an agent-data move,
    which moves a chat to another computer).
  - `refusal-chat-held-durable-install.json` (no cause): an install or
    archive restore has claimed one of the chat names. Nothing of either
    chat changed. Send the same request again after the install finishes.
  - `refusal-chat-held-session-busy.json` (`session_busy`): a job of one of
    the chats did not finish within 30 seconds, or jobs kept starting.
  - `refusal-chat-held-started-outside.json` (`started_outside_service`):
    the operator's `ck-mc move-in` started a move of these chats, and only
    it finishes that move.
  - `refusal-chat-held-records-unread.json` (`move_records_unread`, with
    `rerun: true`): an earlier move of one of these chats could not have its
    records read afterwards, and they still cannot be read. Both chats stay
    closed; send the same request again.
  - `refusal-chat-held-cleanup-failed.json` (`cleanup_failed`, with
    `rerun: true`): the move did not start, but the service could not take
    back the record it wrote before the mover. Both chats stay closed until
    the next request on them takes it back; send the same request again.
- `refusal-another-list.json`: `request_conflict` with cause
  `another_list`: the store holds a started or finished move of these chats
  for another list (any field differs, not only the messages); refused
  whatever the `switch_id`, also after a restart.
- `refusal-session-already-moved.json`: the old chat already moved, and
  this service cannot answer that move with its saved reply. Here: the
  identical `move.run` repeated after the new chat had run (its first save
  drops the saved reply, whose view would be stale). An install over the
  destination likewise clears its saved reply. `detail.moved_to`
  names the chat it moved to (`{runner, harness, session}`): the caller's
  own destination means the move is complete and no view is installed
  again; another chat means stop and alert. The same code and detail come
  for a move the operator's command finished.
- `refusal-session-moved.json`: one of the chats was moved to another
  computer, or archived, by a move between computers. Both operations
  answer `session_moved`, the code every runner gets for such a chat,
  before anything is held or read: `detail.holder` names the computer that
  holds it now (`{}` when the move named none), `detail.archive` names the
  archive. Not worth repeating.
- `refusal-not-checked.json`: `move.run` without a successful `move.check`
  of the same list in this module process, and no move of these chats in
  the store. A module restart between check and run also answers this, and
  so does a check older than ten minutes or pushed out by eight later
  answers: check again.
- `refusal-request-conflict.json`: a different request under a
  `switch_id` and operation whose first request is still running or was
  answered (a refused request, or a check with obstacles, is not
  remembered, so any request may follow it). It is answered by the module process that saw the first request,
  while that process remembers it (at most eight answers, each for at most
  ten minutes). After that, or after a restart, a request for a move the
  store holds is checked against that move's whole list instead
  (`refusal-another-list.json`).
- `refusal-mover-target-exists.json`: an example of the mover's own refusal
  before its first write; the code is the mover's (`target_exists`,
  `session_already_moved`, `translated_move_requires_new_session`,
  `session_id_kept`, `invalid_messages`, …) and both stores are untouched.
- `refusal-move-incomplete.json`: the move started and did not finish
  (`detail.rerun: true`). The identical `move.run` finishes it. The message
  here names the test's simulated stop.
  `refusal-move-incomplete-records-unread.json`: the same code when the
  move's records could not be read after the mover returned; the chats stay
  closed until an operation on them reads the records.
- `refusal-internal.json`: the move's task stopped before the mover wrote
  anything; the message is always the same and carries no error detail,
  nothing was written, and the chats are free. Send the same request again.
- `move_failed` (no sample): a mover error that names none of the mover's
  own codes, for example a SQLite lock met before the mover's first write
  ("database is locked"): nothing was written, and a person should look; it
  is not retried by repeating. `store_unavailable` (no sample): the module
  runs without its stores.
- `refusal-invalid-params.json`, `refusal-unknown-method.json`: the request
  itself is wrong.

`agent-data-busy-chat-held.json` is not this service's: it is what an
agent-data freeze or install (Entorhinal's moves between computers) gets for
a chat a harness switch holds: `busy` with `reason_code: "chat_held"`.
`agent-data-busy-unfinished-local-move.json` records that same code and reason
when a durable local move holds the chat, with the remedy if it stopped.

`SHA256SUMS` lists the SHA-256 of every file here.
