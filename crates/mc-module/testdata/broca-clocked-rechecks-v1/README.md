# Account rechecks when both a date and a delay arrive

Synthetic replies. Nothing here should schedule a real retry. The Routing
receipt clock is fixed at **1784721600000 ms**. Use that time for relative
wait comparisons. The chat timestamps are independent of this clock.

`old` is Model Runner 0.4.294 (`875702c5`); `new` is the private timing
correction (tree `daabe844`). Both include the same test-only patch exposing
the existing classifier's receipt clock and recording the session replies.
The model and Routing are simulated. The classifier, session actor, error
writer and reads are real. This set supersedes `7b076c74` for numeric delays.
It does not test the future `pool_reset` display or change capacity codes.

Each case has one `routing.json` input. `direct-true` and `direct-false` are
direct `session.send` refusals with and without a fetched plan. The other
files are five replies for a separate send behind a running turn:
`session.send`, `session.send_status`, `run.status`, `run.result`, `session.head`.
The direct replies are error bodies, the other replies have a `result` wrapper.
An error receipt alone does not authorize an automatic resend. In this trial
the queued message never starts. The head still names the previous completed
turn, **not** the refusal's ID. Use `run.status` and `run.result` for its error.

| Case | Routing time from receipt | Routing delay | Expected new wait |
|---|---:|---:|---:|
| exhausted | 120 s | 180 s | 120 s |
| round-up | 119.001 s | 180 s | 120 s |
| reserve | 90 s | 150 s | 90 s |
| later | 120.001 s | 30 s | 121 s |
| hold | 90 s | 150 s | 90 s |
| capacity | 5 s | absent | 5 s and the original capacity deadline |
| delay | absent | 150 s | 150 s |
| unknown | absent | absent | absent |

The deadline wins even when it is later than the delay. The new quota
replies do not turn a routing recheck into a provider reset. The original
detail still contains the original delay; read the runner's retry field.

Verify `SHA256SUMS` from this folder. Report the reader revision and
which reply surfaces you exercised. A timing replay is not a live resend.
