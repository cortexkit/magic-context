# thalamus-import-opencode1-v1

Importing a chat from a store that only OpenCode 1 has opened. The bodies were recorded from
Thalamus's own handlers, with a made-up store and a stand-in for OpenCode 2's converter.

A request file holds `method` and `params`. A reply file holds what the caller gets: `result`
from a RESPONSE frame, or `error`, the body of an ERROR frame. `harness_move.list_page`
answers without `result`, as always.

What is new against `thalamus-import-converted-v3` is `import.prepare`'s answer
`state: "running"` with `retry_after_ms` and `progress`, the three refusals below, and
`import.discard` by `request_key`. All other members are the ones that exist already.

| Files | What they show |
|---|---|
| `list-sources.*` | A page of such a store. `writer_version` begins with `1.`, and `location` is the person's own `opencode.db`. The second chat has no title and is named after its first prompt. The third was written before OpenCode 1.0 and can't be imported. |
| `prepare.request.json` | The request for the first chat. The same request is made each time. |
| `prepare-running.reply.json` | Its first answer: the conversion runs, and all 4 messages are copied. |
| `prepare-ready.reply.json` | Its later answer: the finished preparation, as for every other chat. |
| `prepare-second.request.json` | The request for the second chat. |
| `prepare-second-waiting.reply.json` | It waits in line behind the first, so there is no `progress` yet. |
| `discard-running.*` | It is given up by its `request_key` while it still waits or runs. |
| `prepare-conversion-failed.reply.json` | The same request made again: OpenCode couldn't convert the chat. |
| `prepare-conversion-timed-out.reply.json` | And again: the conversion took longer than 15 minutes. |
| `prepare-not-enough-space.reply.json` | And again: the disk is too full. `detail` has `needed_bytes` and `available_bytes`. |
| `prepare-unsupported.*` | The third chat, refused as such chats are today. |
| `install.*`, `list-page.*` | The first chat's install, and the installed chat's own list. |

## How to ask

- No call has to stay open. The first one answers within a few seconds, and so does each
  repeat. Repeat the identical request after `retry_after_ms` until the answer has `prepared`
  or is a refusal.
- `progress` counts messages. It stands still while OpenCode converts.
- When nobody has asked for two minutes, the conversion stops. The next identical request
  starts it anew. A cancelled call or a closed route doesn't stop it.
- None of the three refusals is kept under the key: the same request can be made again.
- With no OpenCode 2 to convert with, `import.prepare` is refused with
  `harness_not_installed`, also if the computer has an OpenCode 1
  (`thalamus-harness-install-v1.5`).

## Verify or record

```sh
cargo test --locked -p thalamus-harness-module --features test-support --lib import_record_opencode1_samples_v1
(cd crates/thalamus-harness-module/test-vectors/thalamus-import-opencode1-v1 && sha256sum -c SHA256SUMS)
```

`THALAMUS_TEST_IMPORT_OPENCODE1_V1_DIR` names a new folder to record into. Don't write over
this set.
