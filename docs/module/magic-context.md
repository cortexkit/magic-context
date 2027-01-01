# Context and Memory Manager

Your agents can work with you in one chat for days or months without it filling up, and they remember your project the next time and on your other computers. The Context and Memory Manager does this by itself, in the background, for every chat in CortexKit. Its short name is Magic Context.

A model can read only so much at once: its context window. Magic Context keeps each chat inside that window, keeps what was said before within reach, and does it in a way that costs as little as possible.

## What it does

**It keeps a chat inside its window.** A chat that runs for days produces far more text than a model can read at once. Magic Context decides what the model sees on each request:

- The agent marks tool output and messages it no longer needs. Marked items leave the prompt at the next moment the prompt is being rebuilt anyway.
- A background model summarizes older history into short summaries, each covering one stretch of work. Old summaries are themselves condensed as they age, so months of work stay readable in a few thousand tokens.
- At the first clean-up when the chat gets too full, it marks the tool results already in the chat. Once the chat has shrunk and filled up again, the next clean-up clears the marked results together, even small ones. It leaves recent and protected results alone. Near the limit, it can also clear more tool output and reasoning, and it refuses a request that is proven not to fit instead of sending it.

Nothing is lost by any of this. The original text of a dropped or summarized message can be brought back by the agent at any time.

**It protects the prompt cache.** The prompt is everything the model reads for one answer. Providers keep the prompt of the last request and charge only a fraction of the price for the part that is still byte for byte the same from the beginning. When something near the beginning changes, everything after it is charged in full again; this page calls that a rebuild. Magic Context therefore changes the prompt rarely and in batches: what can go waits for a rebuild that happens for another reason, and several changes share one.

**It remembers.** Agents save durable facts about a project (rules, architecture, constraints, configuration values, naming) as memories. Memories exist at four levels: for you on every project, for a workspace, for one project, and for one agent. Agents see them at the start of every chat, and can search for the ones that do not fit. A new chat has its memories, the project's documents and the memory categories in its first request when the program that runs it supports that; otherwise they come after the first answer. Agents also keep notes: work they intend to return to, including notes that wait for a condition, such as a pull request being merged.

In the Memories list of the Alfonso app, type all the words you want to find in a personal, workspace or project memory, in any order. Parts of words work too: `subscri` finds `subscription`, regardless of case. Workspace and project memories also match related word forms, such as `running` for `run`.
When matching parts of words, the filter treats dotted and dotless `i` as the same letter, so `istanbul` matches `İstanbul`, without ignoring other accents.

**It searches everything.** One search covers memories, the full history of every chat of the project, notes, stored answers to recurring questions, and, when switched on, the project's git commits. Search works by words and, with an embedding model, by meaning.

**It maintains itself.** A set of scheduled background tasks, called the dreamer, keeps the memory true: it checks memories against the code, merges duplicates, retires what is no longer true, learns from moments where you corrected an agent, and proposes updates to the project's architecture documents.

| Task | Runs by default | What it does |
| --- | --- | --- |
| Memory keeper | daily, 02:00 | Checks the project's memories against its code, its history and each other, and corrects, merges or archives what is out of date. Changes it isn't very sure of become proposals. |
| Tidy up memories | Sundays, 04:00 | Merges memories that say the same thing, shortens long ones and archives those that add nothing. |
| Tidy up workspace memories | Sundays, 04:00 | Tidies the memories that all projects of a workspace share: merges repeats, shortens long ones and archives those that add nothing. |
| Write notes for the picture of memories | daily, 04:00 | Writes a short note on each memory, for the picture of the memories that didn't fit into the chat. |
| Rate how important memories are | daily, 06:00 | Rates how important each new memory is and marks safety rules, so that the most important ones stay when there isn't room for all. |
| Learn from corrections | daily, 05:00 | Looks for mistakes and corrections that came up on several days, and saves what to do better as a memory. |
| Review what is known about you | daily, 03:00 | Checks what was noted about how you work and keeps what recurs as a memory. |
| Update answers to repeated questions | daily, 03:00 | Collects questions that keep coming up, writes their answers from the project and updates the ones that are out of date. |
| Suggest changes to project documents | daily, 05:30 | Suggests changes to the project's `ARCHITECTURE.md` and `STRUCTURE.md` when the code has moved on. |

Times are in the computer's time zone. These are the tasks of a software project; the project's memory pack, a small package that says what is worth remembering and which tasks run, decides which ones it has. Every schedule is a setting; an empty one switches the task off.

**It shares memory between your computers.** When you have joined your computers into one group (your fleet), memories written on one appear on the others. They travel encrypted, and only your own computers hold the keys.

Your hub, which connects your computers, needs only a little space for that. A change waits there for two weeks at most, and one packed, encrypted file holds the full set. A new computer, or one that was off for longer, reads that file and is up to date. When two computers change the same memory, your own edit wins over one by an agent or a nightly task.

Versions before 1.0.0-beta.1 kept every change on the hub. Your computers move to the new form by themselves, two weeks after the hub's computer first ran 1.0.0-beta.1; until then they share as before. Update all your computers in that time. One that still has an older version afterwards keeps its memories and works on its own, and shares again once it's updated. After a computer has moved to the new form, `ck upgrade --undo` can't take it back to a version before 1.0.0-beta.1.

**Which chats it covers.** Every chat you hold in CortexKit, whether it runs on CortexKit's own Model Runner or in OpenCode, Pi, Claude Code or Antigravity. Summaries and background work use models from your own accounts; AI Model Routing picks them.

**The chats in your own OpenCode 2 and Pi.** When CortexKit's Setup has taken one of these apps over, Magic Context also looks after the chats that you start there yourself. They differ from a Fonso's chats in three ways:

- *Models.* Summaries and nightly work for these chats run in that app, with its own sign-ins and models. While the app is closed, the work waits until you open it again. It never moves to another account.
- *Privacy.* Fonsos can't search these chats or read their notes, and a project's nightly work doesn't read them.
- *Memories.* Each folder has its own memories, and they stay on this computer. In a folder where a Fonso works, too, both use that project's memories.

## How to use it

Magic Context starts with CortexKit and needs no setup. It looks after every chat from its first message.

**In a chat.** Type one of these commands in the message box:

- `/ctx-status` shows context usage, what is waiting to be dropped, and how far summaries have progressed.
- `/ctx-flush` applies everything that is waiting (drops, routine cleanup, new summaries) at the next request, in one rebuild.
- `/ctx-wrapup` summarizes older history now and keeps the newest messages as they are: the newest 20, or the number you give.

