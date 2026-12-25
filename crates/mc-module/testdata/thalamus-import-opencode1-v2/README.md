# thalamus-import-opencode1-v2

Importing a chat from a store that only OpenCode 1 has opened, as in
`thalamus-import-opencode1-v1`, for a chat in which Magic Context's plugin for OpenCode 1 had
set its marker. Requests, replies and refusals have the same shape as in v1, and v1 stays
valid. The bodies were recorded from Thalamus's own handlers, with a made-up store and a
stand-in for OpenCode 2's converter.

## What differs from v1

The plugin put its marker, a part of type `compaction`, on one of the person's own messages,
beside the text. OpenCode 2 takes such a message for a compaction when it converts the store:
it keeps the message's id and the plugin's summary, "[Compacted by magic-context …", and drops
the person's words. Until now the import did the same, so one message of the person was missing
in each such chat.

Now that message comes along as the person's message, with its own id, its text, its files and
its place in the chat. In this set it is `msg_ses_0a11b22c3ffeExample000001_000001_a`, the
second prompt of the first chat. The chat is otherwise the one of v1, so that the two sets can
be compared:

| File | What it shows |
|---|---|
| `list-page.reply.json`, `install.reply.json` | The same as in v1, to the byte: the marked prompt is the third of four messages, with a number like every other. Before the change the list had three. |
| `list-sources.reply.json` | `message_count` is 5, in v1 it is 4. For a store that only OpenCode 1 has opened, it counts every message in the store, so also the plugin's own answer that holds the summary. That one doesn't come along. |
| `prepare-running.reply.json` | 5 messages are copied, in v1 it is 4, for the same reason. |

All other files are as in v1, whose README says what each one is and how to ask.

## Good to know

- The store at `location` isn't changed. In a store that OpenCode 2 has already converted, the
  row in `session_message` still says `compaction`; the import gives it the type `user` when it
  reads it. The id is the same. The list of chats counts it as one of the person's messages.
- Only a compaction whose summary begins with `[Compacted by magic-context` is treated so. A
  summary that OpenCode wrote itself stays a compaction, and as always has no entry in the list.
- The words come from OpenCode 1's own tables `message` and `part`. Where these have nothing of
  the person's for the message, the row stays a compaction. That is also so if it holds nothing
  but an agent's name, or nothing but text that OpenCode had added.
- Text that OpenCode 1 had added to the person's (for example the contents of a file named with
  `@`) stays out for this one message. For other messages OpenCode 2 writes a second message
  with such text. Here it would have an id that stands nowhere in the person's store.
- A chat can have several marked messages. Each comes back.

## Verify or record

```sh
cargo test --locked -p thalamus-harness-module --features test-support --lib import_record_opencode1_samples_v2
(cd crates/thalamus-harness-module/test-vectors/thalamus-import-opencode1-v2 && sha256sum -c SHA256SUMS)
```

`THALAMUS_TEST_IMPORT_OPENCODE1_V2_DIR` names a new folder to record into. Don't write over
this set.
