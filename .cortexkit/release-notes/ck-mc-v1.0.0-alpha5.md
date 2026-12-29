## Before you update

- This update changes the format of the stores, so `ck upgrade` copies them first. That needs as much free disk space as they take. From this version on, most later updates don't need such a copy: if you go back from one of them, the older version goes on with your newest memories and summaries.

## Better

- **A spending limit on a Fonso or a project also covers its summaries, its paid memory searches and its nightly work.** Until now these counted only against the limit for everything. It needs CortexKit 0.25.60 or later; with an older one it stays as it was.
- **Long chats open faster.** When you opened a chat with thousands of summaries in Alfonso, or when its agent went on after a pause, Magic Context first looked up the dates of all its summaries. That could take a second or more. It now looks up only what is shown.
- **One chat's long history no longer slows the others.** Rebuilding it could make every other chat wait for the database for up to a second.
- **Changing a chat's service priority makes the chat smaller, too.** The provider then reads the whole chat anew in any case, so everything that waits for removal goes in the same step, as it already does when you change the model. Right after long reasoning on a Claude model it waits, so that the reasoning isn't lost.
- **`ctx_search` finds what has left the context.** A message that was cleaned out of the chat is found again; until now the answer could be "already in your context". A search for a date finds a summary by the times of the messages it covers.
- **"Flush context" names summaries that wait,** and no longer promises to drop something when nothing is dropped. All commands now say "1 memory" and "1 note".
- **Memory packs may carry a `CHANGELOG.md`.** Older versions refuse such a pack and go on with the one they have.
- **A new chat can know its project's memories from the first word.** Magic Context is ready to give them, with the project's documents, to a chat's first request. The programs that run the chats use it in a coming version; until then they arrive after the first answer, as before.

## Repaired

- **A Fonso that changed its program without a summary first can move to another computer, come back, and be archived.** Until now Magic Context refused that.
- **Nothing is paid for twice after a restart.** That could happen with the summary of a chat without a project, and with a nightly task that had lost its place to your other computer.
- **A spending limit that refused a memory search holds for the whole search.** A second paid step could still go through when the Spending Tracker wasn't running.
- **A nightly task no longer runs a second time on a day when the clock was set back.**
- **The nightly review stops when your other computer takes over.** An answer that arrived after that could still change memories on both.
- **A restart loses nothing that an agent asked for.** What it marked for clean-up, or marked to keep, is saved before it gets its answer. A tool call that finished during the restart no longer looks unfinished.
- **Clean-up of repeated tool calls keeps the good result** when the repeat failed. A failed edit no longer pushes out a successful one.
- **Memories on two computers:** a correction you make by hand is protected from the nightly review on the other computer, too, also when both computers changed the memory at the same time. A permanent memory that you archive on one and restore on the other is permanent again. A private memory of a deleted Fonso that arrives late is deleted on both.
- **A memory that you delete for good leaves no text behind** in the record of earlier changes, also when it came from the older Magic Context plugin.
- **Importing a project from the plugin a second time works** after you edited one of its memories, and old memories without a status can be archived and merged.
- **Declining a suggested rewrite of a memory** no longer closes the suggested merges into it.
- **Searching inside a chat in the apps:** the next page goes on after the last hit even when other chats were written to in between.
