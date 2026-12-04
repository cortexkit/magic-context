# mc-app-read-samples-v32

`session_data.read` section `summarizer` returns `row.summarizer` for one
chat. The chat's `context.watch` hint has the same shape as before; reread
the section when it names the chat. The `meta` section and the “Summarize
history” preview and command reply are unchanged.

| File | Request and reply |
| --- | --- |
| [`summarizer-idle.json`](summarizer-idle.json) | No attempt in progress and nothing is holding the next one. |
| [`summarizer-idle-counts-unknown.json`](summarizer-idle-counts-unknown.json) | Idle chat whose raw counts are not yet known. |
| [`summarizer-running.json`](summarizer-running.json) | A regular summary attempt is running. |
| [`summarizer-wrapup-running.json`](summarizer-wrapup-running.json) | A “Summarize history” run is in progress. |
| [`summarizer-waiting-account.json`](summarizer-waiting-account.json) | An account limit holds the next attempt until `until_ms`. |
| [`summarizer-waiting-person.json`](summarizer-waiting-person.json) | A person must sign in; no retry time is shown. |
| [`summarizer-waiting-capacity.json`](summarizer-waiting-capacity.json) | No model can take the run right now; no one needs to do anything. |
| [`summarizer-paused.json`](summarizer-paused.json) | A failed or stopped attempt pauses the summarizer. |
| [`summarizer-paused-until-passed.json`](summarizer-paused-until-passed.json) | The pause's `until_ms` is past, but no chat activity has triggered a retry. |
| [`summarizer-wrapup-finished.json`](summarizer-wrapup-finished.json) | The wrap-up reached its target and names the last message it summarized. |
| [`summarizer-wrapup-stopped.json`](summarizer-wrapup-stopped.json) | The last message the wrap-up aimed to summarize was removed or replaced (`reason: "history_changed"`). |
| [`watch-summarizer-change.json`](watch-summarizer-change.json) | An ordinary watch hint naming a chat whose summarizer changed. |

When waiting, `on: "account"` means a model account hit its limit, `on:
"person"` means a person must sign in, and `on: "capacity"` means no model
can take the run right now and no one needs to act. Account and capacity
waits show `until_ms` when known; person waits do not.

In `paused`, `until_ms` means “not before this time”: the summarizer tries
again at the chat's first activity after it. `unsummarized_messages` and
`unsummarized_tokens` are the current raw counts; either can be absent for a
chat that has had no activity since the module was updated.

`wrapup.total_messages` is fixed at acceptance. `done_messages` never
decreases or exceeds it, and `runs_done` counts the wrap-up's model runs
that published summaries. A failure or wait does not end the wrap-up.
`ended`, `ended_ms`, and the `reason` for `stopped` describe the retained
outcome, available until both the next user message handled by the module and ten
minutes after `ended_ms`. Only `ended: "finished"` includes
`through_message_id`, the id of the last message the wrap-up summarized.
A “Summarize history” that was started before the
module was updated shows no progress object.
After the module restarts, a finished “Summarize history” can stay readable
past the chat's next message, until the chat is set up again and gets another one.

All [v31](../mc-app-read-samples-v31/README.md) JSON samples are copied byte
for byte. `SHA256SUMS` pins the complete set in filename order.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::tests::samples_v32 -- --exact
```
