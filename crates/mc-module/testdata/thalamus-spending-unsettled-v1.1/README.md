# Waiting for earlier spending to be added up

`llm-runner/v1` §9.38 describes how work waits if the Spending Tracker hasn't
finished adding up earlier charges. These Thalamus reader bodies come from the
shared test runner with both spending-wait switches on and a routing stand-in.
No real account, approval, provider, or installation is used. Sample times
describe the test clock, not live permissions.

- `paused` is an existing run. Its status, head, and live `run_paused` frame name
  `spending_unsettled`, not a limit. The wait has a deadline even after a
  completed model step. `bounded` shows the same wait on a run that requested
  `on_spend_limit: "refuse"`.
- `queued` is a send whose preflight is waiting. Its `send_awaits` has the same
  reason and 30-second bound. When this wait expires before the prompt is handed
  over, the send is `not_delivered` and its run ends with a transient error
  (`undelivered`).
- `started` keeps one finished step and the send's ordinary turn receipt.
  `unstarted` run status and result show the zero-step case where the prompt had
  already been handed over; the `unstarted.session-send-status.reply` instead
  shows a send that was never handed over.
- `side-question.refusal.json` shows the same retryable refusal when a caller's
  own deadline ends first.

The waits, the endings, the undelivered send and the side question name the cause
`spending_unsettled`.

The routing refusal's opaque `choice` binds a retry to the same account, model,
and price. It is present on the repeated routing question, not in any of these
reader bodies. The test verifies the bodies and their hashes. To record them to
a scratch directory:

```sh
THALAMUS_SPENDING_UNSETTLED_SAMPLES=/path/to/scratch cargo test --locked \
  -p thalamus-harness-runner spending_unsettled_published_wire_samples_keep_choice_private --lib
```
