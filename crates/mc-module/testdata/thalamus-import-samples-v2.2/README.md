# Thalamus import wire samples v2.2

Run `sha256sum -c SHA256SUMS` from this directory. The five OpenCode 2 files at
the top level are byte-identical to the v2.1 recorder on the base commit.
The companion files under `pi/` were recorded from the import writer and list
page handler. `pi/pi-source-lines.jsonl` contains the exact fixture journal
lines, without the session header. These are synthetic messages, paths and IDs.

| Pi message | Stored content | Kept text by content position → text ordinal |
| --- | --- | --- |
| `sample-user` | Plain string | `0 → 0` |
| `sample-answer` | Thinking, text, text | `1 → 0`, `2 → 1` |
| `sample-image` | Image, text | `1 → 0` |
| `sample-gap` | Thinking, text, empty text, text | `1 → 0`, `3 → 2` |

The empty text at content position `2` of `sample-gap` is left out of the list.
It still consumes text ordinal `1`, so the last text retains ordinal `2`.
Thinking and image parts have no text ordinal. The branch summary and custom
message are present in the list, but their text was not tagged by Pi 0.49 and
has no `text_ordinal` member.
