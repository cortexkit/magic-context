# What Model Runner answers after a restore and after its undo

Recorded from the served routes of Model Runner `private/next-0303` (`a499dc35e`, runner contract 0.10.119). Everything is invented.
Restore stays switched off in public versions; the commit gets a tag with 0.4.303.

`outcomes.json` is `{<step>: {<chat>: [{case, caller, method, params, frame, body}]}}`. `body` is the reply frame's text, byte for byte;
`frame` is `response` or `error`. `caller` is the chat's owner or `stranger`, somebody without a right to it.

Steps:
- `restore`: a backup placed on a computer that didn't have these chats, after the first start.
- `undo`: the same computer after the undo and its first start. The restored chats are gone again.
- `restore_destination_absent`: chats whose switch to another program was open when the backup was made.

What to look at:

| case | after the restore | after the undo |
|---|---|---|
| `shared_receipt`: a message whose turn had ended in the backup | its receipt, as before | |
| `backup_waiter`: a message that was still waiting in the backup | `{"state":"finished","delivered":{"as":"unknown"}}` on both status calls: it may have run afterwards | `outcome_unknown` |
| `backup_run`: a turn that was running | `interrupted`, reason `restored_from_backup` | |
| `list_only`: a repeat of a message that only the restored chat had accepted | | `outcome_unknown`, permanent; nothing runs |
| `source_only`, `sender_unused`: a send id nobody used here | `unknown_send` | `unknown_send` |
| `fresh_send`: a new message | starts a turn with a new id | |
| `carried_receipt`: a chat of this computer that the backup doesn't have | unchanged | unchanged |
| `old_cursor`: a subscribe cursor from before | `cursor_expired` | `unknown_session` |
| `leave_switch`, `left_fence`, `frozen_send`: a chat in the middle of a change of program | `session_left`, `session_moving` | |

Not in here: a second restore, and a backup of this same computer whose chats are still here. Both come with the next part.
