# Sealed pairs v1.2

One chat of each harness (OpenCode 2, Pi, Claude Code, Antigravity), read twice: from the harness's
own store, and from a sealed file as after a move to another session. The chats are synthetic
fixtures. They run through the real producers of the runner, not through a live harness.

New since v1.1:

- **A closed row names its parts as Model Runner's own rows do.** `session.read` and
  `session.history` say `m7#0`: the message's number minus one, then the block's position. Every
  member of a row that names a part by its id has that form: the display parts, `host_parts`,
  `part_orders`, `part_digests` and media references; the edges of a host's frame are
  `m7#0#host_frame:head` and `m7#0#host_frame:tail`. `session.entries`, which the compaction
  provider reads, still says `0`. So does everything stored in the sealed files. A `part` that is
  a number, in `file_names`, `host_frames`, `notices` and `reasoning_summaries`, is the block's
  position and stays.
- **Closed rows follow the media mode that the read asks for**, as Model Runner's own rows do.
  Before, a picture was the stored block in every mode. `opencode2/session-read-media-modes.sealed.json`
  has the same four messages in each mode.
- **An Antigravity message that another module sent has its `notice` in `session.entries`**, as the
  other harnesses' messages have. The first recording of v1.1 was made without it.

The first call of each chat was dispatched: the runner recorded the module, the definition it ran
under, its start and its end, as its tool lane does. Both sides show its `schema_pin`, `started_at`
and `finished_at`, and the test requires that. `session.read` is asked for media references, so a
picture can be compared by its `sha256`.

Names such as `sealed_history.part_ids` are rules of the runner contract, in section 9.31 of
`CONTRACT.md` of the crate `cortexkit-role-llm-runner`.

Each harness folder has:

- `session-read.*.json`: `session.read` with `include_display_facts`, `include_rich_ui` and, where
  the harness has it, `include_reply_method`, and with `media: "media_refs"` and `tool_media: "refs"`.
  Antigravity's runner doesn't declare those two and refuses them, for its closed rows too. Both its
  sides are read inline: the harness's row has the bytes, the closed one a text in the picture's
  place that names its type, its size and the start of its `sha256`.
- `session-history-display.*.json`: `session.history` with `form: "display"`.
- `session-entries.*.json`: `session.entries` with `detail: "full"`.
- `session-read-media-modes.sealed.json`, only OpenCode 2: messages 1 to 4 once for each way to ask
  for media, as `[{request, answer}]`. Message 1 shows a picture and message 4 a tool result with
  one. The bytes of both come from `session.media_read` with the `sha256` of a reference.
- `part.json`: the part's reference, the runner contract's `SealedPart` (`sealed_history.part`).
- `sealed-files.json`: the sealed session folder, every file's path in the module's data folder with
  its bytes in base64. (The paths are too long for some systems' checkouts, so they aren't files
  here.) The folder of writer leases is left out: a reader takes no lease. Model Runner's storage
  library wrote it at revision `a2eae3e24`, the first one with the final stored form.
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
| Part ids, `part` of a notice or a display part, and the digests over them | A closed row's part has Model Runner's name, `m7#0`, for apps and its block's position for the compaction provider (`sealed_history.part_ids`). OpenCode 2 keeps a result inside its call, and sealed it is a block of its own, so the positions after it move. |
| `digest` and `part_digests` in `session.read`; `part` of a picture in its message | A closed row with a picture has these with `media_refs`, as Model Runner's own rows do. The harness's rows have the digests only with `blocks` and `descriptors`. |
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