The Alfonso app offers the last two as **Flush context** and **Summarize history** in the list that opens when you type `/`. What `/ctx-status` says is always in view in the chat's Context pane.

If a model runner refuses a summary because the spending approval it started with no longer covers it (for example after a key or price change), Magic Context stops that summary instead of trying another model or repeating it under the old approval. The chat's summary state shows why and holds automatic summaries for ten minutes; after that, the next occasion starts a new request checked at today's cost. Running `/ctx-wrapup` yourself during those ten minutes starts that new request right away. A nightly task that meets the same refusal stops its run and continues at its next scheduled run.

**Spending limits.** When a limit that you set in Spending Tracker is reached, summaries and nightly tasks go on with a model that costs nothing extra, if your settings allow one: a subscription within its allowance, or a model on this computer. Work that has already sent something to a model stays with that model. If there is no such model, or it is busy at the moment, the work waits. It never moves to another key that you pay for by use, also not after a restart, until the limit has started anew, has been removed, or has more room than before. Magic Context looks at the limit once an hour while something waits, and at once when you run `/ctx-wrapup` or switch the agent to another program. This needs AI Model Routing 0.1.5 or later, and support in the program that runs the work (Model Runner or Third-Party Harnesses), which no version had that was public on 30 December 2026. With those versions the program that runs the work may ask you with an approval card first; otherwise the work waits and tries again every hour.

A limit also holds while Spending Tracker is away, for example during an update. A search by meaning that costs money then finds by words only, and says so. Summaries and nightly tasks wait: a nightly task goes on by itself, a summary with the next message in its chat. They can only wait when the program that runs them reports that Spending Tracker didn't answer. The versions that were public on 28 December 2026 don't report it yet, and with them a summary still goes ahead. Without a limit, or without Spending Tracker, nothing waits.

The limit of an agent (a Fonso) or a project also covers its summaries, its paid searches and its nightly tasks. That needs CortexKit 0.25.60 or later, and a Model Runner and Third-Party Harnesses that know whom a summary belongs to; otherwise only the limit for everything stops them.

**What agents do with it.** Agents get these tools and use them without being asked:

| Tool | What the agent uses it for |
| --- | --- |
| `ctx_reduce` | Mark an item as no longer needed for the work ahead. |
| `ctx_expand` | Bring back original content that is no longer in the prompt. |
| `ctx_search` | Search memories, notes, and what was said or summarized in the chat. |
| `ctx_memory` | Save, update, merge or retire a durable fact about the project. |
| `ctx_note` | Keep a note for work it intends to return to. |

You can tell an agent to "remember that" or "take a note"; it uses the same tools.

**In the Alfonso app.** Open **Memories** in the sidebar and pick yourself (**You**) or a project:

- *You:* your own memories, and what was noticed about how you work. You can save such an observation as a memory or dismiss it.
- *Memories* of a project: edit a memory, archive it (agents no longer see it), restore it, delete it for good, or undo one change from its history.
- *Simulator:* which memories an agent gets with the present memory limit, and with another one.
- *Dreamer:* each background task's schedule, its last runs and what each run did to each memory. You can run a task now, undo everything one run changed, and set a proposed document update aside.

Beside a chat, the **Context** pane shows what the next request contains and what was dropped or summarized, **Cache** shows when and why the prompt was charged in full, and **Notes** shows the notes agents keep, which you can edit, dismiss or delete.

**Common tasks.**

