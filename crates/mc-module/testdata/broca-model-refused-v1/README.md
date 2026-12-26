# A message whose model can't be used

Two reasons for which Model Runner refuses a message for good, and how each looks to a program that
sent it or shows the chat. These examples come from the 0.4.291 candidate. Before, both had the code `open_failed`, and
nothing said which model or provider was meant.

- `provider_not_signed_in.*`: the provider has no login left in the vault. Here somebody removed the
  only key of a company gateway. The person needs a key or a sign-in for this provider, or another
  model.
- `model_unknown.*`: the provider's models don't include the one that the message names. The person
  needs another model.

A login that has run out is something else when the model list has the provider: then the run starts
and pauses for the sign-in (`paused`, `auth_required`).

In both sets the chat has one answered question. Then one message waits behind that answer and is
refused when its turn comes, and another is refused at once.

| File | Meaning |
| --- | --- |
| `*.session.send.reply.json` | The refusal of a message sent to the idle chat. It is an error reply; nothing was stored. |
| `*.session.send_status.reply.json` | The status of the message that had waited: `finished`, `reason: "error"`, and no `delivered`. It never reached the model. |
| `*.run.status.reply.json`, `*.run.result.reply.json` | The same message's run, with the code as `error.provider_code`. |
| `*.session.subscribe.frames.jsonl` | What a program that follows the chat gets for it, one frame a line: `run_started`, `error`, `run_finished`. |
| `*.session.head.reply.json` | The chat afterwards. `last_run_state` is still the answered question's run: a message that never started a run doesn't replace it, so the head doesn't name this error. |
| `SHA256SUMS` | SHA-256 of every other file here. |

`detail` names `class` (always `permanent`), `provider` and `model`. `message` is for a log; its
words can change.

The replies come from Model Runner's real serve connection with a stand-in for the vault and the
provider. The chat, its text and the names are synthetic; ids, digests and times are those of the
recording. All twelve replies and streams are as sent. Compared with the first sample set, only
the time of the last change, the log incarnation and the digests differ.
