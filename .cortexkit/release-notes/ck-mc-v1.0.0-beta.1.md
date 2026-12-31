**After 1.0.0-alpha9 comes 1.0.0-beta.1.** It's the same line of versions; only the name moves on.

## New

- **Your computers share their memories with only a few megabytes on your hub.** Until now the hub kept every version of every memory, and once it was full, it would have stopped taking changes. Now a change waits there for about two weeks at most, and one packed, encrypted file holds the full set. A new computer, or one that was off for months, reads that file and is up to date.

- **Search by meaning works on a computer without a graphics card.** The Local AI Engine 0.1.0-alpha.11 or later has a small model for the processor, which Magic Context then uses by itself. The first time takes long, hours for years of chats. Memories come first and then the newest chats, so today's work is findable after minutes. Until an older chat's turn has come, it's found by its words.

## Better

- **Your own edit wins on every computer,** also when an agent or a nightly task changed the same memory on another one without having seen yours.
- **An archived or corrected memory stays that way.** When two computers had saved the same fact, only one of the two was shown. Archiving, correcting or deleting it now takes the hidden one along. Until now that one came up in its place, with the old text.
- **What you delete for good also leaves the hub within about two weeks,** the last full set included.
- **Undoing "these two memories contradict each other" arrives on your other computers, too.**
- **Magic Context says what sharing is waiting for:** the hub, a computer with an older version, or a key.
- **One damaged memory no longer stops a computer's sharing.** A whole copy from another computer replaces it. `ck doctor --full` names such memories.
- **A chat's cache is no longer rewritten twice in a row.** After a clean-up, a size report from before it could arrive late, and in rare cases Magic Context cleaned up a second time because of it.
- **A chat gets its reminders and the time again after an undone update or a return from an archive.** Magic Context gave such a note a number that the chat had already seen, so it was refused.
- **A mistake in the API key for search no longer sends your texts without a key.** A key written in a form that Magic Context can't read was removed from the settings file at the next start. Now it stays there, the settings are reported as wrong, and nothing is sent to that address.

For your own OpenCode and Pi, which stay as they are until CortexKit's Setup offers them:

- **A small model of your own can write the summaries.** An answer that is right but in a simpler form counts now.
- **A failed summary is tried again,** after 15 minutes and then less and less often. Until now it could wait for ever when only one model was available. The side panel says so.
- **A project's own settings file counts there,** as with the old plugin: memory or Magic Context switched off, or a higher threshold. A chat that already exists follows with its next message.
- **A move that can't start yet leaves no chat behind.** It says why, and goes on where it stopped.

## The change-over

Your computers move their shared memories to the new form by themselves, two weeks after this version first ran on the computer that holds your hub. A new installation starts with it right away. You don't have to do anything, and your chats go on meanwhile.

**Please update all your computers in those two weeks.** One that still has an older version afterwards keeps its memories and works on its own. Once it's updated, it shares again, and nothing on it gets lost.

If you use only one computer, you won't notice any of this.

## Going back

Until a computer has changed over, you can go back to an older version as usual. After that, `ck upgrade --undo` refuses and says so, because an older version can't read the new form. The update itself takes well under a second.

This version needs CortexKit 0.25.68 or newer.
