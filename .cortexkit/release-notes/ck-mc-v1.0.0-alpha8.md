## Better

- **What you delete also leaves Magic Context's own working chats.** Summaries and nightly tasks run in side chats of their own, which may hold parts of what they worked on. When you delete a chat, a project or a memory for good, these side chats are deleted right away and not only seven days later. A task that is running at that moment stops, and nothing it wrote from the deleted text is saved.
- **Your own edits win.** A nightly task or an agent that hadn't seen your change to a memory can no longer overwrite it, on any of your computers.
- **Used-up calls leave the prompt earlier.** Calls that only tidy up, or that a later one replaces, such as `ctx_reduce`, a to-do list or the same file read twice, now also go from the protected part near the end. The newest twenty messages stay as they are.
- **Other parts of CortexKit can free their memory again.** Magic Context closes a chat's connections after ten minutes without use. Until now each stayed open until the next restart.
- **Search names what you already see first.** When the best match stands in the chat's visible history, the answer starts with that, also when it finds nothing else.
- **The health report warns before the space for shared memories on your hub is full,** and it says when the hub refuses a change.
- **The daily backup is much smaller.** It uploads only the parts of the chats' database that have changed. The first backup after the update still uploads all of it once.

## Repaired

- **A damaged database of Magic Context no longer stops the installation of CortexKit.** Magic Context starts, says that its database is damaged, and leaves the file as it is. Every call is refused at once with that reason. `ck restore` then lists your backups and shows what each would change. The same goes for a database that a power cut left empty.
- **`ck doctor` names a damaged database of the old plugin,** so you learn why its old chats aren't offered. `ck doctor --full` also finds damage deeper in the file. And a database that you moved to another disk and linked is no longer called unreadable.
- **A tool call whose answer got lost no longer slows a chat down.** Magic Context read everything after that call again with each message.
- **A long Claude Code chat can switch programs again,** also when one of its replies had another name while it was being written. This needs Third-Party Harnesses 0.1.5.
- **Section signs stay in replies,** for example in "see §5 of the contract". This holds for new replies, once the program that runs the chat has it, too.
- **Undoing an edit of a memory brings everything back,** also that it had been checked and shared.
- **A picture stays in the prompt** when the model read the same file twice in one reply and only the first answer held the picture.
- **A reminder never comes twice after a restored backup** or after a change of program.
- **When a nightly task does nothing, the log says why,** for example that no model with a known price was available.

## Going back

An older version goes on with everything that was written since the update, and the update needs no copy of the database first. While you use 1.0.0-alpha7 again, deleting a chat for good waits: its data is removed once you update again.
