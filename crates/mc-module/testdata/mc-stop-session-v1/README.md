# Magic Context session-wide stop wire samples

These are JSON bodies for `tool-provider/v1` `stop-session/v1`. Send the
request on a Magic Context tool route bound to the chat. The daemon attests
the runner's identity, and the bind supplies the harness and session. The
body only supplies an idempotency key. The samples have no daemon frame headers.

| Request | Reply or terminal refusal | Route or work |
| --- | --- | --- |
| `request.json` | `reply-empty.json` | No work in flight |
| `request.json` | `reply-stopped.json` | The runner accepts all three cancels |
| `request.json` | `reply-finished.json` | The runs ended before cancellation |
| `request.json` | `reply-refused.json` | The runner refuses cancellation |
| `request.json` | `reply-unconfirmed.json` | No confirmation within five seconds |
| `request.json` | `reply-pending.json` | A send has not named its run within the budget |
| `request.json` | `reply-summary-without-id.json` | A summary stops during preparation or the runner withdraws its queued send; no run ID was assigned |
| `request.json` | `reply-between-runs.json` | A memory stage stops between model runs, so there is no run ID |
| `request.json` | `reply-omitted.json` | One more stage stopped than the reply could list |
| `request.json` | `refusal-route.json` | The route has no session bind |
| `request-unknown-argument.json` | `refusal-unknown-argument.json` | An argument tries to address another session |
| `request-call-key.json` | `refusal-call-key.json` | A control request tries to supply a tool call key |
| `request-invalid-request-id.json` | `refusal-request-id.json` | The request identifier is empty |
| `request-non-object.json` | `refusal-arguments.json` | Arguments are not an object |

`SHA256SUMS` pins the files. The Rust `transport::stop_session_tests`
tests exercise the same dispatch used by the module and check the sample
bodies and their digests.
