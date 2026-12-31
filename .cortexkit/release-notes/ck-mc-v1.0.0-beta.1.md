**After 1.0.0-alpha9 comes 1.0.0-beta.1.** It's the same line of versions; only the name moves on.

## New

- **Your computers share their memories with only a few megabytes on your hub.** Until now the hub kept every version of every memory, and once it was full, it would have stopped taking changes. Now a change waits there for about two weeks at most, and one packed, encrypted file holds the full set. A new computer, or one that was off for months, reads that file and is up to date.

## Better

- **Your own edit wins on every computer,** also when an agent or a nightly task changed the same memory on another one without having seen yours.
- **An archived or corrected memory stays that way.** When two computers had saved the same fact, only one of the two was shown. Archiving, correcting or deleting it now takes the hidden one along. Until now that one came up in its place, with the old text.
- **What you delete for good also leaves the hub within about two weeks,** the last full set included.
- **Undoing "these two memories contradict each other" arrives on your other computers, too.**
- **Magic Context says what sharing is waiting for:** the hub, a computer with an older version, or a key.
- **One damaged memory no longer stops a computer's sharing.** A whole copy from another computer replaces it. `ck doctor --full` names such memories.

## The change-over

Your computers move their shared memories to the new form by themselves, two weeks after this version first ran on the computer that holds your hub. A new installation starts with it right away. You don't have to do anything, and your chats go on meanwhile.

**Please update all your computers in those two weeks.** One that still has an older version afterwards keeps its memories and works on its own. Once it's updated, it shares again, and nothing on it gets lost.

If you use only one computer, you won't notice any of this.

## Going back

Until a computer has changed over, you can go back to an older version as usual. After that, `ck upgrade --undo` refuses and says so, because an older version can't read the new form. The update itself takes well under a second.

This version needs CortexKit 0.25.68 or newer.
