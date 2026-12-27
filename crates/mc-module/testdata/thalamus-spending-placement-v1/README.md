# thalamus-spending-placement-v1

What readers see of a turn that ends because its spending check no longer fits: the limit was
checked for another sign-in, or for a lower cost than the request has now. Routing answers such a
request `account_unservable` with `reason: "spending_placement_changed"`. The turn ends for good,
and the sender starts the work again to have it checked anew.

The bodies are recorded from the runner on a stand-in host with a fixed clock and a stand-in
router. The model, the words and the ids are made up. The recorder pretty-prints the JSON.

Two cases:

- `first-question.*`: routing says so when the turn asks for an account.
- `after-a-pause.*`: the turn had waited at a spending limit, and routing says so when it goes on.

| File | What it is |
|---|---|
| `*.run-status.reply.json`, `*.run-result.reply.json` | `run.status` and `run.result`. `error.cause` is `spending_placement_changed`, beside `provider_code: "account_selection_final"`. `awaits` says that nobody has to act on this turn. |
| `*.session-head.reply.json` | `session.head`. `last_run_error` has the same `cause`. |
| `*.session-send_status.reply.json` | `session.send_status` of the message that started the turn. It was delivered and is finished. |
| `*.run-finished.frame.json` | The turn's end in `session.subscribe`. It has the state only. Read the cause from one of the others. |

`message` is a sentence for the person. Readers decide by `cause` and `provider_code`. A reader
that doesn't know the cause shows the turn as one that failed for good.

To compare the live bodies with these files and check the sums, from the repository root:

```sh
cargo test --locked -p thalamus-harness-runner the_published_samples_are_what_an_ended_spending_check_answers
(cd crates/thalamus-harness-module/test-vectors/thalamus-spending-placement-v1 && sha256sum -c SHA256SUMS)
```

To record a new set, name a new folder in `THALAMUS_SPENDING_PLACEMENT_SAMPLES` and run the same
test. Don't write over this set.
