# Magic Context settings

The Settings page shows one sentence per setting. This file holds the longer explanation, under a heading named by the setting's key path.

## `/compaction/enabled`

**Enable context management.** Magic Context manages the context window. Off, it keeps only memories, notes, search and expand, and leaves the context window to the host.

## `/dreamer/branches`

**Other live branches.** Each project's live branches besides its default branch, by project id. Background maintenance never rewrites or archives a memory of a project with more than one live branch, since the memory may describe another line.

## `/dreamer/projects`

**Maintenance projects.** The projects the dreamer runs for. Absent means every project with a session.

## `/embedding/api_key`

**Embedding API key.** The API key the embedding endpoint sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

## `/embedding/document_prefix`

**Document prefix.** The document prefix. Absent means auto: the prefix the model family calls for (empty text for none).

## `/embedding/module`

**Embedding module.** The Local AI Engine module that embedding calls: a module id such as "synapse", or fed:<fingerprint>:<module id> for a module another paired computer serves.

## `/embedding/query_instruction`

**Query instruction.** The query instruction. Absent means auto: the wording the model family calls for.

## `/execute_threshold_percentage`

**Execute threshold.** Context usage, as a percentage of the usable window, at which a pass executes: `default` for every model, plus entries for provider/model or model keys.

## `/prompt_surface/guidance_override_path`

**Guidance override file.** A file that replaces the built-in guidance section, relative to this settings file; it must hold exactly one "## Magic Context" heading. Empty keeps the built-in guidance.

## `/protected_tokens`

**Protected tokens.** Tokens of the newest tool output the routine heuristics leave alone. Absent means auto: a size derived from the usable window.

## `/protected_tools`

**Protected tools.** Tools whose newest results are never dropped automatically, by tool name, with how many results each keeps; added to the built-in todowrite (1) and ctx_reduce (3).

## `/rerank_backend`

**Reranker backend.** Reranker destination and credentials. Only user settings can select where the reranker sends search text and any vault key.

## `/rerank_backend/api_key`

**Reranker API key.** The API key the hosted reranker sends, as a CortexKit vault credential. Absent means no key. A key is never written here as text: store it in the vault and name it here.

## `/rerank_backend/module`

**Reranker module.** The Local AI Engine module that reranking calls: a module id such as "synapse", or fed:<fingerprint>:<module id> for a module another paired computer serves.
