# Move lists of a chat of which nothing is closed yet

Two lists of version 2 as `harness_move.list_page` serves them, one JSON object with a newline at the end (compaction contract W5.9, rule 7). They add to the four lists of `thalamus-move-list-v2.2`, which stay valid. All of it is synthetic: test text, a one-pixel picture, made-up ids and times.

| File | The chat moves |
|---|---|
| `young-opencode2-to-claude-code.json` | from OpenCode 2 to Claude Code, inside this module |
| `young-broca-to-claude-code.json` | from another runner's package to Claude Code |

Both are the same chat of three turns. Each turn has a prompt, two model steps with a tool call each, and an answer. The second prompt has a picture. The applied view leaves out the results of the first two calls, and it has no cut, because nothing was summarized yet.

- There is no `sealed_through`. The first row is number 1, and every message of the source is named.
- `view` is the source's applied view, unchanged. Its two edits name the source's messages and parts; `source` in each row says what they became.
- `tag_floor` is the highest part number that the chat ever gave.
- `source_harness` and `source_session` are the source runner's own words, copied from the package's header (`source.harness`, `source.session`). In the second file they are `broca` and a name with a space, which stands for whatever that runner's routes carry.

Only the source's words, the new session's name, `now` and the ids of some rows differ between the two files.

`project.root` is a fixed path here; a real list names the agent's folder.

## Record again on Linux

```sh
mkdir -p "$PWD/target/young"
THALAMUS_YOUNG_LIST_DIR="$PWD/target/young" \
  cargo test --locked -p thalamus-harness-module --features test-support --lib \
  the_young_chats_lists_match_the_published_samples
```

Without the variable the test compares its lists with these files. Check the files with `sha256sum -c SHA256SUMS`. A change gets a new folder.
