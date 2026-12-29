## Better

- **Search finds more of what is there.** A whole question is understood as one, also with a slash or a semicolon in it. A summary shows the passage that answers, not its title twice. A hit that already stands in the Fonso's visible history is named instead of silently dropped, and one short stretch of a chat can't fill the list any more.
- **Old tool results are cleaned up in one go.** A result stays until it has been through one clean-up under pressure. The next one takes everything older, small results too. A subagent whose clean-up frees too little is asked what it still needs.
- **"Flush context" says only what it does:** no rows of zeros, summarized messages apart from cleaned-up ones, and a changed memory is named also when new summaries wait.
- **Magic Context runs on Intel Macs** with macOS 15 or later. There it searches by words. Search by meaning needs an embedding service of your own, because the Local AI Engine has no version for them.
- **New setting `project_docs.enabled`:** switched off, ARCHITECTURE.md and STRUCTURE.md stay out of the prompt.
- **Going back to 1.0.0-alpha6 loses nothing.** The older version goes on with everything that was written since the update, and the update needs no copy of the database first.
- **What a removed project left behind can be deleted** with one command, after one question.
- **Six texts on the settings page** say what a setting does.

## Repaired

- **Nightly work goes on after a restart without anybody opening a chat.** Until now, a project waited after a restart until one of its chats was opened.
- **Magic Context learns about you from your chats again.** Every summary had told the model to report nothing about you, although the nightly review that reads it was running. It asks now while that review has a schedule and nightly work is on. With either of them off, summaries note nothing about you.
- **What you switched off in the old plugin stays off** while it is installed. And two nightly tasks that you had switched off no longer come back when your settings are taken over.
- **Chats from Pi can be brought over.** The import refused every chat that the old plugin had indexed for its search in Pi, because it had stored the message numbers in another form there. If a Pi chat was refused before, try it again.
- **A damaged database of the old plugin no longer stops the installation of CortexKit.** Magic Context starts without it, leaves the file as it is, and names it in its health report.
- **After a move, search finds a chat's newer messages,** even when an older stored part can't be read any more. The answer says when something couldn't be searched.
- **After a move, or with a new search model,** the search by meaning is rebuilt in one go for the projects that are open. This holds for the Local AI Engine; with a service on the internet it goes on in steps.
- **After an update of CortexKit's vault,** the first read of a key no longer fails.
