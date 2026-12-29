# Move lists of version 2

Each file contains the exact list that `harness_move.list_page` serves when a chat changes harnesses and its older messages stay in sealed files. The chats use test text, a one-pixel picture and made-up IDs and times.

| File | The chat moves |
|---|---|
| `opencode2-to-claude-code.json` | from OpenCode 2 to Claude Code |
| `claude-code-to-opencode2.json` | from Claude Code to OpenCode 2 |
| `opencode2-to-antigravity.json` | from OpenCode 2 to Antigravity |
| `claude-code-to-antigravity.json` | from Claude Code to Antigravity |

Every chat has two closed turns, then the same turn in the form its harness stores, then one more turn after the applied view's cut. The turn between shows:

- **Two texts in one message** (Claude Code stores them as one message, OpenCode 2 as two). At OpenCode 2 and Antigravity each text is a row of its own; the first one has the picture. Each row names its source entry and only its own part.
- **Two prompts in a row.** They stay two rows at every destination. Claude Code itself sends user messages in a row as one message, but the harness module tells them apart again, so nothing here depends on that.
- **A tool result with two pictures.** Every destination keeps them. At Antigravity each is an attachment of the call's part, named by its place among the result's pictures.
- **Results in a row of their own**: a row without parts that lists the entry the results came from with empty `parts`, also when a prompt follows right after them. OpenCode 2 stores results with their calls, so there the call's row lists both source entries.
- **A part without a counterpart**: signed reasoning on the way to Antigravity, and a system note that only OpenCode 2 has. The note's entry stands in the row before it.
- **A reply with two texts** at Antigravity: one text part, and both source texts have an empty `to`. Antigravity can't send two replies in a row, and an edit of one text must not change the other.

## The numbers

The destination numbers its rows in order, from the border's `tag_checkpoint` on. The chat's next new part starts above the highest of three numbers: the border's `tag_checkpoint`, `tag_floor` and the highest `tag` of any row. The provider computes the same number for the first view's `tag_checkpoint`, and the destination refuses a first view that names another one.

- **A message that was split keeps its numbers.** In `claude-code-to-opencode2.json` source entry 13 has two texts, numbers 13 and 14. They are in entries 13 and 14, still with the numbers 13 and 14. The rows end at 26 and `tag_floor` is 26, so the next new part gets 27.
- **After texts that were joined, the numbers are lower.** In `opencode2-to-antigravity.json` source entry 14 has two texts, numbers 19 and 20. They are one part in entry 15, number 19, and each row after it has a number one lower than at the source. The rows end at 25, but `tag_floor` is 26, so the next new part gets 27 here too. No later part gets 26, which the chat had already given to its newest message at the source.

## The harness's marker

At Claude Code and OpenCode 2 the harness's own compaction marker stands after the last row for which both hold: every row up to and including it lists only source entries that the source's view covers, and no call up to it has its result in a later row. A provider that cuts there needs no second marker. In all four files that row is the last one before the newest turn. When there is no such row, there is no marker, and a view that cuts at the border's own `mid` leaves everything in use. Antigravity's history holds no marker.

## Antigravity's message ids

Antigravity numbers its steps from 0 in every conversation. A chat can go there twice, and its ids have to stay unique, so each `mid` names the conversation as well: `step-<first 8 hex digits of the conversation id>-<N>`. The conversation of these files is `00000000-0000-0000-0000-000000000007`, so its rows are `step-00000000-0`, `step-00000000-1` and so on. A chat that began on Antigravity, or moved there with its whole history, has `step-<N>`.

## The rest

The model and its limits are the test's, the same in all four files. Every message has the time at which the source's runner recorded it, also at Claude Code, whose session file dates each message that isn't a reply by the request that first carried it.

`harness_move_lists_match_the_published_samples` checks the files. `SHA256SUMS` pins them. A change of the format or of a file gets a new folder. Compared with v2.5, only the destination message IDs in the move to Claude Code changed. When earlier messages stay in sealed files, each ID based on a content hash ends in `.m` and the journal’s UUID without hyphens. This keeps identical replies on separate visits to Claude Code distinct.
