# A person's own chat as a list, preview of 29 December 2026

For the offline move of Magic Context's old data. Written by hand: the forms are meant, the ids,
digests and numbers are made up. Recordings from the real handler replace it.

- **`personal.chat_list`** reads one chat from the store of the person's own app and writes
  nothing there. Third-Party Harnesses gives every message its `entry` and every part its number
  here, and `session.entries` answers the same ones after the switch.
- **`source`** is what `import.list_sources` answered: `harness`, `source.location` and the chat's
  `session`. Without `location` it's the app's usual place.
- **`tag_floor`** is the highest number that the old plugin gave in this chat. New numbers start
  above it, at the chat's first message.
- **`parts_from`** is the message where the newest summary ends. Before it a message has only
  `entry` and `mid`, and in Pi's lists `pi`, the kind of its row. From it on, itself included, it
  has what an installed import's list has: `source_mid`, `pi` (Pi only), `numbers`, `parts` and
  sometimes `source_parts`.
  A tool result of Pi is a message without parts and numbers of its own: its text belongs to the
  earlier call.
  `numbers_before` is the highest number given before it. Without `parts_from` every message has
  its parts.
- **Leave a chat's own `session` and `session_ref` as they come.** They never equal those of an
  imported copy, or of the same chat in another profile.
- **Pages:** `harness_move.list_page`, as for an installed import.

## Changed against posts #123 and #130

No page is refused because the chat changed. The list is a sealed file from the first page to the
last. To look again, ask for the chat with `known_version`: `unchanged`, or a new list. In the new
one, messages that are still there keep `entry` and numbers. After an undo, new messages go on
directly behind the last one that stayed, in the entries and numbers that became free, as in every
chat that CortexKit runs. A new list replaces the old one, whose pages are refused from then on
(`harness_move_list_gone`).

**The numbers of a chat that was never opened depend only on its messages and on `tag_floor`.** The
same floor gives the same numbers. With another floor (a second move, or the old plugin went on
meanwhile) the chat is numbered anew above it, because no model has seen the old numbers. Then take
the whole list again. `unchanged` comes only when the floor is the same, too.

## Giving the move up

`personal.chat_list_drop {"sessions": ["own-…", …]}`, at most 1,000 in one call, answers
`{"result": {"dropped": [...], "kept": [{"session": "own-…", "reason": "already_open"}]}}`. It
removes the lists and numbers of chats that were never opened. Nothing breaks if nobody calls it.

## At the chat's first request after the switch

Setup says `view_in_setup: true`, as for a new chat, as long as no view applies. If the app had
compacted the chat by itself behind your newest summary, Setup also has `host_compacted_through`.

`refusals.json` says for each refusal when it comes. `finished_summary` and `added` aren't here:
the lists of installed imports don't have them either.
