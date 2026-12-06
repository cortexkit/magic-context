# mc-harness-switch/v1 samples, step 2 (wrap-up operations)

What Magic Context's `mc-harness-switch/v1` service answers to the operations core (Prefrontal) uses before it moves a chat to another harness: start a wrap-up that summarizes the chat's whole history, read the chat's summarizer status, and watch it. The move operations (`move.check`, `move.run`) are in `mc-harness-switch-samples-v1`.

Every file is written by the test `the_recorded_step_2_samples_are_what_the_code_answers` (`crates/mc-module/src/harness_switch/wrapup_samples_tests.rs`) from the real code, and the test fails when a file differs from what the code answers. `SHA256SUMS` covers every file here, this one included.

Each file holds the request as core sends it (`{method, params}`) and either the reply (inside `{"result": …}`, as every answer of this service travels) or the refusal (`{code, message, detail}`, sent as an error frame).

## `wrapup.start {switch_id, chat}`

- `wrapup-start-scheduled.json`: a wrap-up up to the chat's newest message was accepted; `total_messages` is how many messages it summarizes. Recorded on an idle chat whose worker was gone: Magic Context first read the runner's transcript and applied view, sent nothing, then accepted. The same request again answers the same, and a wrap-up already saved with this target is kept.
- `wrapup-start-nothing-to-do.json`: all history is already summarized; `through_message_id` is the last message the summaries cover (`null` here: the recorded chat has no message yet, so nothing was ever summarized).
- `refusal-request-conflict.json`: the same `switch_id` was used for a different `wrapup.start` request.
- `refusal-session-unknown.json`: Magic Context holds no saved state of the chat.
- `refusal-session-moving.json`, `refusal-session-moved.json`: the chat's own harness move has started but not finished, or has finished.
- `refusal-chat-held.json`: another operation of Magic Context holds the chat: a harness switch's check or move, or a move to another computer (both give exactly this answer). Ask again later.
- `refusal-chat-held-retire-deciding.json`: `cause: retire_deciding`: the chat's agent was retired and Magic Context is deciding whether to delete the chat's data. This ends within a minute or so; ask again. `move.check` and `move.run` give the same answer. Once the chat is being deleted, has been deleted, or its delete was set aside, all three operations answer `session_retired`, the word the operator's `ck-mc move-in` gets.
- `refusal-summarizer-off-never-set-up.json`: the chat only ever used Magic Context's tools; it was never set up with a summarizer.
- `refusal-summarizer-off-no-summarizer.json`: the chat's preset has no summarizer.
- `refusal-summarizer-off-runner-refused.json`: the runner refused Magic Context as the chat's summarizer (`compaction_not_permitted`); `detail.reason` is the runner's own word (`session_not_held`, `no_compaction_item` or `provider_mismatch`). Not worth repeating until the chat is set up again.
- `refusal-not-ready-retry.json`: `retry: true`: a state that ends by itself (the chat is still being brought up to date, or a read of the runner failed); send the same request again shortly.
- `refusal-not-ready-transcript-behind.json`: `retry: false`, `cause: transcript_behind`: the chat has to run once before its history can be summarized. Recorded from `wrapup_refusal` (the function that maps every reason the code gives to its answer), because the test chat cannot be put in that state.
- `refusal-no-safe-boundary.json`: the history cannot be cut at its end. Recorded from `wrapup_refusal` in the same way: a wrap-up that keeps no message always cuts after the newest message, so Magic Context does not give this answer today.

## `summarizer.read {chat}`

- `summarizer-read.json`: the chat's summarizer status, exactly the `summarizer` section the apps read. Recorded after the accepted wrap-up's first run failed (the test runner gives it no model), so the wrap-up waits to try again. The clock's values (every `…_ms` number) are set to 0 and `version` to `recorded`, so the file does not change from run to run; everything else is as the code answered.

## `summarizer.watch {chat}` and `summarizer.unwatch {chat}`

- `summarizer-watch-hint.json`: the one frame a watch streams on the route each time the chat's summarizer status, or whether the chat is held or moved, changes. It names the chat only; read the status with `summarizer.read`.
- `summarizer-unwatch.json`: the answer to `summarizer.unwatch`: `unwatched` is true when a watch of the chat on this route was ended. A watch also ends when the route closes.
