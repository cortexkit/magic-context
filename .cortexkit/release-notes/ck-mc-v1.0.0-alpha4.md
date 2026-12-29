## Before you update

- Nothing to prepare. The stores keep their format, so you can go back to 1.0.0-alpha3 at any time.

## Better

- **Searching old messages, memories and notes answers sooner.** The module reads the word matches while the search by meaning still waits for its model. On our busiest computer, searches that took longer than half a second needed 1.7 seconds on average. By our calculation about a quarter of that goes away.
- **"Flush context" says what it does with corrected memories.** When you correct a memory, a running chat gets the new text with its next rebuild, or at once with Flush. Its preview now says how many memories changed. Before, it said "Queued drops: 0", as if nothing would happen.
- **"Flush context" also works in a chat that hasn't seen its project's memories and documents yet.** That happens in a small chat whose project got its first memory or document later.
- **A Fonso in a new project knows the memory categories before it saves the first memory.** Until now the line that names them came only with that first memory.
- **Alfonso can say in your language why a chat's summaries wait or pause.** Until now the reason was always an English sentence. The apps show it with their next versions.
- **`ck doctor --full` finds damage inside Magic Context's store files.** Until now only a file that couldn't be opened at all was noticed. The check needs Magic Context to be stopped; the page of the module says how.
- **When you bring back a backup, Magic Context takes it only from the computer that you confirmed.** If the files turn out to come from another one, it opens nothing and says so. The released versions of CortexKit can't bring back a whole computer yet; this prepares for it.

## Repaired

- **A chat from Claude Code can move to another program again when a program had renamed one of its messages.** The move stopped at its check with "stores message … at 89, but the transcript has … there". Magic Context now takes the message's right name when the messages around it prove that the place is right. It happened with word-for-word identical answers in one chat, under Third-Party Harnesses 0.1.1 and 0.1.2.
- **A chat with a failed answer in it can move to another program again.** When a model's answer had failed and the next message was sent after it, the program that keeps the chat can store both messages as one. The move then stopped at its check with `summary_covers_no_runner_entry`. Now a summary of such messages keeps its place beside the ones before it.
- **"Summarize history" and a move to another program no longer wait for a summary of nothing.** When the last messages of a chat held no words to summarize, for example an answer that only says "sent", Magic Context asked again after one, five and thirty minutes. A move stood still at "Summarizing its history" meanwhile. Now it goes on at once.
- **A chat that ends with a note can move to another program.** When a chat ended with a system note, or with an entry that shows nothing, and a summary already covered everything before it, the move was refused at its check. The chat stayed where it was, and the move worked only after its next message. The last real message now stays visible, whatever follows it.
- **A Fonso's memory or note is saved when the store is busy for a moment.** On a slow disk, a save could fail with "database is locked" after a quarter of a second. Now Magic Context tries again for up to three seconds, and other chats can read meanwhile.
