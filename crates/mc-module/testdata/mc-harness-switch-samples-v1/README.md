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

## The route

An internal service of the module, id `mc-harness-switch/v1`. Only the
module the daemon attests as `reserved:prefrontal` can open a route to it;
any other caller is refused when the route is opened
(`refusal-caller-forbidden.json`).

A request is `{"method", "params"}`. An answer comes as `{"result": …}`; a
refusal comes as an error frame with `code`, `message` and sometimes
`detail`. In each file, `request` is the request body, `reply` is the answer
as it travels, and `refusal` is the error frame's body.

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
- `move-check-running.json`, `move-run-running.json`: the work took more
  than 5 seconds. Not a refusal: send the identical request again after
  `retry_after_ms`; it attaches to the same work.
- `move-run-done.json`: moved. `view` and `tag_checkpoint` are what the
  destination installs; `source_advanced: true` would mean the old chat was
  written to while it moved.

## Refusals

- `refusal-list-gone.json`, `refusal-list-mismatch.json`,
  `refusal-list-unreadable.json`: the list is no longer there, differs from
  the request (length, checksum, or other chats), or is not a move list.
- `refusal-list-forbidden.json`: the runner does not let this module read
  the list (`detail.cause` is the runner's own code, such as
  `caller_forbidden` or `compaction_not_permitted`).
- `refusal-list-name-kept.json`: the list keeps the chat's name; this
  service moves a chat only to a new name.
- `refusal-busy.json`: two operations are already running in this module;
  retry after `retry_after_ms`. Nothing was read.
- `refusal-session-unknown.json`: the module holds no saved state of the
  chat (and no move of it is recorded).
- `refusal-chat-held.json`: another check or move of the same chat runs on
  this computer (another switch, or an agent-data move). With
  `detail.cause: "session_busy"` a job of the chat did not finish within
  30 seconds; with `"started_outside_service"` the operator's `ck-mc
  move-in` started a move of these chats, and only it finishes that move.
- `refusal-another-list.json`: the store holds a started or finished move
  of these chats for another list (any field differs, not only the
  messages); refused whatever the `switch_id`, also after a restart.
- `refusal-not-checked.json`: `move.run` without a successful `move.check`
  of the same list in this module process, and no move of these chats in
  the store. A module restart between check and run also answers this.
- `refusal-request-conflict.json`: a different request under a
  `switch_id` and operation whose first request is still running or was
  answered (a refused request is not remembered, so any request may follow
  it). It is answered by the module process that saw the first request,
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
  here names the test's simulated stop. The same code also answers a move
  whose task stopped, or whose records could not be read afterwards: the
  chats stay closed until the identical call reads them.
- A SQLite lock met before the mover's first write ("database is locked")
  is `move_failed`: nothing was written, and a person should look; it is not
  retried by repeating.
- `refusal-invalid-params.json`, `refusal-unknown-method.json`: the request
  itself is wrong.

`agent-data-busy-chat-held.json` is not this service's: it is what an
agent-data freeze or install (Entorhinal's moves between computers) gets for
a chat a harness switch holds: `busy` with `reason_code: "chat_held"`.

`SHA256SUMS` lists the SHA-256 of every file here.
