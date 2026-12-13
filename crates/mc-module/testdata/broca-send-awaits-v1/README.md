# Broca restart-drain send replies with `send_awaits`, version 1

Reader check for Model Runner's restart-drain wait (llm-runner 0.10.27 §9):
a send stored during Model Runner's restart drain answers `pending` with a
new `send_awaits: {party: "runner", reason: "runner_restart", since_ms,
deadline_ms}` member on `session.send` and `session.send_status`. The module
still pins llm-runner 0.10.12, whose `SendReply` has no such member, so these
bodies prove the unknown member never breaks a decode and changes no outcome.

These bodies and their `SHA256SUMS` lines are copied byte-for-byte from
`broca/.cortexkit/internal-docs/samples/send-awaits-v1/` (that file's own
sha256 starts `14a0ba20e24cb552`). `before/` is today's Model Runner;
`after/` is the new one, with three cases each. The sample README there
describes the synthetic test that captured them; each JSON file is the
captured `{"result": ...}` body with a final newline added, and `SHA256SUMS`
covers the twelve JSON bodies.

## Files

| File | Operation | What it is |
| --- | --- | --- |
| `before/drain-send.json`, `before/drain-send-status.json` | `session.send`, `session.send_status` | A send stored on an idle session while another session keeps the accepting drain open: `pending` with a `submission_id`. |
| `before/recovered-send.json`, `before/recovered-send-status.json` | `session.send`, `session.send_status` | After reopening the store in a replacement process held in its own accepting drain: still `pending`. The new process reports the first drain's timestamps, not its own. |
| `before/started-send.json`, `before/started-send-status.json` | `session.send`, `session.send_status` | After the next restart durably starts the run: `active` with a `run_id`. The status reply also carries the session's `baseline`. |
| `after/*` | same six | The same three cases from the new runner. The two `pending` cases add `send_awaits` (`party: "runner"`, `reason: "runner_restart"`); the `started` case is unchanged apart from its ids. |

The `before` and `after` captures are different runs, so their opaque
`submission_id` and `run_id` values differ. What the test pins is the
classification, not the ids: `pending` without a run id replays the identical
send id until the runner names a run; `active` with a run id follows that run.

## Tests

`send_awaits_tests.rs` (declared in `src/summary/run.rs`) decodes every
body's `result` member with the reader's own type (`SendReply` for
`session.send`, `SendStatusReply` for `session.send_status` — the types
`SubcRunnerClient::send` and `send_status` return) and classifies each reply
with the send-wait loop's own `named_send_run`. It also checks every file
against `SHA256SUMS`. Synthetic data only: no live store or account is used.

## Re-recording

Never edit these files in place. If Model Runner ships a new sample set,
publish it as version 2 beside this one once another module pins its
checksums.