- *Stop a memory from being used:* archive it under Memories, or tell the agent it is wrong and it will correct or retire it.
- *Undo a night's maintenance:* open Memories, the project, Dreamer, and undo the run. A memory that was changed again since the run is left as it is.
- *Choose which projects are maintained:* switch [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance) on or off for a project, or set [`/dreamer/maintenance_default`](#/dreamer/maintenance_default) for the projects that follow it. While maintenance is off for a project, its Dreamer tab shows no tasks.
- *Search by meaning:* by default this uses the Local AI Engine when it is available. After the engine changes its search model, older text is prepared again in the background, and search by meaning finds it again as that goes on. On a laptop without a usable graphics card, older chats wait to be prepared while it runs on battery, from Local AI Engine 0.1.0-alpha.13 on. To change that, switch off *Pause background work on battery* in the engine's settings. To use a hosted embedding service instead, set [`/embedding/provider`](#/embedding/provider), the endpoint and a Credential Vault entry for its key.
- *Questions in another language:* a question in one language finds texts in another, for example a German question about English memories. Best results come with the Local AI Engine's ranking model for text in many languages (`mmbert-reranker-base`, needs a graphics card). Without it, Magic Context leaves hits in other languages where search by meaning put them.
- *Summaries in your language:* set [`/language`](#/language).

**Coming from Legacy Magic Context (the 0.49 plugin).** Magic Context in CortexKit keeps its own store and never changes the plugin's. While you set up CortexKit, it can import your chats, summaries, notes and memories from the plugin; the originals stay where they are, and the plugin goes on working with them.

**Legacy Magic Context's settings stay its own.** On macOS and Linux both read the same file, `~/.config/cortexkit/magic-context.jsonc`. When it holds the plugin's settings, CortexKit doesn't change the file. Context and Memory Manager then runs with its standard settings, and Settings has nothing to change for it. When you no longer use the plugin, rename the file and restart CortexKit: from then on, Settings writes a new one.

## Features

Magic Context supports both Apple silicon and Intel Macs on macOS 15 or later.

| Feature | macOS (Apple silicon, Intel) | Linux (x64, arm64) | Windows (x64, arm64) |
| --- | --- | --- | --- |
| Context management, summaries, memories, notes, search | yes | yes | yes |
| Background maintenance (the dreamer) | yes | yes | yes |
| Memory sharing between computers | yes | yes | yes |
| `ck doctor` checks of the stores and of memory sharing | yes | yes | yes |
| `ck doctor` check of file permissions, and `ck doctor --fix` for them | yes | yes | no |

Some features depend on the chat, not the platform:

- **Kind of agent.** A main agent gets everything above. A worker or reader that another agent started gets context management and search, but cannot write memories or notes.
- **Model.** The picture of memories is sent only to models that read images. Some models refuse their own recent reasoning when anything before it has changed; there, Magic Context holds such a change back for a while, so that the reasoning stays usable, but never so long that the chat runs out of room.
- **Provider limits on attachments.** When a provider states a limit on the number or size of images and documents in one request, Magic Context removes the oldest answered ones in one planned step before the limit is reached.

## When a database is damaged

If Magic Context can't open a damaged database, it pauses and asks you to run `ck doctor` to see which file can't be read. The check doesn't change the file; keep it and don't delete it, because its contents may still be recoverable. That also holds when you have no backup: then send a report with `ck doctor --issue`.

## Bring back a backup

A CortexKit backup brings back the Magic Context memories, notes, and chat history it saved, along with the links to your projects. A chat stays quiet until you write in it again. A wrap-up that was waiting is stopped; start it again if you still want it. A nightly task that was under way is done again the next night. Missed nightly tasks wait for their next normal time, too, and notices from the backup don't go out before then. If you take a restore back, the nights since then aren't worked a second time. A deletion you already approved can still finish.

The backup of a lost computer can't be brought back on a computer to which one of its agents (a Fonso) had moved: the agent's newer chat would be replaced by the old one. Use a computer without that agent.

If a chat, memory, or note is also in the backup, it comes back as it was in the backup. Anything you added to it here since then stays only in the undo folder. Work made only on this computer is kept when it can be read and copied. Work that can’t be read or copied is left in the undo folder, which is kept for 30 days.

If the restore says an update is needed, update Magic Context and try the restore again. The installed version can't read that backup yet.

## Security

**What it can reach.**

- *Your chats.* It reads every message of the chats it looks after, to count, index, summarize and search them.
- *Your project's files.* Background tasks read the project's code and git history, read-only, to check memories against it.
- *Models.* Summaries and background tasks are model calls on your own accounts, with the model that AI Model Routing picks. Older chat text, memories and excerpts of code are sent to that model.
- *The network.* Magic Context contacts no server by itself. Two settings can make it do so: an OpenAI-compatible embedding endpoint ([`/embedding/provider`](#/embedding/provider)) and a hosted reranker ([`/rerank_backend/provider`](#/rerank_backend/provider)). Search text and chat text go to those endpoints when you configure them. Only you can set them; a workspace or project setting cannot point them elsewhere or supply a key.

**What it stores, and where.** Everything is on your computer, in Magic Context's data folder: `~/.local/share/cortexkit/magic-context/` on macOS and Linux (or under `$XDG_DATA_HOME`), `%LOCALAPPDATA%\cortexkit\magic-context\` on Windows.

| File | Holds |
| --- | --- |
| `mc.db` | Memories and their history, summaries, notes, the search index of chat messages, git commit index, dreamer runs. |
| `sessions.db` | The state of each chat Magic Context looks after: what was marked, dropped and counted, and what the next request will contain. |
| `agent-data/` | A journal and temporary files while a chat moves between computers or is archived. |
| `damaged-summaries/` | Copies of a chat's summaries that Magic Context could no longer read, made before a new summary replaced them. Deleted with the chat. |
| `logs/magic-context.<date>.log` | Magic Context's log. |
| `settings-view.json` | The settings currently applied. |
| `settings-project-views.json` | The settings last applied for each project. |

The stores are ordinary files, not encrypted on disk. The search index contains the text of your chats. On macOS and Linux, `ck doctor` reports files that others can read. `ck doctor --fix` tightens permissions only after you approve the change in your system's verification prompt. If the prompt is unavailable, no fix is applied.

A newer version upgrades the stores when it starts. An older one refuses a store that a newer one has upgraded, so nothing is lost by a mix-up; see "Going back to an older version" below.

**Secrets.** An API key is not a setting. The setting names a credential in the Credential Vault, and Magic Context asks the vault for the key when it needs it.

**What needs your approval.**

- *Settings.* Settings saved for Magic Context are used only once approved. Until then it runs on defaults and says so in its health.
- *Memory packs.* A project's memory pack decides its memory categories and which maintenance tasks it can have. It is used only when it is trusted. `ck doctor` reports a refused pack; until it is trusted or replaced, no memories are saved for that project and no nightly tasks run. A chat's memories start with a line that names the categories of its pack. Two packs come with Magic Context: one for software projects and one for everything else.
- *Apps.* On your computer, only the Alfonso app can read from Magic Context: the CortexKit service checks who asks, and other programs are refused. Your phone reads through its paired connection.
- *Deleting for good.* Before memories or notes are deleted for good, CortexKit asks you to confirm. Their text is then overwritten in the database `mc.db` within seconds, on all your computers. In rare cases a copy can stay in an unused part of that file, where no Fonso and no app finds it. Chats keep their own copy: a chat that has the text in its prompt keeps it until its next clean-up, and messages that contain it stay until you delete the chat.
  When you permanently delete a project, memory or chat, Magic Context asks the runner in the background to delete its own side chats that may contain the deleted data.

A project's or a workspace's settings cover only part of the keys, and cannot widen what Magic Context may do. Either can switch the sorting of search results off for its projects, for example, but neither can change where search text is sent. While a project's settings file has a mistake in it, the project keeps the settings it had before, also after a restart.

**Known limits.**

- Summaries are written by a model and can be wrong or incomplete. The original messages are kept, and the agent can read them again.
- With memory sharing on, every memory is shared with your other computers, including one marked sensitive.
- `ck health` says when the hub has no room left for shared memories. Changes to memories then stay on the computer where they were made until there is room again. While your computers still share in the old form, it also warns at three quarters of the space and at 95%.
- Deleting a memory in the Alfonso app is permanent: its history, embeddings and search entries go with it.
- A hosted embedding or reranking service you configure receives the text it is asked to embed or rank.

## Settings

In the Alfonso app, open Settings, then **Context and Memory Manager**. Simple shows the basics, Advanced adds more controls, and Expert shows every setting. The defaults suit most people; you can use Magic Context without changing any of them.

Settings apply as soon as they are saved; no restart is needed. Each setting below says who can set it: you alone, or also a workspace and a project. Your own settings are in `~/.config/cortexkit/magic-context.jsonc` (`%APPDATA%\cortexkit\magic-context.jsonc` on Windows); a project's are in `.cortexkit/magic-context.jsonc` in the project. The Settings screen edits the same keys.

**A project's file from Legacy Magic Context keeps working.** Settings that this version doesn't know, or that it takes in another form, are left out; the rest counts. `ck config status` names what isn't used and why. Three settings that could be a single number need the new form: `"execute_threshold_percentage": {"default": 65}`, `"keep_reasoning_tokens": {"default": 10000}` and `"protected_tokens": {"kind": "tokens", "tokens": 20000}`. Legacy Magic Context reads the first two in this form as well, but not the third.

For your own OpenCode 2 and Pi chats, Magic Context reads the project's file on top of your own settings and accepts both the form of Legacy Magic Context and the new one. The project can turn off memory or Magic Context for those chats. It can also have context reduced later than you set it, but never earlier.

To switch Magic Context off for your own chats in one project, write `"enabled": false` into the project's file. For all your own chats, use [`/own_chats/manage`](#/own_chats/manage) instead. (Don't write `enabled` into your own file: that key belongs to Legacy Magic Context, and CortexKit would then take the whole file for that plugin's.) A chat that already exists follows with its next message or the one after it. From then on the app shortens its long chats itself, if its own setting allows that. The setup of Legacy Magic Context had turned this off in OpenCode, and CortexKit leaves that setting as it is. So if you want OpenCode to do it again, set `compaction.auto` to `true` in your `opencode.json`. Otherwise use `/compact` when a chat is full.

Some settings, such as when context is reduced, can differ from model to model: `default` applies to every model, and an entry for a provider and model (`anthropic/claude-opus-5-6`) or a model alone takes its place there.

### `/own_chats`

**Your own OpenCode and Pi chats.** What Magic Context does in the chats that you open yourself in an app connected to CortexKit.

### `/own_chats/manage`

**Magic Context in your own chats.** What it does in the OpenCode and Pi chats that you open yourself. `all` (Memories and summaries) adds your memories and project documents, and shortens long chats with summaries; `memories` (Only memories) adds the memories and documents, and the app shortens its chats itself; `nothing` (Nothing) keeps Magic Context out of these chats.

Default: `"all"`. Set by: you. Level: Simple.

### `/execute_threshold_percentage`

**Reduce context at (percent).** Context usage, as a percentage of the usable window, at which Magic Context starts to reduce the context: `default` for every model, plus entries for provider/model or model keys.

Default: `65` for every model. Set by: you, a workspace or a project. Level: Advanced.

### `/execute_threshold_tokens`

**Reduce context at (tokens).** The same in tokens, for the models named here. Where it applies, it wins over the percentage.

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/keep_reasoning_tokens`

**Reasoning that stays (tokens).** Reasoning tokens the newest assistant messages keep: `default`, provider/* and model keys.

Default: `10000` for every model. Set by: you, a workspace or a project. Level: Expert.

### `/protected_tokens`

**Newest tool results that stay (tokens).** How many tokens of the newest tool output routine cleanup leaves alone. Absent means auto: a size derived from the usable window.

Default: not set. Set by: you, a workspace or a project. Level: Expert.

### `/protected_tools`

**Tools whose newest results stay.** Tools whose newest results are never dropped automatically, by tool name, with how many results each keeps; added to the built-in todowrite (1) and ctx_reduce (3).

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/history_budget_percentage`

**Share of the context for summaries of older history.** How much room the summaries of older history get, as a share of the window up to the point where context is reduced, 0.05 to 0.5.

Default: `0.15`. Set by: you, a workspace or a project. Level: Expert.

### `/memory`

**Memory.** Project memories.

### `/memory/enabled`

**Enable memory.** Project memories, stored answers to repeated questions, and the search in both.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/auto_promote`

**Save memories from summaries.** After each summary, the summarizer saves the new or changed project memories it found. Off: only agents and these background tasks change memories: the memory keeper, the weekly tidy-up and learning from corrections.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/injection_budget_tokens`

**Room for memories in a chat (tokens).** How much room memories get at the start of a chat, 500 to 1,000,000 tokens. More room means that agents know more from the start, and that every request costs a little more; memories left out are still found by search. What was learned about you gets another 4,000 on top, and the whole never takes more than the share of the context for summaries of older history ([`/history_budget_percentage`](#/history_budget_percentage)). The Simulator tab under Memories shows what fits.

Default: `4000`. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/auto_search`

**Memory hints.** A short hint on a message you write, with memories or earlier history that fit it.

### `/memory/auto_search/enabled`

**Add memory hints to messages.** Add a memory hint to a person's message when a search finds something related.

Default: on. Set by: you, a workspace or a project. Level: Simple.

### `/memory/auto_search/score_threshold`

**How well a hint must fit.** The relevance a fragment needs to appear in the hint, 0.3 to 0.95.

Default: `0.6`. Set by: you, a workspace or a project. Level: Expert.

### `/memory/auto_search/min_prompt_chars`

**Shortest message with a hint (characters).** Shorter messages get no hint, 5 to 500 characters.

Default: `20`. Set by: you, a workspace or a project. Level: Expert.

### `/memory/git_commit_indexing`

**Search in commits.** Which of the project's git commits a search also finds.

### `/memory/git_commit_indexing/enabled`

**Make commits searchable.** A search also finds the project's git commits.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/git_commit_indexing/since_days`

**How far back commits are searchable (days).** Commits older than this are not found, 7 to 3,650 days.

Default: `365`. Set by: you, a workspace or a project. Level: Advanced.

### `/memory/git_commit_indexing/max_commits`

**Most searchable commits per project.** Commits kept per project, oldest evicted first, 100 to 20,000.

Default: `2000`. Set by: you, a workspace or a project. Level: Advanced.

### `/project_docs`

**Project documents.** The project documents included in chats.

### `/project_docs/enabled`

**Include project documents.** Include the project's `ARCHITECTURE.md` and `STRUCTURE.md` at the start of the chat. Turning this off does not stop nightly documentation proposals.

Default: on. Set by: you or a project. Level: Simple.

### `/mural`

**Picture of memories.** A picture with short notes on the memories that didn't fit into the chat.

### `/mural/enabled`

**Show models more memories as a picture.** Models that read images get a picture with short notes on the project memories that didn't fit into the chat as text.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/commit_cluster_trigger`

**Summaries after finished work.** Whether older history is also summarized when pieces of work are finished, not only when the chat fills up.

### `/commit_cluster_trigger/enabled`

**Summarize after finished work.** Once enough pieces of work ended in commits, older history is summarized, however full the chat is.

Default: on. Set by: you, a workspace or a project. Level: Advanced.

### `/commit_cluster_trigger/min_clusters`

**Finished pieces of work before a summary.** How many pieces of work must have ended in commits, at least 1.

Default: `3`. Set by: you, a workspace or a project. Level: Expert.

### `/caveman_text_compression`

**Old long texts.** How long texts in a chat get shorter with age.

### `/caveman_text_compression/enabled`

**Shorten old long texts.** Long texts in a chat are shortened more and more as they get older. Workers' chats are left out.

Default: off. Set by: you, a workspace or a project. Level: Advanced.

### `/caveman_text_compression/min_chars`

**Shortest text that is shortened (characters).** Shorter text stays as it is, 100 to 10,000 characters.

Default: `500`. Set by: you, a workspace or a project. Level: Expert.

### `/language`

**Summary language.** The language the summarizer writes its prose in. English unless you pick another.

Choices: English (the default, stored as empty), about thirty common languages, then every other language the summarizer can name by its two-letter code, and last "English, stated in the prompt" (`en`), which also tells the summarizer in its prompt to write English.

Default: empty. Set by: you. Level: Simple.

### `/keep_subagents`

**Keep the chats in which summaries are written.** Keep the side chats in which summaries were written, so that you can look at them, instead of deleting them when they are no longer needed.

Default: off. Set by: you. Level: Expert.

### `/clock_note`

**How often Fonsos and workers are told the time.** A whole number of minutes or hours such as "30m" or "1h", or "off" for never.

Default: `"30m"`. Set by: you. Level: Simple.

### `/prompt_surface`

**What models are told about Magic Context.** The wording of the guidance and the tool descriptions that models get from Magic Context.

### `/prompt_surface/default`

**Wording for every model.** The wording every model gets unless a model key says otherwise.

Default: `"full"`. Values: `full`, `light`. Set by: you, a workspace or a project. Level: Expert.

### `/prompt_surface/models`

**Wording for single models.** The wording for the models a provider/model or model key names.

Default: none. Set by: you, a workspace or a project. Level: Expert.

### `/prompt_surface/tool_descriptions`

**Own tool descriptions.** Replacement descriptions for Magic Context's tools, by tool name.

### `/prompt_surface/tool_descriptions/ctx_reduce`

**ctx_reduce description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_expand`

**ctx_expand description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_note`

**ctx_note description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_memory`

**ctx_memory description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_search`

**ctx_search description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/tool_descriptions/ctx_keep`

**ctx_keep description.** Replaces the tool's built-in description; empty keeps the built-in one.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/guidance_override_path`

**Own guidance from a file.** A file that replaces the built-in guidance section, relative to this settings file; it must hold exactly one "## Magic Context" heading. Empty keeps the built-in guidance.

Default: empty. Set by: you. Level: Expert.

### `/prompt_surface/guidance_override_text`

**Own guidance as text.** Text that replaces the built-in guidance section when no file is named for it; empty keeps the built-in guidance.

Default: empty. Set by: you. Level: Expert.

### `/embedding`

**Search by meaning.** The model that makes it possible to find texts by what they mean, not only by their words.

### `/embedding/provider`

**Service for search by meaning.** Who makes search by meaning possible: the Local AI Engine (`synapse`), an OpenAI-compatible endpoint, or off (search by words only).

Default: `"synapse"`. Values: `synapse`, `openai-compatible`, `off`. Set by: you. Level: Advanced.

### `/embedding/module`

**Embedding module.** The Local AI Engine module that embedding calls: a module id such as `synapse`, or `fed:<fingerprint>:<module id>` for a module another paired computer serves. Shown only with the Local AI Engine provider.

Default: `"synapse"`. Set by: you. Level: Expert.

### `/embedding/endpoint`

**Embedding endpoint.** The OpenAI-compatible endpoint's base URL.

Default: empty. Set by: you. Level: Advanced.

### `/embedding/model`

**Embedding model.** With the Local AI Engine, an empty embedding model uses the computer's default model for this task.

Default: empty. Set by: you. Level: Advanced.

### `/embedding/api_key`

**Embedding API key.** The API key that Magic Context sends to the embedding endpoint, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here, as `{"kind": "vault", "key": {"vault_ref": "<credential id>"}}`. Your spending limits count only requests with such a key.

Default: not set. Set by: you. Level: Advanced.

### `/embedding/input_type`

**Document input type.** What the endpoint is told a stored text is (`input_type`), for services that ask for it. Empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/query_input_type`

**Query input type.** What the endpoint is told a search is (`input_type`), for services that ask for it. Empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/query_instruction`

**Query instruction.** The query instruction. Absent means auto: the wording the model family calls for.

Default: not set. Set by: you. Level: Expert.

### `/embedding/document_prefix`

**Document prefix.** The document prefix. Absent means auto: the prefix the model family calls for (empty text for none).

Default: not set. Set by: you. Level: Expert.

### `/embedding/truncate`

**Truncation mode.** The endpoint's truncate setting; empty sends none.

Default: empty. Set by: you. Level: Expert.

### `/embedding/dimensions`

**Embedding dimensions.** The vector width to ask for, 1 to 8,192; 0 keeps the model's own.

Default: `0`. Set by: you. Level: Expert.

### `/embedding/max_input_tokens`

**Limit for one text (tokens).** The most tokens one input may hold; 0 uses the provider's limit.

Default: `0`. Set by: you. Level: Expert.

### `/rerank`

**Order of search results.** A second look at the best results of a search, which puts those that fit best first.

Magic Context sends at most the Local AI Engine's per-call candidate limit. If the engine refuses to sort that many at once, Magic Context can retry once with fewer of the best candidates within the original time limit; scored results come first, and the rest keep their original order.

### `/rerank/enabled`

**Sort results by how well they fit.** When a search is written as a question or a description, a model sorts its best results.

Default: on. Set by: you, a workspace or a project. Level: Advanced.

### `/rerank/provider`

**Sort results (older setting).** `off` in a project's file from Legacy Magic Context switches the sorting of search results off there. New files use [`/rerank/enabled`](#/rerank/enabled), and the Settings screen doesn't show this key.

Default: on. Set by: a project. Level: Expert.

### `/rerank/timeout_ms`

**Time limit for sorting (milliseconds).** How long the hosted service may take to sort the results, 50 to 15,000 milliseconds.

Default: `1500`. Set by: you. Level: Expert.

### `/rerank/top_n`

**Most results that are sorted.** How many of a search's best results the hosted service gets at most, 1 to 20.

Default: `20`. Set by: you. Level: Expert.

### `/rerank_backend`

**Reranker backend.** Reranker destination and credentials. Only user settings can select where the reranker sends search text and any vault key.

### `/rerank_backend/provider`

**Reranker provider.** Who sorts the results of a search by how well they fit: the Local AI Engine (`synapse`), or a hosted `/rerank` endpoint.

Default: `"synapse"`. Values: `synapse`, `remote`. Set by: you. Level: Advanced.

### `/rerank_backend/module`

**Reranker module.** The Local AI Engine module that reranking calls: a module id such as `synapse`, or `fed:<fingerprint>:<module id>` for a module another paired computer serves.

Default: `"synapse"`. Set by: you. Level: Advanced.

### `/rerank_backend/endpoint`

**Reranker endpoint.** The hosted reranker's base URL.

Default: empty. Set by: you. Level: Advanced.

### `/rerank_backend/model`

**Reranker model.** This model applies only to hosted reranking; from the Local AI Engine, Magic Context takes its model for text, or the computer's default one when there's none.

Default: empty. Set by: you. Level: Advanced.

### `/rerank_backend/api_key`

**Reranker API key.** The API key that Magic Context sends to the hosted reranker, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here, as `{"kind": "vault", "key": {"vault_ref": "<credential id>"}}`. Your spending limits count only requests with such a key.

Default: not set. Set by: you. Level: Advanced.

### `/dreamer`

**Background maintenance.** Tasks that keep memories and project documents up to date in the background, at set times. Tasks that can pick up from saved progress usually go on a few minutes after a restart, with the tokens counted before the restart still counted toward the same limit. Magic Context sends the model work that was in flight again instead of waiting for the old answer.

### `/dreamer/enabled`

**Enable background maintenance.** Run the tasks that keep memories and project documents up to date.

Default: on. Set by: you. Level: Simple.

### `/dreamer/max_tokens`

**Limit for one nightly task (tokens).** The most input and output tokens one task run may spend.

Default: `20000000`. Set by: you. Level: Advanced.

### `/dreamer/maintenance_default`

**Nightly maintenance for projects.** Which projects get background maintenance when a project's own setting follows this one. `all` (Every project with chats) runs it for every project that has chats on this computer, except projects switched off on their own page; `listed` (Only projects switched on) runs it only for projects switched on there.

Default: `"all"`. Set by: you. Level: Advanced.

### `/dreamer/project_settings`

**Project settings.** Each project's maintenance settings, by project id (`pj-` and 16 lowercase hex digits). The Alfonso app shows them with the project. Only your own settings file can hold them: a project's settings file can't switch maintenance on or off for any project.

Default: none. Set by: you. Level: Advanced.

### `/dreamer/project_settings/maintenance`

**Nightly maintenance.** Whether background maintenance runs for this project: `follow` (the default, shown as Follow the stack setting) leaves it to [`/dreamer/maintenance_default`](#/dreamer/maintenance_default), `on` runs it, `off` never runs it.

Default: `"follow"`. Set by: you. Level: Advanced.

### `/dreamer/project_settings/branches`

**Other live branches.** Branches people run besides the default branch; nightly tasks read them too. Background maintenance never rewrites or archives a memory of a project with more than one live branch, since the memory may describe another line.

Default: none. Set by: you. Level: Advanced.

### `/dreamer/tasks`

**Maintenance task schedules.** The schedule of each nightly task the installed memory packs declare.

Settings list the tasks of the memory packs installed on this computer: the bundled packs, and those of the last install Magic Context acknowledged. A pack installed or removed shows in Settings after Magic Context restarts. The headings below cover every task a pack can have, so you may see fewer in Settings.

When Magic Context starts, it removes from your settings file the settings of any task no installed memory pack runs, such as the schedule of `map-memories` left from an older pack, or the tasks of a pack you removed. It notes each one it removes in its log and saves the old file first. Those tasks do not run.

### `/dreamer/tasks/classify-memories`

**Rate how important memories are.** Rates how important each new memory is and marks safety rules, so that the most important ones stay when there isn't room for all.

### `/dreamer/tasks/classify-memories/schedule`

**Rate how important memories are: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 6 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/compress-cues`

**Write notes for the picture of memories.** Writes a short note on each memory, for the picture of the memories that didn't fit into the chat.

### `/dreamer/tasks/compress-cues/schedule`

**Write notes for the picture of memories: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 4 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/curate`

**Tidy up memories.** Merges memories that say the same thing, shortens long ones and archives those that add nothing.

### `/dreamer/tasks/curate/schedule`

**Tidy up memories: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/curate-workspace`

**Tidy up workspace memories.** Tidies the memories that all projects of a workspace share: merges repeats, shortens long ones and archives those that add nothing.

### `/dreamer/tasks/curate-workspace/schedule`

**Tidy up workspace memories: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/keeper`

**Memory keeper.** Checks the project's memories against its code, its history and each other, and corrects, merges or archives what is out of date. Changes it isn't very sure of become proposals.

### `/dreamer/tasks/keeper/projects`

**Memory keeper projects.** Projects whose keeper runs on this computer. Unset means every project maintenance runs for; an empty list switches the keeper off on this computer. A list can narrow the projects maintenance runs for ([`/dreamer/maintenance_default`](#/dreamer/maintenance_default) and each project's [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance)), but cannot add projects excluded from maintenance.

Choose `{"kind":"all"}` to follow maintenance, or `{"kind":"listed","projects":["project-id"]}` to restrict the keeper. To switch it off on this computer, choose `{"kind":"listed","projects":[]}`.

Set by: you. Level: Expert.

### `/dreamer/tasks/keeper/apply`

**Memory keeper applies changes.** Whether the keeper applies the memory changes it is very sure of on its own, or proposes every change for review.

Choices: "Propose every change" (`propose`): nothing is applied on its own. "Apply when very sure (90 or above), propose the rest" (`when_sure`).

Default: `when_sure`. Set by: you. Level: Advanced.

### `/dreamer/tasks/keeper/schedule`

**Memory keeper: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 2 * * *"`. Set by: you. Level: Expert.

### `/dreamer/tasks/lift-workspace`

**Share memories with the workspace.** Moves memories that hold for every project of the workspace to the workspace's memories. It runs by itself, once for each project of a workspace. It has nothing to set, so the Settings screen doesn't show it.

### `/dreamer/tasks/lift-workspace/schedule`

**Share memories with the workspace: schedule.** Has no effect: the task runs by itself, once for each project of a workspace. A file that has this key stays valid, and the Settings screen doesn't show it.

Default: empty. Set by: you. Level: Advanced.

### `/dreamer/tasks/maintain-docs`

**Suggest changes to project documents.** Suggests changes to the project's `ARCHITECTURE.md` and `STRUCTURE.md` when the code has moved on.

### `/dreamer/tasks/maintain-docs/schedule`

**Suggest changes to project documents: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"30 5 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/map-memories`

**Link memories to files.** Finds the files each memory is about, so that a later check knows what to read.

### `/dreamer/tasks/map-memories/schedule`

**Link memories to files: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 2 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/reflect-events`

**Learn from corrections.** Looks for mistakes and corrections that came up on several days, and saves what to do better as a memory.

### `/dreamer/tasks/reflect-events/schedule`

**Learn from corrections: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 5 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/refresh-primers`

**Update answers to repeated questions.** Collects questions that keep coming up, writes their answers from the project and updates the ones that are out of date.

### `/dreamer/tasks/refresh-primers/schedule`

**Update answers to repeated questions: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/review-user-memories`

**Review what is known about you.** Checks what was noted about how you work and keeps what recurs as a memory.

### `/dreamer/tasks/review-user-memories/schedule`

**Review what is known about you: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/verify`

**Check new and changed memories.** Reads the code behind memories that are new or whose files changed, and corrects or archives the ones that are no longer true.

### `/dreamer/tasks/verify/schedule`

**Check new and changed memories: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 3 * * *"`. Set by: you. Level: Advanced.

### `/dreamer/tasks/verify-broad`

**Check all memories against the project.** The full check: every memory is read against the project, not only the ones that are new or whose files changed.

### `/dreamer/tasks/verify-broad/schedule`

**Check all memories against the project: schedule.** A five-field cron expression in the computer's time zone; empty switches the task off.

Default: `"0 4 * * 0"`. Set by: you. Level: Advanced.

## Commands

Magic Context's commands are run in a chat or in the Alfonso app; it adds none to `ck` in the terminal.

**On a chat** (typed as `/ctx-…`; the Alfonso app offers the last two by name):

| Command | What it does |
| --- | --- |
| Context status (`/ctx-status`) | Shows context usage, queued drops and summary progress. |
| Flush context (`/ctx-flush`) | Lands queued drops, routine cleanup and new context in one rebuild at the next request. Flush also brings changed memories into the chat, and its preview tells you how many. |
| Summarize history (`/ctx-wrapup`) | Summarizes older history with a model, keeping the newest N messages as they are (default 20). The original text stays recoverable. In your own OpenCode or Pi chat, the saved summaries land together as a flush when the wrap-up finishes, stops, or has to wait for more than a brief retry. A changed prompt, history change, context pressure, or an available explicit flush can bring them in sooner. In a Fonso’s chat, the summaries wait for the next rebuild or flush. |

**On memories** (in the Alfonso app; the same five at each level: yours, a workspace's, a project's, an agent's):

| Command | What it does |
| --- | --- |
| Edit memory | Changes a memory's text, category or importance. History keeps the old row, and undo restores it. |
| Archive memories | Archives memories, so agents no longer see them. Restore brings them back. |
| Restore memories | Brings archived memories back, so agents see them again. |
| Delete memories | Deletes memories for good, with their history, embeddings and search entries. There is no undo. |
| Undo a memory change | Restores a memory as it was before one revision in its history. |

**On observations, the dreamer and notes** (in the Alfonso app):

| Command | What it does |
| --- | --- |
| Save observation as memory | Saves an observation about you as a global memory in the category you pick. The review task skips it. |
| Dismiss observations | Takes observations about you out of review without saving a memory. The review task never sees them. |
| Run dreamer task now | Starts one of the project's dreamer tasks now, unless another task of the project is running. The run counts as the task's scheduled run. |
| Undo dreamer run | Reverts every memory change a dreamer run made, as one undo. A memory changed again since the run is left as it is. |
| Dismiss docs proposal | Sets the dreamer's proposed edits to the project's `ARCHITECTURE.md` and `STRUCTURE.md` aside, so they are not offered again. The documents stay as they are. |
| Edit note | Replaces the text of one of the project's notes. |
| Dismiss notes | Dismisses the project's notes, so agents stop seeing them. |
| Delete notes | Deletes the project's notes for good. |
| Delete a removed project's data | Deletes the selected data in this computer's removal review for good, including shared items on your other computers. |

**Going back to an older version.** A newer version upgrades the store of memories and chats when it first starts, and an older one then refuses to open it. A version that does this brings a command that takes the store back; its release notes give the exact line to run. Nothing is lost while you wait: the older version only refuses, it changes nothing.

## Troubleshooting

**Start with `ck doctor`.** Run it, and every other `ck` command on this page, in a terminal on the computer where CortexKit runs. It inspects Magic Context's files without changing them. Most of its store checks need Magic Context to be stopped; while it runs, doctor says the stores are in use and reports what it can read from disk.

To look for damage inside the store files, stop Magic Context with `ck module stop magic-context`, run `ck doctor --full`, and start it again with `ck module start magic-context`. With large stores the check can take several minutes.

| `ck doctor` says | What it means | What to do |
| --- | --- | --- |
| The context store is newer than this version of Magic Context can read. Run `ck upgrade` to install the newest release. (Also for the session-state store.) | An older build was put back after a newer one upgraded the store. | Run `ck upgrade` to install the newest release, or take the store back as the newer version's release notes say. |
| mc.db is older than the schema that Magic Context can upgrade. The store of Legacy Magic Context belongs in context.db. | The file `mc.db` isn't a store that Magic Context in CortexKit wrote; it may be a copy of the `context.db` of Legacy Magic Context. | Run `ck restore` to choose a backup with the right `mc.db`; it shows what would change first. If you have no backup, send a report with `ck doctor --issue`. |
| Magic Context will upgrade the context store the next time it starts. | Nothing is wrong. | Nothing. |
| Magic Context could not read a store as SQLite. | A store file is damaged or is not a database. | If you have a backup of your computer, for example from Time Machine, restore this file from it with the service stopped. Without one, send a report with `ck doctor --issue`. |
| The database of Legacy Magic Context (context.db) can't be read, so its chats and memories can't be brought over. | The database of Legacy Magic Context is damaged. CortexKit has its own and works without it. | If you want your old chats and memories, restore `context.db` from a backup of your computer and bring them over again. Otherwise nothing: the message ends when the file is gone. |
| Damaged database: mc.db (or sessions.db). `ck doctor` says "Unreadable database" when nothing in the file can be read. | A store file is damaged, or `mc.db` is missing while its log `mc.db-wal` still holds changes. This usually happens because of a disk problem or a power loss. | Run `ck restore` to choose a backup; it shows what would change first. Don't delete the file yourself: its contents may still be recoverable. If you removed `mc.db` on purpose to start anew, move `mc.db-wal`, `mc.db-shm` and `mc.db-journal` away, too. If you have no backup, send a report with `ck doctor --issue`. Check the disk with your system's own disk tool. |
| Magic Context's stores are in use or were left open by its last run. | Magic Context is running, or it stopped without closing its stores. | Nothing to do. |
| Magic Context cannot read its session-move journal and will refuse to serve sessions. | The record of chats moving between computers is damaged. | Do not delete the journal: it says which computer holds each moved chat. If you have a backup of your computer, for example from Time Machine, restore the data folder from it with the service stopped. Without one, send a report with `ck doctor --issue`. |
| Some Magic Context files or folders are readable by group or other users. | File permissions are wider than they should be (macOS and Linux). | Run `ck doctor --fix` and approve each change in your system's verification prompt. If it cannot ask, or says a change by hand is needed, remove group and other permissions yourself. |
| Magic Context's backups and specimens take up more than 2 GB. | Backups, and copies of the stores kept for diagnosis ("specimens"), have piled up in the data folder. | Delete the ones you no longer need. |
| Magic Context could not finish checking some of its files. | A file could not be read, a store lies behind a link, which the check doesn't follow, or the check ran out of time. | Run it again; if it repeats, check the files' permissions. |
| A memory pack state and reason, then "memories are not saved and nightly tasks do not run for this project". | The project's memory pack was refused. | The chat's Context pane names the reason. Trust the pack or choose another one. |
| The last hub check found no hub on this computer. | Memory sharing is on, but this computer has no hub. | Run `ck hub status`. If it shows no hub, run `ck upgrade` to set one up. |
| Shared records skipped here because this computer's keys could not open them. | Another computer wrote records with keys this one does not have. | Nothing is lost: the records stay on the hub. |
| Memory sharing has been held for more than an hour because a key is missing. | This computer is waiting for the fleet's current key. | Check that the other computers are reachable and the join has finished. |
| When last seen, memory sharing was paused: the joined computers recorded here don't match those in Fonsos and Projects … | Fonsos and Projects, the part of CortexKit that knows your agents, projects and computers, was probably restored from an older backup. Memories stay on each computer and are not shared until both agree again. | Do not delete anything. Report it with the output of `ck doctor`. |
| When last seen, memory sharing was paused: Magic Context can't read which computers have joined … | Fonsos and Projects is older than Magic Context needs. | Run `ck upgrade`. |
| When last seen, chats of retired Fonsos were not being cleaned up … | Magic Context is older than Fonsos and Projects. | Run `ck upgrade`. |
| Stored versions of shared memories are damaged. Sharing goes on without them. | A disk problem damaged how some memories are kept for your other computers. The memories themselves are still shown here. | Nothing: each is replaced by a whole version from another computer or from the text here. Check the disk with your system's own disk tool. |
| Magic Context has changes queued for the other computers. | Changes wait to be sent. | Nothing, unless it stays for hours while the other computers are online. |

**When something is wrong with Magic Context,** `ck` and the Alfonso app show one sentence:

| Sentence | What to do |
| --- | --- |
| The memory store could not be opened, so agents work without memory and history. | Run `ck doctor`. |
| The session store could not be opened, so chats are not kept inside their context window. | Run `ck doctor`. |
| Magic Context can't go on with any chat, because its database with memories, notes and summaries (or one of its databases) is damaged. | To choose a backup and see first what it would change, run `ck restore`. If you have no backup, send a report with `ck doctor --issue`. |
| Memory sharing is paused: the joined computers recorded here don't match those in Fonsos and Projects. | Run `ck doctor`. |
| The memory-sharing state could not be read from the memory store. | Run `ck doctor`. |
| The message bus has been unreachable for over a minute, so memory sharing and background work wait. | Check that the CortexKit service is running. Work resumes by itself when the bus is back. |
| Memory sharing has waited over an hour for this computer to catch up with the fleet's keys. | Check that your other computers are online. |
| Memory sharing has waited over an hour for a hub move or fleet join to finish. | Finish or cancel the join. |
| Shared memories were written by a newer version of Magic Context. They show up here after `ck upgrade`. | Run `ck upgrade` on this computer. |
| Running with default settings until the saved settings are approved. | Approve the saved settings. |
| The memory-sharing status has not refreshed for 10 minutes; sharing may be stuck. | Restart Magic Context. If the sentence returns, report it with the log. |

**Common problems.**

- *An agent does not seem to know something it was told.* Search for it under Memories. If it is archived, restore it. If it was never saved, tell the agent to remember it. If no memory is saved for the project at all, run `ck doctor`: a refused memory pack stops saving.
- *No dreamer tasks run for a project.* Check that [`/dreamer/enabled`](#/dreamer/enabled) is on, and that maintenance is on for the project: its own setting is [`/dreamer/project_settings/maintenance`](#/dreamer/project_settings/maintenance), and a project without one follows [`/dreamer/maintenance_default`](#/dreamer/maintenance_default).
- *A dreamer task changed a memory wrongly.* Undo the run, or undo the one change in the memory's history.
- *Search finds exact words but not related ones.* Search by meaning needs an embedding model, and the Local AI Engine has one for this computer. Download it once: `ck synapse models download <id>`, with the `<id>` from `ck synapse models list` (the task is `embed`). The log below names the one your computer uses by default. Without a graphics card it is a smaller model that runs on the processor. It takes longer the first time: hours for years of chats, the newest ones first, and until then older chats are found by their words. Or use a hosted endpoint in [`/embedding/provider`](#/embedding/provider). With `off`, search is by words only.
- *Search says that the spending limits can't be checked.* Spending Tracker doesn't answer, and you have a limit, so a search that costs money finds by words only. It ends by itself when Spending Tracker is back. If it lasts, run `ck doctor`. While Spending Tracker is switched off, work goes on without limits.
- *Older history was summarized and the agent lost a detail.* Ask the agent to look it up: it can search the history and expand the original messages.
- *A request was refused as too large.* Magic Context refuses a request that is proven not to fit instead of sending it. Run `/ctx-flush`, or `/ctx-wrapup` to summarize older history, and send the message again.
- *The cost of a chat jumped once.* A rebuild rewrote the cached prompt. The chat's Cache pane says when and why.

**The log** is in the data folder under `logs/`, one file per day. Include the lines around the time of the problem when you report it.
