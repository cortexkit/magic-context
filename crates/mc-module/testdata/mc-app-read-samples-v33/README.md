# mc-app-read-samples-v33

This set replaces the v32 preview. The watch notice has not changed. The
only differences in JSON samples are:

- [`summarizer-paused.json`](summarizer-paused.json) now shows a “Summarize
  history” retry timer and its wall-clock `until_ms`.
- [`summarizer-paused-no-timer.json`](summarizer-paused-no-timer.json) is new.
  A pause without `until_ms` goes on with the chat's next message.
- `summarizer-paused-until-passed.json` is removed: a pause no longer gives
  a transcript time that can pass while the summarizer is still held.
- [`summarizer-waiting-person-after-retry-floor.json`](summarizer-waiting-person-after-retry-floor.json)
  still asks for sign-in after the scheduler may try again.
- [`summarizer-waiting-person-stopped-wrapup.json`](summarizer-waiting-person-stopped-wrapup.json)
  and [`summarizer-waiting-account-stopped-wrapup.json`](summarizer-waiting-account-stopped-wrapup.json)
  show real waits even though the wrap-up cannot retry on its timer.
- [`summarizer-wrapup-recovered.json`](summarizer-wrapup-recovered.json)
  starts at zero progress on the work still uncovered when first seen, and
  does not name a retry time for a target restored without a saved schedule.
- [`summarizer-wrapup-stopped-summarizer-off.json`](summarizer-wrapup-stopped-summarizer-off.json)
  shows a wrap-up stopped when its chat no longer has a summarizer.
- [`summarizer-wrapup-paused-after-retry-window.json`](summarizer-wrapup-paused-after-retry-window.json)
  keeps the wrap-up visible after its 24-hour retry window ends.
- [`summarizer-wrapup-paused-after-retry-time.json`](summarizer-wrapup-paused-after-retry-time.json)
  omits an elapsed retry time even if the worker has not fired yet.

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

`unsummarized_messages` and `unsummarized_tokens` count raw history, using
the same token calculation as the preview's “Raw history” fact. A live chat
omits both counts while its transcript index is not ready. A chat that is
not live shows saved counts as of the module's last successful look at the
chat, if there are any.

A person wait does not clear or send a watch hint when the time of the
scheduler's next retry passes. It clears when a later run starts or a later refusal names a
different party. The state can briefly show `running` each time the module
tries again, then return to `waiting` on `person` if sign-in is still needed.
An ordinary summary's sign-in wait is shown while the chat is live in the
module; a wrap-up's is kept with the wrap-up.
A stopped wrap-up does not hide a sign-in, account or capacity wait. The
stop mark pauses its retry timer, not the chat's wait; without a real wait
the stopped wrap-up shows `paused`.

A wrap-up can use up to six model runs started by the timer between
publications, after delays of 1, 5, 15, 30, 60 and 60 minutes. A run that was
paid for counts even if it then met a wait. A firing refused before any
model ran does not spend a paid try. Consecutive refusals back off at the
same delays, repeating the last 60-minute delay, and never retry before the
wait ends. A held publication is checked on its own copy of this schedule
without starting another model run, unless the wrap-up is stopped. In that
case the next job that reads summaries retries the held publication. Any publication, including an ordinary
summary, resets the try count. The timer gives up 24 hours after acceptance
or the most recent publication, whichever is later; the target then waits
for eligible chat activity.

A saved target with no retry state waits for the next eligible chat message
or a newly accepted wrap-up, rather than starting a timer on Setup. The
read never serves an elapsed `until_ms`. Before Setup after restart, a saved
timed retry is `paused` without a time; a saved person wait still asks for
sign-in. A retry can fire late by the length of a computer sleep, without a
burst of missed firings. A stop that arrives while a move holds the chat is
kept in memory: it is applied if the chat stays and dropped if it moves. A
module restart before the move ends loses that stop along with the other
held jobs, leaving the previously saved state.

`wrapup.started_ms` is the acceptance time, and `total_messages` is fixed at
acceptance. For a wrap-up that started before this build or whose progress a
rollback dropped, the start time and counts are from the next Setup, when
this build first sees the target: the total is what still needs summarizing,
and `done_messages` and `runs_done` start at zero. `done_messages` never
decreases or exceeds the total. `runs_done` counts published model runs whose
end the module recorded. If it crashes between publication and the state
save, the next Setup reconciles coverage and the ending and hints the chat;
`runs_done` can be one short.

A failure or wait does not end the wrap-up. `ended`, `ended_ms` and the
`reason` for `stopped` describe the retained outcome, available until both
the next user message handled by the module and ten minutes after `ended_ms`.
Only `ended: "finished"` includes `through_message_id`, the id of the last
message the wrap-up summarized. The `stopped` reasons are `history_changed`
(the target message no longer matches the chat) and `summarizer_off` (the
chat no longer has a summarizer). Show an unknown reason as plain “stopped.”
After the module restarts, an ended wrap-up can stay readable past the chat's
next message, until the chat is set up again and gets another one.

`started_ms`, `ended_ms`, and `until_ms` are Unix epoch milliseconds.

To regenerate the status examples and the complete sorted checksums:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::tests::samples_v33 -- --exact
```
