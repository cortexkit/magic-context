# Antigravity: notes that go with a tool's result, and calls handed back

Recorded against the real Antigravity agent 1.6.1 on Linux, with stand-ins for the model and
the tools. Each pair holds the request and response JSON bodies.

## A note with a tool's result

A chat's `echo` call is running. The compaction provider `magic-context` sends a reminder with
`delivery: ["tool_result", "steer", "idle_start"]`. The module's tool server puts it at the end
of the tool's answer, and the agent stores it there, so the model reads it in the next request
and in every later one.

- `role-describe`: `delivery_order_modes` is `["tool_result", "steer", "idle_start"]`, and
  `notices`, `call_yield` and `notice_yield` are declared. `turn_system` is not.
- `session-send-note`: the reminder is accepted and `pending`.
- `session-send-status-waiting`: still `pending`, without `delivered`, while the tool runs. It
  stays so until the agent has stored the result that carries the reminder.
- `session-send-status-delivered`: `delivered.as` is `step`, and `call_key` names the call whose
  result carried it. `run_id` is the run that made the call.
- `session-subscribe`: every STREAM_DATA body from the session's first event until the feed went
  quiet after the run. One `notice_delivered` names the result's message (`mid`), its part and
  the call. It comes just before that message's `message_started`, so a reader keeps it for the
  message or reads the message, which lists the notice itself. `tool_finished.output_bytes`
  counts the tool's own words only.
- `session-read` (with `include_display_facts`) and `session-history-display`: the result's
  message lists the reminder in `notices`, with its sender. The result itself is only what the
  tool said.
- `session-entries`: the call's part lists the reminder in `delivered`; `output` is only what
  the tool said.

Antigravity stores a call's result as a message of its own, after the reply that made the call.
The notice stands on that message, always with `part: 0`.

`session-send-note`, the two statuses and `session-entries` are `magic-context`'s calls. The
others are the calls of `occipital`, a reader the plan names.

## A call handed back

A `bash` call of `aft` is running when a person writes.

- `handed-back-session-send`: the person's message, a steer.
- `handed-back-session-read-interim`: the run after it. The call's result is the interim answer
  `aft` gave when it was asked to hand the call back, and the message follows it.
- `handed-back-late-send-status`: `aft`'s real result came while a later tool call was running,
  and went to the model with that call's result. The send id is `call_yield:<call key>`.
- `handed-back-session-read-late`: the later call's result lists it in `notices`, sent by `aft`.

`SHA256SUMS` covers every other file here.
