# Sealed pairs v1

This copy of Thalamus's set holds the `session.entries` answers only. `SHA256SUMS` has their lines of
the original list.

One chat of each harness (OpenCode 2, Pi, Claude Code, Antigravity), read twice: from the harness's
own store, and from a sealed file as after a move to another session. The chats are synthetic
fixtures. They run through the real producers of the runner, not through a live harness.

Names such as `sealed_history.part_ids` are rules of the runner contract, in section 9.31 of
`CONTRACT.md` of the crate `cortexkit-role-llm-runner`.

Each harness folder has:

- `session-read.*.json`: `session.read` with `include_display_facts`, `include_rich_ui` and, where
  the harness has it, `include_reply_method`.
- `session-history-display.*.json`: `session.history` with `form: "display"`.
- `session-entries.*.json`: `session.entries` with `detail: "full"`.
- `part.json`: the part's reference, the runner contract's `SealedPart` (`sealed_history.part`).
- `thalamus-harness/closed-history/`: the sealed session folder. `thalamus-harness` stands for the
  module's data folder. The folder of writer leases is left out: a reader takes no lease.
  Model Runner's storage library wrote it at revision `a2eae3e24`, the first one with the final
  stored form.
- `test-key.json`: the key that the folder is locked with. **It is a fixed test key, published on
  purpose. It protects nothing and must never be used for a real chat.**

`.harness.json` is the answer from the harness's store, `.sealed.json` the one from the sealed file,
asked with `include_sealed: true` where the operation has it. Both cover the same closed messages.
The chat has one more message, which stays in use and isn't part of the samples; `head.newest` in
`session.entries` names it.

## What differs

`differences.json` lists every path that differs, with the harnesses where it does. The test that
records the set compares it, so nothing differs that isn't listed there.

| Difference | Why |
| --- | --- |
| `row_shape`, `message`, `role` in `session.read`; `role` in the display row | Closed rows have Model Runner's message schema (`sealed_history.row_shape`). A message that only holds results has the role `tool` there. |
| Part ids, `part` of a notice or a display part, and the digests over them | A sealed part's id is its block's position (`sealed_history.part_ids`). OpenCode 2 keeps a result inside its call, and sealed it is a block of its own, so the positions after it move. |
| `call_carrier` | Every call of a closed row names it (`sealed_history.call_carrier`). |
| `file_names` | `sealed_history.file_names`. |
| `provider_executed` in `tool_times` | `sealed_history.provider_executed`. |
| `tool_times` of Claude Code, only sealed | The items carry the calls' keys and carriers. The harness's own row leaves the list out when it has no time to tell. |
| `time`, only from the harness | The harness's own spelling of `created_at` and `completed_at`, which both rows have where they are known. |
| `written_at` of Claude Code | Its stored message has no time. The harness's row says when the runner took the message in, the sealed one has the time of Claude Code's journal. |
| `transport`; `width` and `height` of an image; `media.part` and `mime` beside a display file | The sealed file holds the bytes itself, and the size is read from them. A medium is named by its `sha256`, and `media.mime` has its type. |
| `status` of a call that nobody answered: `running`, sealed `error` | A closed message is over, so its call will never get a result. |
| `output`, `output_bytes` and `tokens` of such a call in Pi | Pi makes up the text "No result provided" for the model and stores it nowhere, so it is no result to keep. |
| `output_refs` in OpenCode 2's display rows | Reference sets belong to one session (section 9.13 of the same contract), so a moved chat has none for its older messages. |
| `newer` in the display page | The cursor is opaque. |
| `delivered[].send_id` and `delivered[].forms` in `session.entries` | See below. |

### Messages delivered with a closed result

A message that another module sent, and that reached the model together with a tool result, keeps
only its `sender` and `text` in a sealed `session.entries`.
`send_id`, `forms` and `template` are left out, because they decide how a model request renders
it, and a closed message is in no request. In OpenCode 2, message 2:

```text
harness: {"sender": "fixture-module", "text": "A riding notice", "send_id": "fixture-ride", "forms": ["tool_result"]}
sealed:  {"sender": "fixture-module", "text": "A riding notice"}
```

`session.read` keeps what a reader needs to show it: the notice beside the message has `send_id`,
`sender`, `text` and `delivered_as`.

## Checking and recording

`SHA256SUMS` covers every other file. The set never changes in place; a new recording is a new
version beside it. The keys and names inside a sealed folder are random, so a new recording has other
bytes there. The tests that check the set also record it:

```text
THALAMUS_SEALED_SAMPLE_DIR=<folder> cargo test -p thalamus-harness-runner --lib closed::tests::samples
```
