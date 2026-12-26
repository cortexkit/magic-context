# thalamus-refused-spend-limit-v1

What the sender of a message with `on_spend_limit: "refuse"` reads when a spending limit stops it
(llm-runner 0.10.83, §9.33). Without the member the run would wait at the limit and ask the
person. The bodies are recorded from the runner on a stand-in host with a fixed clock, a stand-in
router and a stand-in budget owner. The amounts, the model and the ids are made up. The recorder
pretty-prints the JSON.

| File | What it is |
|---|---|
| `before-the-start.send.reply.json` | `session.send` that the limit stops before its turn starts: `not_delivered` with the reason `spend_limit_reached`. The model never saw the words. |
| `before-the-start.run-status.reply.json` | `run.status` of its run. The error's `detail` carries the limit. |
| `before-the-start.head.reply.json` | `session.head` after it. |
| `during-the-turn.run-status.reply.json` | `run.status` of a run that the limit stops at a later step. What it finished stays in the chat. |
| `during-the-turn.send-status.reply.json` | `session.send_status` of that message. It was delivered, and keeps its receipt. |
| `another-value.refusal.json` | A value that isn't `wait` or `refuse`. |

A refusal is the body of an ERROR frame. No approval card is asked for in any of these cases. All
four harnesses answer alike.

To compare the live bodies with these files and check the sums, from the repository root:

```sh
cargo test --locked -p thalamus-harness-module --features test-support the_published_samples_are_what_a_refused_limit_answers
(cd crates/thalamus-harness-module/test-vectors/thalamus-refused-spend-limit-v1 && sha256sum -c SHA256SUMS)
```

To record a new set, name a new folder in `THALAMUS_REFUSED_SPEND_LIMIT_SAMPLES` and run the same
test. Don't write over this set.
