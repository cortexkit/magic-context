# The thinking beside a reply, and `session.entries`

What a compaction provider reads of a reply whose thinking stood beside it, before and after the
reply is sealed: the same. The thinking was never in the message that a model gets, so the
provider doesn't get it either. `session.read` goes on showing it to a person.

| File stem | The reply |
| --- | --- |
| `antigravity-in-use` | On Antigravity, whose agent stores the thinking outside the reply's parts. |
| `antigravity-sealed` | The same reply, sealed, read after the chat went on to OpenCode 2. |
| `switched-in-use` | A reply in OpenCode 2 whose thinking a change of harness left out. |
| `switched-sealed` | The same reply, sealed, read after the chat went on to Claude Code. |

Each stem has a `full` and a `compact` page with one entry.

- **In use and sealed**, the entry has no trace of the thinking.
- **The parts** keep their tag numbers, contents and digests.
- **Part ids** of a sealed message are the positions of its blocks (`sealed_history.part_ids` in
  the llm-runner contract). The thinking stands first there, so the ids of the other parts are
  higher than before. A call's result is a block of its own but no part, so a number can be
  missing.
- **The entry's own digest** changes with the ids. The digest of a message with one text and no
  thinking stays the same when it is sealed.

This replaces `sealed-reasoning-entries-v1`, where the sealed entry had the thinking as a reasoning
part, because the sealed file couldn't say yet that it was never in the message. No released
version sealed such a message.

The chats are made up and run on test harnesses inside the module's tests, not on the real
programs. Ids and times are generated, so re-recorded bytes need not match.

## Re-record on Linux

```sh
out=$(mktemp -d)
THALAMUS_RECORD_SEALED_ENTRIES="$out/samples" \
  cargo test --locked -p thalamus-harness-module --features test-support --lib \
    a_provider_never_reads_the_thinking_beside_a_reply
```

The output folder must not exist yet. Check the set with `sha256sum -c SHA256SUMS` from its
folder.
