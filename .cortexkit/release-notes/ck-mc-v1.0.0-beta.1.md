Your computers now share their memories with only a few megabytes on your hub, and search by meaning works without a graphics card. After 1.0.0-alpha9 comes 1.0.0-beta.1; only the name moves on.

## New

- **Memories on all your computers:** sharing needs only a few megabytes on your hub. Until now the hub kept every version of every memory, and once it was full, it would have taken no more changes. A computer that was off for months, or a new one, gets the full set from one encrypted file. **If you use several computers, please update all of them within two weeks;** they change over by themselves, and your chats go on meanwhile.
- **Search by meaning without a graphics card:** Magic Context uses a small model for the processor by itself. Memories come first, then your newest chats, so today's work can be found after minutes. Years of chats take hours, and until then the older ones are found by their words. This needs Local AI Engine 0.1.0-alpha.11.

## Better

- **Memories:** your own edit wins on every computer, also when an agent or a nightly task changed the same memory elsewhere without having seen yours.
- **Memories:** what you delete for good also leaves the hub within about two weeks.
- **Settings, Magic Context:** the settings have clearer names and descriptions.
- **Health** says what sharing is waiting for: the hub, a computer with an older version, or a key. If a single memory is damaged, sharing goes on, and a whole copy from another computer replaces it.

## Repaired

- **Memories:** one that you archived or corrected stays that way. When two computers had saved the same fact, the hidden second one could come up in its place, with the old text.
- **Long chats:** after a clean-up, a chat's whole history could be sent at full price twice in a row. That happened rarely.
- **Chats** get their reminders and the time again after an update was undone, or after a Fonso came back from the archive.
- **Settings, Magic Context, the key for search:** a key in a form that can't be read stays in the file, and the settings are reported as wrong. Until now it was removed at the next start, and your texts could go to that address without a key.

## Upgrading

This version needs CortexKit 0.25.68 or newer. The update itself takes well under a second.

**The change-over of shared memories:** two weeks after this version first ran on the computer that holds your hub, your computers move to the new form by themselves. A new installation starts with it right away. A computer that still has an older version afterwards keeps its memories and works on its own. Once it's updated, it shares again, and nothing on it gets lost. If you use only one computer, you won't notice any of this.

`ck doctor --full` names memories that are damaged.

## Going back

Until a computer has changed over, you can go back to an older version as usual. After that, `ck upgrade --undo` refuses and says so, because an older version can't read the new form.

## For your own OpenCode and Pi

These two stay as they are until CortexKit's Setup offers to connect them. Then:

- **Magic Context in your own chats,** a new setting, decides what it does there: shorten long chats and add your memories, only add memories and documents, or nothing. If you had chosen "only memories" or "off" in the old plugin, that stays.
- **A small model of your own can write the summaries.** An answer that is right but in a simpler form counts.
- **A failed summary is tried again,** after 15 minutes and then less and less often, and the side panel says so.
- **A project's own settings file counts,** as with the old plugin. A chat that already exists follows with its next message.
- **A move that can't start yet leaves no chat behind.** It says why, and goes on where it stopped.
