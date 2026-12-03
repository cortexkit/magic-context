# Harness move rehearsal data

`synthetic-move-list.json` is a synthetic rehearsal input, not a production
conversation. It includes a tool call and its added result, an OpenCode-only
row with no destination entry, and two occurrences of identical assistant text.
The destination ids are SHA-256 hashes of the corresponding canonical Claude
Code messages. The second identical answer is the newest entry and has the `.1`
suffix; the numbering checkpoint is 42.

`move-list.json` and `apps/` are captured from the pinned-host test over synthetic
data. `move-list.json` includes the destination Setup and can be passed intact to
Magic Context. `wire/` records the pinned-host requests and replies along with
refusal bodies from the focused unit tests.

The final pinned-host capture had two `merged_into` rows. The native first
Claude request was 2,841 bytes with five API messages: the marker, the retained
assistant answer and new prompt, plus Claude's effort and environment frames.
Removing both synthetic request records left the request byte-identical apart
from `metadata.device_id`. With the waiting view applied, the first managed
request was 1,639 bytes and still showed part number 20 on the retained answer.

## Claude Code 2.1.332 effort frame

In a loopback probe with a synthetic compacted session, the native request
carried the same empty `system` message with `output_config.effort: "medium"`
immediately after the standalone marker on all four resumes. Claude Code
appended a fresh request record (`base: null`, `keep: 0`) each time, but only
wrote a new effort blob for each newly observed setting:

| Resume | Requested effort | Effort frame in the request | New effort blob | Journal tail hashes |
| --- | --- | --- | --- | ---: |
| 1 | medium | medium | medium | 5 |
| 2 | medium | medium | none | 8 |
| 3 | high | medium | high | 11 |
| 4 | high | medium | none | 14 |

Both the tool-less run and the MCP-enabled run in the separate framing probe
put the empty effort frame before the retained assistant answer. The pinned
fixture in the runner contains the first tool-less run's five journal hashes.
