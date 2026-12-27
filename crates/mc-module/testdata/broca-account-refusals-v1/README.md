# Account selection refusals without an account wait

`old/` is public Model Runner 0.4.290 (`b4980f39c`); `new/` is a private trial on
`e8eca6968`. No switch is on. These files compare the refusal codes, not the new
account wait, the proposed causes or the separate change to the queued receipt.

Each case uses two synthetic chats. `session.send` is the error body for the first
chat's direct send. In the other chat a queued send first returned `pending`.
`session.send_status` and `run.status` are its final reads, each wrapped in `result`.
These are real actor and serialization results with injected routing outcomes and a
test clock, not transport captures. The stored records confirm no run started, no
message was delivered and the queued send has exactly one failed retraction.

| Case | Old code | New code |
| --- | --- | --- |
| `silent`: no connection to Routing | `routing_unavailable` | `account_selection_refused` |
| `timeout`: no answer in 1.5 seconds | `routing_unavailable` | `account_selection_refused` |
| `busy`: Routing answered `no_route` because all slots were taken | `account_selection_refused` | `concurrency_full` |

Check `session.send.detail.class` and `run.status.result.error.class`: both are
`transient`. Only `busy` has a five-second retry and a reset time. Both silence
cases carry `detail.routing_code: account_selection_unavailable` in the new direct
reply. Do not infer the origin of a refusal from that value alone.

The queued receipt in both sets still says `finished`, `reason: error`, with a
`run_id` and no `delivered`. A receipt of that shape alone does **not** prove that
the message was never delivered. Use these samples to check how the reader handles
the two code changes, not to decide that all errored sends are safe to retry.
