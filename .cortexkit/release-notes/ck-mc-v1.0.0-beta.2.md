A Fonso's memory moves to another app in seconds, and a question finds texts in other languages.

## New

- **Search across languages:** a question in one language now finds texts in another, for example a German question about English memories. Magic Context ranks with a model for text in 20 languages when your Local AI Engine has it (`mmbert-reranker-base`, about 650 MB, needs a graphics card). Without it, hits in other languages keep the place they came in, because the smaller model knows only English and would push them down. That last part needs Local AI Engine 0.1.0-alpha.13.
- **Laptops on battery:** on a laptop without a usable graphics card, preparing chats older than a day for search by meaning waits until you plug in. New chats and memories don't wait, and old chats are still found by their words. The switch is in the settings of the Local AI Engine, "Pause background work on battery", and is on from the start. Needs Local AI Engine 0.1.0-alpha.13.

## Better

- **Switching a Fonso to another app** takes far less time in Magic Context's part, above all with a long history, and every later switch is just as fast.

## Repaired

- **Deleting memories and notes for good:** the text is now overwritten in Magic Context's database `mc.db` within seconds, on all your computers. Until now it could stay readable in unused parts of the file. In rare cases a copy can still stay there, and so can copies that an older version left; the next version clears both. Chats keep their own copy: a chat that has the text in its prompt keeps it until its next clean-up, and messages that contain it stay until you delete the chat.
- **Nightly work, documents:** a proposal for a project's documents no longer describes the same thing in two new sections. The fuller one stays.
- **Moving a Fonso to another computer:** a chat can move again after Backup and Restore had to repair its own database. Until now such a chat could be refused for good.
- **A summary that a full provider refuses:** it waits until an account is free, or takes the next model. Until now Magic Context could send it once more without need.
- **After a crash, when `mc.db` was deleted by hand but not its log:** Magic Context no longer builds a new database on top of the old log. It reports the damage, and `ck restore` asks before it replaces anything.

## Upgrading

This version needs CortexKit 0.25.68 or newer. The database takes one small step (128).

## Going back

`ck upgrade --undo` works as usual. If you put an older version on the new database by hand, it runs, with two limits: it may not find some old summaries by their words in a chat that has switched apps, and it refuses to archive a chat or move it to another computer. Nothing is lost.

## For your own OpenCode and Pi

These two stay as they are until CortexKit's Setup offers to connect them. Repaired for then: after moving, going back and moving again, search by words finds the summaries of chats that had changed in between.
