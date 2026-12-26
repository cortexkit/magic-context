# thalamus-import-opencode1-v4

Importing from a store that OpenCode 2 has converted and in which the person then went on with
OpenCode 1. The bodies were recorded from Thalamus's own handlers, with a made-up store and a
stand-in for OpenCode 2's converter. A request file holds `method` and `params`, and a reply file
holds `result`; `harness_move.list_page` answers without `result`, as always.

v1, v2 and v3 stay valid. They are about a store that only OpenCode 1 has opened.

## What is new

OpenCode 2 converts a store once and never looks at OpenCode 1's tables again. Until now the
import listed only what OpenCode 2 had converted. Now each chat is read from where its newest
state is. One member is new, in a chat's row of `import.list_sources`:

`"read_from": "opencode1"` says that OpenCode 2 has the chat, but that it is listed and imported
as OpenCode 1 has it, because OpenCode 1 has the newer state. Without it there is no such member,
also no `null`.

| Files | What they show |
|---|---|
| `list-sources.*` | Three chats. The first was never converted; its row is like one of a store that only OpenCode 1 has opened. The second was converted and went on in OpenCode 1; its row has `read_from`, and its times and its `message_count` are OpenCode 1's. The third hasn't changed since the conversion. |
| `not-converted-install.*`, `not-converted-list-page.*` | The first chat's install and the installed chat's whole list, with 4 messages. |
| `went-on-install.*`, `went-on-list-page.*` | The same for the second chat, with 6 messages: 4 from before the conversion and 2 from after it. |

`data_base64` of a list page holds the list. Its shape hasn't changed, and it doesn't say where
the chat was read from. `import.prepare` answers for both chats as in v1, also with
`state: "running"`.

## Good to know

- A chat that went on in both programs is listed once, with the state that has the newer last
  message. Nothing is mixed. `read_from` is there if that is OpenCode 1's state.
- `read_from` is also there if only the chat's title or another detail changed in OpenCode 1
  later, and if the chat ends with a message that OpenCode 2 leaves out when it converts, such
  as the summary of a compaction.
- If a chat has newer messages in OpenCode 2 and got a new title in OpenCode 1 after them, it is
  read from OpenCode 2. So a newer `time_updated` in OpenCode 1's `session` alone doesn't mean
  that the row has `read_from`.
- The native id is the same in both programs. A chat that was imported from one is refused
  `already_installed` from the other.

## Verify or record

```sh
cargo test --locked -p thalamus-harness-module --features test-support --lib import_record_opencode1_samples_v4
(cd crates/thalamus-harness-module/test-vectors/thalamus-import-opencode1-v4 && sha256sum -c SHA256SUMS)
```

`THALAMUS_TEST_IMPORT_OPENCODE1_V4_DIR` names a new folder to record into. Don't write over
this set.
