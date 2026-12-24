# mc-context-states-calls-v1

`context.states` for a reply that made three tool calls at once.

- **Each call is one item, `kind: "tool"`, on the message that made it.**
- **`tokens` count the call's result, `call_tokens` what the model wrote to make
  the call.** A call that writes a file has its text in `call_tokens`. Together
  they are what the call takes up in the request, and what
  `stamped_parts[].size.tokens` counts.
- **`call_tokens` can be missing** on a tool item: from a version before this
  set, and for a chat that hasn't been used since Magic Context started. Then
  only `tokens` is known. Other kinds of items never have it.
- **After a drop it is `0`.** A small call can stay in the request as a stub,
  which isn't counted.
- **`part_ref.part_key`** is the id the runner gives the call's part. On Claude
  Code, Pi and Antigravity that's the call id, on Model Runner and OpenCode 2
  the place of the part in the message.
- **The messages that hold the results** have rows without items. An app that
  doesn't ask for them loses no tokens.
- The agent stamped the second call, so it is also in `stamped_parts`, with the
  same `part_ref`.

| File | The chat |
| --- | --- |
| [`states-calls-model-runner.json`](states-calls-model-runner.json) | On Model Runner: `"1"`, `"2"`, `"3"`, and each result in a message of its own. |
| [`states-calls-claude-code.json`](states-calls-claude-code.json) | On Claude Code: `toolu_…`, and all three results in one message. |

`SHA256SUMS` pins both answers. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::calls_samples_tests
```
