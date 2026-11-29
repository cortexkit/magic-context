# mc-app-read-samples-v24

The history head attributes printed stretch texts to the frozen baseline. v24
adds three examples, with every v23 JSON sample copied byte for byte:

- `head-stretches.json`: `context.head` lists `kind: "stretch"` items before
  the ordinary summary items in the baseline history. The delta history lists
  only ordinary summaries, whose items still have no `kind`.
- `head-section-stretches.json`: `context.head_section` returns the exact
  baseline history text, starting with the printed stretch.
- `token-breakdown-stretches.json`: `session_data.read` lists `item: "stretch"`
  after `user_profile` and before the trailing summary items. Stretch tokens
  attribute part of `history_summaries`; they are not a separate part.

A stretch item names which of the text's four forms is printed as `form`, 1
(longest) to 4. It is not called `level`: other history items already carry
`level` as a word (`global`, `workspace`, `project`), and a reader that types
that member as text would fail on a number.

Three more samples show parts the host stored but never sent to the model:

- `states-not-sent.json`: `context.states` shows the cut reply's never-run tool
  call and unused trailing text. `not_sent: true` is additive and absent on
  every other item. Each marked item has `tokens: 0`.
- `token-breakdown-not-sent.json`: `session_data.read` shows the same session.
  Compare `history_raw` (6 tokens, all from the completed reply) and
  `tool_calls_results` (0 tokens) with the per-item counts in `context.states`.
  The estimated total of 14 also includes 8 tokens from `user_messages`.
- `search-not-sent.json`: `context.search` returns the unused text with the
  line `(not sent to the model)` in front of it, inside the snippet. The search
  index writes that line before each part the model never received, so a
  message that holds both sent and unsent text is labelled part by part. A hit
  has no `not_sent` member.

`not_sent` is only ever present as `true`: an item that was sent has no such
member, never `false` and never `null`.

Regenerate from the workspace root:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v24 -- --exact
```

Use an output directory instead of `1` for a read-only checkout. Without the
variable the test checks every sample and the sorted, JSON-only `SHA256SUMS`.
See [v23](../mc-app-read-samples-v23/README.md) for the prior set.
