# A sealed reply's thinking in `session.entries`

What a compaction provider reads of a reply whose thinking stood beside it, before and after the
reply is sealed. The words of such thinking are never sent to a model, and they never leave as
anything but reasoning.

| File stem | The reply |
| --- | --- |
| `antigravity-in-use` | On Antigravity, whose agent stores the thinking outside the reply's parts. |
| `antigravity-sealed` | The same reply, sealed, read after the chat went on to OpenCode 2. |
| `switched-in-use` | A reply in OpenCode 2 whose thinking a change of harness left out. |
| `switched-sealed` | The same reply, sealed, read after the chat went on to Claude Code. |

Each stem has a `full` and a `compact` page with one entry.

- **In use**, the entry has no trace of the thinking.
- **Sealed**, the thinking is a part with `kind: "reasoning"`, without a tag number. It has no
  `seal` member, which means the seal `none`. In compact form its `text` is absent and its
  `text_bytes` stay.
- **The other parts** keep their tag numbers and their digests.
- **Part ids** of a sealed message are the positions of its blocks (`sealed_history.part_ids` in
  the llm-runner contract). The thinking stands first, so the parts after it have higher ids than
  before. A call's result is a block of its own but no part, so a number can be missing.
- **The entry's own digest** changes, because it covers the parts and their ids. The digest of a
  message with one text and no thinking stays the same when it is sealed.

Before a harness's own copy may be deleted, such a block needs a mark in the sealed file, so that
`session.entries` can leave it out.

The chats are made up and run on test harnesses inside the module's tests, not on the real
programs. Ids and times are generated, so re-recorded bytes need not match.

## Re-record on Linux

```sh
out=$(mktemp -d)
THALAMUS_RECORD_SEALED_ENTRIES="$out/samples" \
  cargo test --locked -p thalamus-harness-module --features test-support --lib \
    a_provider_reads_a_sealed_replys_thinking_only_as_reasoning
```

The output folder must not exist yet. Check the set with `sha256sum -c SHA256SUMS` from its
folder.
