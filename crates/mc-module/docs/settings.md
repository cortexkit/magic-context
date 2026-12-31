# Magic Context settings

The Settings page shows one sentence per setting. This file holds the longer explanation, under a heading named by the setting's key path.

## `/dreamer/maintenance_default`

**Nightly maintenance for projects.** Which projects get background maintenance when a project's own setting follows this one: `all` (Every project with chats, the default) runs it for every project that has chats on this computer, except projects switched off on their own page; `listed` (Only projects switched on) runs it only for projects switched on there.

## `/dreamer/project_settings`

**Project settings.** Each project's maintenance settings, by project id (`pj-` and 16 lowercase hex digits), shown on the project's page. Only the user's settings file holds them; a project's settings file can't switch maintenance on or off. An older file's `dreamer.projects` and `dreamer.branches` are read only while neither per-project key is set, and the startup conversion moves them here.

## `/dreamer/project_settings/branches`

**Other live branches.** Branches people run besides the default branch; nightly tasks read them too. Background maintenance never rewrites or archives a memory of a project with more than one live branch, since the memory may describe another line.

## `/dreamer/project_settings/maintenance`

**Nightly maintenance.** Whether background maintenance runs for this project: `follow` (the default) leaves it to `/dreamer/maintenance_default`, `on` runs it, `off` never runs it.

## `/dreamer/tasks`

**Maintenance task schedules.** The nightly tasks listed are those the memory packs on this computer declare: the bundled packs, and those of the last install Magic Context acknowledged. Magic Context reads that list when it starts, so a pack installed or removed shows here after a restart. At that start it also removes from the settings file the settings of any task no installed pack runs, such as a `map-memories` or `verify` schedule left from memory-swe 1.2, with a note for each in its log; the old file is saved first. Those tasks do not run.

## `/embedding/api_key`

**Embedding API key.** The API key the embedding endpoint sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

## `/embedding/document_prefix`

**Document prefix.** The document prefix. Absent means auto: the prefix the model family calls for (empty text for none).

## `/embedding/module`

**Embedding module.** The Local AI Engine module that embedding calls: a module id such as "synapse", or fed:<fingerprint>:<module id> for a module another paired computer serves.

## `/embedding/query_instruction`

**Query instruction.** The query instruction. Absent means auto: the wording the model family calls for.

## `/execute_threshold_percentage`

**Reduce context at (percent).** Context usage, as a percentage of the usable window, at which Magic Context starts to reduce the context: `default` for every model, plus entries for provider/model or model keys.

## `/prompt_surface/guidance_override_path`

**Own guidance from a file.** A file that replaces the built-in guidance section, relative to this settings file; it must hold exactly one "## Magic Context" heading. Empty keeps the built-in guidance.

## `/protected_tokens`

**Newest tool results that stay (tokens).** How many tokens of the newest tool output routine cleanup leaves alone. Absent means auto: a size derived from the usable window.

## `/protected_tools`

**Tools whose newest results stay.** Tools whose newest results are never dropped automatically, by tool name, with how many results each keeps; added to the built-in todowrite (1) and ctx_reduce (3).

## `/rerank_backend`

**Reranker backend.** Reranker destination and credentials. Only user settings can select where the reranker sends search text and any vault key.

## `/rerank_backend/api_key`

**Reranker API key.** The API key the hosted reranker sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

## `/rerank_backend/module`

**Reranker module.** The Local AI Engine module that reranking calls: a module id such as "synapse", or fed:<fingerprint>:<module id> for a module another paired computer serves.
