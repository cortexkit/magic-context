# Oh My Pi import samples v2

Compared with v1, the `omp` and `omp-parts` sealed move-list rows now include
`pi`, the source journal entry's type and, for message entries, its original
role. A `toolResult` also records whether the original `toolCallId` was a
nonempty string. The importer refuses results without one, so the recorded
result carries `has_tool_call_id: true`. `pi` follows `source_parts` when that
field is present and precedes `numbers` and `parts`.

Only the two Oh My Pi move-list cases were replaced. Their import replies and
page frames refer to the new sealed bytes. The OpenCode 2 `before` and `after`
captures, discovery samples, and unsealed import samples are unchanged.

The [move-list README](move-row-numbers-v1/README.md) describes the recorder.
Run `shasum -c SHA256SUMS` from this directory to verify the sample payloads and
READMEs.
