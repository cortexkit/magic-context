# mc-app-read-samples-v33

This set replaces the v32 preview. The watch notice has not changed. The
only differences in JSON samples are:

- [`summarizer-paused.json`](summarizer-paused.json) now shows a “Summarize
  history” retry timer and its wall-clock `until_ms`.
- [`summarizer-paused-no-timer.json`](summarizer-paused-no-timer.json) is new.
  A pause without `until_ms` goes on with the chat's next message.
- `summarizer-paused-until-passed.json` is removed: a pause no longer gives
  a transcript time that can pass while the summarizer is still held.

All other JSON files from [v32](../mc-app-read-samples-v32/README.md) are
byte-identical. `SHA256SUMS` pins the complete new set in filename order.

`session_data.read` section `summarizer` returns `row.summarizer` for one
chat. Reread it when `context.watch` names the chat. The `meta` section and
the “Summarize history” preview and command reply are unchanged.

| State | Meaning |
| --- | --- |
| `idle` | No summary attempt in progress or hold on the next one. |
| `running` | A summary attempt is in progress. |
| `waiting` | A model account hit its limit (`on: "account"`), a person must sign in (`on: "person"`), or no model can take the run just now and no one needs to act (`on: "capacity"`). Account and capacity waits show their own `until_ms` when known; person waits do not. |
| `paused` | The summarizer is not trying again yet. Only a scheduled wrap-up retry carries `until_ms`, the time of its next attempt. |

`unsummarized_messages` and `unsummarized_tokens` are exact raw counts;
either can be absent until the chat has activity after the module is updated.

A run that fails or publishes nothing can trigger up to six timer attempts
in addition to that run, after delays of 1, 5, 15, 30, 60 and 60 minutes;
an account, capacity or sign-in wait's own deadline does not spend a step,
and publication resets the count.

`wrapup.total_messages` is fixed at acceptance. `done_messages` never
decreases or exceeds it, and `runs_done` counts the wrap-up's model runs that
published summaries. A failure or wait does not end the wrap-up. `ended`,
`ended_ms` and the `reason` for `stopped` describe the retained outcome,
available until both the next user message handled by the module and ten
minutes after `ended_ms`. Only `ended: "finished"` includes
`through_message_id`, the id of the last message the wrap-up summarized.
A “Summarize history” started before v32 shows no progress object. After
the module restarts, a finished wrap-up can stay readable past the chat's
next message, until the chat is set up again and gets another one.

To regenerate the two new pause examples and the complete sorted checksums:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::tests::samples_v33 -- --exact
```
