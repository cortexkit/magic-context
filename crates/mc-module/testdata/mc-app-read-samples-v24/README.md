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

Regenerate from the workspace root:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v24 -- --exact
```

Use an output directory instead of `1` for a read-only checkout. Without the
variable the test checks every sample and the sorted, JSON-only `SHA256SUMS`.
See [v23](../mc-app-read-samples-v23/README.md) for the prior set.
