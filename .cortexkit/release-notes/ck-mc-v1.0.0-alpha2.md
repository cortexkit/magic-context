## Before you update

- **Several computers that share memories:** update them on the same day. This version sends long memories that were stuck until now. A computer with the version before can stop reading shared memories until it's updated, too. Nothing is lost.
- **Moving a Fonso between computers:** update both first. A computer with the version before refuses a chat that comes from this one.
- **The first nights can use more of your plan.** Nightly tasks finish work that was stuck: one unusable answer no longer ends the whole night.
- **An agent that works for a whole workspace** now finds its own memories by meaning. For that, their texts go to the embedding service that you chose, like all other memories. With a local model they stay on your computer.
- **The summaries of your chats get a search index.** Words start about a minute after the update and take a few minutes in a very large store. For search by meaning, each summary is sent once to the embedding service that you chose; in large projects that takes some hours in the background.

## New

- **A Fonso finds old conversations by their summaries, too.** `ctx_search` used to look only at what was said. Now a search for the topic also works when nobody used that word at the time (#992).
- **What a removed project left can be seen.** Its memories and notes stay on your computer, and the apps can list them.
- **A deleted chat that came from Magic Context 0.49 can be brought along again.** With Third-Party Harnesses 0.1.1, chats that went on in OpenCode 1 after its conversion come in whole.

## Better

- **A question that a Fonso asked you stays in its context together with your answer** until it's done with it. The automatic clean-up could remove both.
- **A spending limit holds back only what it covers.** Summaries and nightly tasks that hit a limit use another model that you allow, or wait until the limit has room. They no longer ask you in the night. The program that runs your chat has to know this, too: Third-Party Harnesses and Model Runner each learn it with one of their next versions. Until then a limit still asks you.
- **Exact reasons instead of one English sentence.** When something in the Context pane, in Memories or in a search isn't there, the module now says why. The apps show it in your language from their next version on.
- **Search and clean-up are faster in long chats and large projects,** and the module writes much less to the disk.
- **The nightly review no longer holds up chats.** While it read a large project, answers of other chats could wait for seconds.
- **After a restart or a crash more goes on by itself:** a wrap-up that waited, a summary whose answer was already there, a nightly task that was cut off, and one faulty chat no longer stops the others.

## Fixed

- **A Fonso stayed on "Moving to …" for good** when the computer or the CortexKit service restarted while its summary before the move waited for another try. Now the move goes on by itself.
- **Memories**
  - The nightly review looked again at memories that nobody had changed: a new importance or a checked date counted as a change. Now only a changed text does.
  - A "no" to a suggestion counts on all your computers.
  - What you revert in a chat no longer becomes a memory afterwards.
  - A memory that had ended and is saved again shows up again. Undo also brings back the category and the safety mark.
  - One text that the embedding service refuses no longer stops the others.
  - After a move to another computer, a Fonso can't change a wrong memory or note through an old number.
- **Summaries**
  - A summary was thrown away when the model wrote one character too many or too few around its answer (#1221).
  - Summaries go on after a revert whose clean-up had failed, and a summary that can't be stored no longer blocks the ones after it.
  - A chat keeps what was already cleaned up when its saved state can't be read.
- **Spending and settings**
  - A spending limit for all projects also holds while Spending Tracker is starting.
  - A setting that you switch off for all projects is off everywhere at once.
  - A project keeps its last good settings while its file can't be read.
- **Deleting and removing**
  - A deleted chat is also deleted from Backup and Restore, and a chat that was imported twice and deleted twice stays deleted.
  - A project that you removed stays removed on a computer that joins later.
  - Old prompts and answers of summaries are overwritten in the file when they're no longer needed.
- **Notes:** a note can be edited while its chat is being moved, and nothing is lost.
- **Nightly tasks that read your code** were refused together with Agent Foundational Toolkit 0.75, each night. They run again, with that version, too.
- **Import from Magic Context 0.49:** after a project's import you see the same number of memories and notes that you chose. Until now archived ones were counted, too.
