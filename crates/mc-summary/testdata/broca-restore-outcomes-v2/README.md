# What Model Runner answers after a restore, its undo, and a second restore

Recorded on 31 December from the served routes of `private/next-0304` (`d10857d3b`, runner contract 0.10.125). Everything is invented. Restore stays switched off
in public versions. It replaces `broca-restore-outcomes-v1-pretag`: the format and the cases are the same (read that README for them), new is `again/`.

- `once/outcomes.json`: `restore`, `undo`, `restore_destination_absent`, as in version 1.
- `again/outcomes.json`: `restore`, `undo`, then `restore_again`: the same backup placed a second time on the same computer, after the undo.

**Changed since version 1:** a message from somebody without a right to the chat no longer leaves an empty chat behind. `session.head`, `session.read` and
`session.history` of that name now answer `history_version: 0`, `incarnation: "unwritten"` instead of version 1 or `open_failed`.

**What to look at in `restore_again`:**

- `fresh_send`: a new message starts a turn whose id the first restore didn't use.
- `list_only`: a message that only the first restored copy had accepted, repeated after the second restore: `outcome_unknown`, nothing runs.
- `backup_waiter`, `backup_run`, `backup_call`: the same answers as after the first restore.
- `old_cursor`: a cursor from before: `cursor_expired`.
- `carried_receipt`: a chat that only this computer has: unchanged through all three steps.
