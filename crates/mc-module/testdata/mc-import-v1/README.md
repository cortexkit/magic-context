# `mc-import/v1` samples

These are synthetic frame bodies, not records of a live import. Requests are
`<op>.request.json` (`method` and `params`); successful replies are
`<op>[.<state>].reply.json` (`result`); error frame bodies are
`<op>.refusal.<code>[.<cause>].json`. `caller_forbidden` refuses opening the
service route before an op runs; the filename identifies the intended call,
not a member of its error body. Refusal
messages are illustrative; callers branch on `code` and its typed `detail`.

`SHA256SUMS` covers the 61 JSON frames. The integration test checks the whole
sample inventory, every checksum, byte-for-byte serialization with two-space
indentation and a final LF, and that the `run` view's version and edits match
its checksum. Import's own request, reply and refusal members decode strictly.
The nested `View` follows the published compaction contract, including that
contract's rules for extension members.
Only `project` and `run` can return `running`. Each call answers within 5 s
with `done`, a refusal, or `running`. On `running`, send the identical request
again after `retry_after_ms`. A finished outcome that no caller received is
kept in memory for the next identical call for up to 10 minutes and released
when delivered. Give each call a timeout of at least 15 s.

`project.done.already_present` has one count for each table category reported
by `project.done`. The scan cursor is opaque to clients: pass `next` back as
`cursor` without editing it.

`scan.listing_unavailable.reply.json` is regenerated through the real scan
handler with one 0.49 OpenCode main chat and no OpenCode 2 listing reply. Its
explicit `opencode1_chats: null` means that page could not prove the count.
The member is always present: it is a number only when the OpenCode 2 listing
answered and the required store reads succeeded, or when there is no 0.49
store at all (then it is 0).

## Harness map

| Listing harness | 0.49 store payload harnesses, highest precedence first |
|---|---|
| `opencode2` | `opencode2`, `opencode` (a converted OpenCode 1 session keeps its ids) |
| `pi` | `pi` |
| `oh-my-pi` | `omp` (Model Runner lists it as `omp`) |

An unmapped listing harness is `unsupported` with `code: "harness_unknown"`.
The tag floor is the maximum across **all** stored harnesses for the session
id (`tags` is unique on `session_id, tag_number`). Payloads with a `harness`
column use the map; tables without one are read by session id and require
unambiguous ownership. If two mapped payloads name the same destination key,
`opencode2` wins; a skipped `opencode` tag counts in `tags_left_out`.

## Reading the column rules

The source inventory is the schema-105 fixture `../context-schema.sql`, plus
the module migrations that upgrade the private snapshot before reading it.
`../context-schema-95.sql` describes the released 0.49 store: absent tables and
columns are brought up by `context_catch_up.rs`; the legacy render/collection
columns it drops never turn into chunks in that path. No import writes the
original store. Rules below group columns that share the same treatment.

- **Copy** retains the value as data or historical provenance. It does not
  reinterpret a human-readable summary, note or evidence string as a set of
  coordinates.
- **Translate** replaces a structured source key, coordinate or reference with
  the one at the destination. If it has no destination, use the column's
  default (SQL `NULL` for a nullable column without one). When a required key
  or a row's identity has no destination, omit that row; don't insert a fake
  reference.
- **Reset** uses the destination default or freshly derived state; old prompt
  replay state is never claimed to have been served by the new runner.
- A table's integer id or FTS rowid is allocated afresh. A natural key is
  preserved only to the extent its components don't require translation.

## Project copy and origins

An origin is unique by `(namespace, source_table, source_key)`; it records
the `import_id` that copied the source. It is inserted in the same transaction
as the copy. A second project gets a separate namespace even for the same
0.49 key. The `user` namespace is shared. These are source keys, not ids from
an arbitrary newly migrated snapshot. Duplicate memory handling follows the
mover's normalized-text comparison and review marking. A memory duplicated
by text is archived under the existing survivor; verifications go to the
survivor. The importer does not write the mover's log.

| Source table | Origin key | Column rules |
|---|---|---|
| `memories` (project) | `id` retained by migration 106 | Allocate `id`; translate `project_path` via migration 106 to `owner_id` and `source_project_id`, then substitute the destination project for this source key. Copy `level`, `category`, `origin_category`, `origin_profile`, `origin_profile_version`, `origin_profile_digest` and `applies_to_json` from the upgraded snapshot. Translate `superseded_by_memory_id`, `overrides_memory_id` and memory ids in `merged_from` through origins, with the live survivor taking precedence for a duplicate. Carry `overrides_revision` with its reference, otherwise reset it. Copy `content`, `normalized_hash`, `importance`, `scope`, `shareable`, `source_session_id`, `source_type`, `source_agent_id`, `source_ordinals_json`, `authority`, `epistemic`, `decay_class`, `sensitive`, `seen_count`, `retrieval_count`, `first_seen_at`, `created_at`, `updated_at`, `last_seen_at`, `last_retrieved_at`, `status`, `expires_at`, `verification_status`, `verified_at`, `classified_at`, `metadata_json`, `mural_cue`, `mural_cue_hash`, `mural_cue_at`, `mural_cue_rejection_count`, `safety_critical`, `revision`, `verify_result`, `verify_files_json`, `verify_commit`, except for the mover's collision and review adjustments. The source session and its provenance describe where the knowledge came from, not a link to the future imported chat. Reset `global_id` to `NULL` so local replica capture assigns the new identity. |
| `user_memories` (stored as `memories`) | original `id`, preserved as `metadata_json.user_memory_id` in migration 106 | Allocate a local memory id; copy `content`, `status`, `created_at`, `updated_at`; `promoted_at` becomes `first_seen_at`, `last_seen_at` and metadata `promoted_at`. `source_candidate_ids` and `source_candidate_provenance` move to metadata as historical provenance, not live links. Use migrated `global`/`self` owner, categories and `source_type`; use the migrated normalized hash and defaults, with the same duplicate rules as project memories. Do not copy `global_id`. |
| `memory_history` | `id` | Allocate `id`; translate `memory_id`. Copy `revision`, `previous_text`, `applied_at`, `reason`, `evidence_json`, `source_ids_json`, `decision_key`, `after_text`, `before_json`, `after_json` as the historical decision and its evidence. |
| `memory_clause_evidence` | `(memory_id, revision, clause_ordinal)` | Translate `memory_id`; copy `revision`, `clause_ordinal`, `text_hash`, `evidence_json`. `clause_ordinal` is within memory text, not the chat. |
| `memory_embeddings` | `(memory_id, model_id)` | Translate `memory_id`; copy `model_id`, `embedding`. |
| `memory_verifications` | `(memory_id, file_path)` | Translate `memory_id` to the copy or the survivor; copy `file_path`, `verified_at`, `mapped_at`, `mapping_origin`, taking the mover's newer verification/mapping on conflict. |
| `memory_successor_links` | `(source_id, successor_id)` | Translate both memory ids through their origins; copy `decision_key`. Both ends must exist. |
| `memory_conflict_links` | `(left_id, right_id)` | Translate both memory ids through their origins and sort them in destination id order to preserve `left_id < right_id`; copy `decision_key`. Both ends must exist. |
| `notes` (not `session`) | `id` | Use the note rules in the chat table below, but substitute only the destination project for `project_path`. Reset any chat-relative anchors: there is no installed list on this op. Keep `harness` as provenance, not as the owner of the project note. |
| `primers` | `id` | Allocate `id`; translate `project_path`; copy `question`, `question_embedding`, `question_embedding_model_id`, `answer`, `status`, `total_support`, `last_observed_at`, `answer_refreshed_at`, `source_candidate_ids`, `source_candidate_provenance`, `created_at`, `updated_at`. The candidate columns describe provenance, not rows to import. Skip a question already held by the project. Reset destination `global_id` and `revision` to local insertion defaults. |
| `git_commits` | `(project_path, sha)` | Translate `project_path`; allocate SQLite `rowid`; copy `sha`, `short_sha`, `message`, `author`, `committed_at`, `indexed_at`. The legacy primary key is `sha`; migration 108 makes it project-scoped. Skip an existing destination `(project_path, sha)`. |
| `git_commit_embeddings` | `(project_path, sha, model_id)` | Translate `project_path` using the commit's legacy project, materialized by migration 108; copy `sha`, `embedding`, `model_id`, `created_at`. Skip an existing destination triple even when importing a new origin. |
| `embedding_identity_active` | `(project_path, scope, model_id)` | Translate `project_path`; copy `scope`, `model_id`, `last_active_at`. |
| `embedding_registrations` | `project_path` | Translate `project_path`; copy `provider_identity`, `model_id`, `chunk_model_id`, `fingerprint`, `table_epoch`, `dims`, `provenance_json`, `generation`, `updated_at`. |
| `memory_embedding_watermarks` | `project_path` | Translate `project_path`; translate `written_memory_id` and `embedded_memory_id` to the highest destination copy of a source memory at or below each mark (default `0` with no copy); copy `updated_at`. |
| `memory_journal` | `id` | Allocate `id`; translate `project_path` and qualify the globally unique `decision_key` by destination project as the mover does. Copy `operation`, `receipt_json`, `applied_at`, `before_json`, `after_json` as historical decision data. |
| `project_key_files` | `(project_path, path)` | Translate `project_path`; copy `path`, `content`, `content_hash`, `local_token_estimate`, `generated_at`, `generated_by_model`, `generation_config_hash`, `stale_reason`. |
| `project_key_files_version` | `project_path` | Translate `project_path`; copy `version`. |
| `retrospective_processed_windows` | `(project_path, window_key)` | Translate `project_path`; copy `window_key`, `processed_at`. |

The bookkeeping inventory is the mover's `COPIED` list, less the separately
described notes, primers and commits. In particular `project_state` is not
copied. Decide eligibility once per import per bookkeeping table (no destination
rows), and continue through origins on resume. The profile is a render of the
imported user memories, not a separately stored row, origin or count. User
memories import incrementally by origin. FTS indexes for project knowledge are
maintained by local inserts, not imported as a second copy of the knowledge.

## Chat copy and source keys

The keys here identify source rows for remapping within a run. Project
origins are not the replay mechanism for a chat: the run's source record
owns the destination's partial rows until completion. In the table below,
translate each `session_id`, `harness` and `project_path` to the destination
wherever the column exists, except as noted for the shared `notes` table.

Write transcript positions in the destination runner's numbering. On `omp`,
use the old plugin offset to locate the source spans, not as the stored
coordinate. A summary that covers listed messages starts at the first native
entry of its surviving span and ends at the last. A summary wholly before the
reset is **detached**: store `start_message = end_message = 0` with both endpoint
ids empty. Keep its text and relative sequence before the mapped summaries.
It renders in the head, does not create a cut or stretch, and moves unchanged.
Its source messages aren't in the destination chat and cannot be expanded.

| Source table | Source key | Column rules |
|---|---|---|
| `compartments` | `id` (`session_id, sequence` is also unique) | Allocate `id`; translate `sequence` into the merged summary order, `start_message`, `end_message` through numbering, `start_message_id`, `end_message_id` through the row map, and `start_block_index`, `end_block_index` through the source part position map (otherwise `NULL`). Copy `title`, `content`, `p1`, `p2`, `p3`, `p4`, `importance`, `episode_type`, `p1_embedding`, `p1_embedding_model_id`, `legacy`, `created_at`; reset `rebase_status` to the destination default after translation. |
| `compartment_events` | `id` | Allocate `id`; translate `compartment_id` through the summary map. An event attached to an omitted summary is not imported; a previously unanchored event may retain a null reference. `at_compartment` is an index in the historian publication, not a transcript ordinal; copy it with `kind`, `created_at` and the event text in `fields_json`. Translate or remove any structured message/range anchors in `fields_json`; the table has no dedicated range columns. |
| `compartment_chunk_embeddings` | `id` (`compartment_id, model_id, window_index` is also unique) | Allocate `id`; translate `compartment_id`, `start_ordinal`, `end_ordinal` with the parent summary's numbering. Keep a detached summary's search embeddings with both ordinals `0`; they identify summary text, not a raw range. Copy `window_index`, `chunk_hash`, `model_id`, `dims`, `vector`, `created_at` for a kept window. `chunk_hash` identifies the bytes the vector embeds, not an id or ordinal. |
| `compartment_history_versions` | `session_id` | Reset `generation` to a new incarnation; carry `version`, `rewrite_version`, `seeded` without counting the copy's insert triggers as source history. The `compartments` insert trigger also creates/increments this row. |
| `compartment_score_revisions` | `id` | Allocate `id`; translate `compartment_id` and rederive `source_identity`, whose hash includes the old compartment id, session, sequence, and boundaries. Copy `old_importance`, `new_importance`, `rubric_version`, `prompt_hash`, `model`, `seed_ids`, `job_id`, `batch_id`, `attempt_id`, `completed_at`, `reason` as score provenance. The jobs and seeds are not imported as active work. |
| `compartment_score_selections` | `(session_id, sequence)` | Copy `sequence`, `origin`, `job_id`, `batch_id`, `attempt_id`; translate `compartment_id`, `revision_id`. Preserve the null revision of an undo; do not insert a publication without its mapped revision. Insert the mapped revision first: the append-only selection references `(revision_id, session_id, compartment_id)`. |
| `tags` | `id` (`session_id, tag_number` is also unique) | Allocate `id`; translate `tag_number` through `numbers` on the destination runner's message list for the resolved part. Translate `message_id` to the destination part key and `tool_owner_message_id` to the destination row for a tool tag, otherwise reset the latter to `NULL`. Copy `type`, `byte_size`, `token_count`, `input_token_count`, `reasoning_token_count`, `reasoning_byte_size`, `tool_name`, `input_byte_size`. Carry `status` and `drop_mode` adjusted for the queued drops applied in the view returned by `import.run`. Reset `entry_fingerprint` (a plugin part identity) to `NULL` and `caveman_depth` to `0`; the part's old compression is not replayed. |
| `session_meta_chunks` | `(session_id, column_name, chunk)` | Copy `column_name`; copy `chunk` and `body` only for bytes without source coordinates. Reassemble a collection before translating its message/part keys; write translated bytes as new chunks, not as whole source chunks with stale addresses. `chunk = '-1'` carries the storage-class marker, not a message ordinal. Reset unmappable collections to their defaults (see below). Collection-revision rows are generated by insert triggers; their ids are not copied. |
| `notes` (`type = 'session'`) | `id` | Allocate `id`; translate `anchor_ordinal` and the message/part in `anchor_block_id` (`message#block`), otherwise `NULL`. Copy `type`, `status`, `content`, `surface_condition`, `created_at`, `updated_at`, `last_checked_at`, `ready_at`, `ready_reason`, `compiled_provider`, `compiled_config`, `compiled_at`, `compile_status`, `compiled_check`, `manifest_json`, `check_hash`, `check_cron`, `check_version`, `check_status`, `check_failure_count`, `check_network_failure_count`, `check_quarantined_until`, `check_next_due_at`, `check_compiled_at`, `check_false_since_at`, `check_last_liveness_at`, `policy_version`. For a project note, do not carry a `session_id` that attributes it to the old chat; it is project-owned. |
| `message_history_fts` | FTS `rowid` | Allocate FTS `rowid`; translate `message_ordinal` and `message_id` to the destination row; copy `role` and `content` for its searchable text. |
| `message_fts_rowid_map` | `(session_id, message_ordinal)` | Translate `message_ordinal` and `fts_rowid` through the corresponding FTS insert; copy `message_time_ms`. Do not create a map row for omitted text. |
| `message_history_source` | `(session_id, message_id)` | Translate `message_id`, `message_ordinal`; copy `normalized_content_hash`, `role`, `updated_at` for unchanged searchable text. Copy `source_version` only when it still describes that text; reset it to an empty version for merged or reshaped text so reconciliation checks it again (as in `move_renumber/search_move.rs`). Recompute the hash and role if the text is combined. |
| `message_history_index` | `session_id` | Translate `last_indexed_ordinal`, `dirty_floor_ordinal` to native entries. On `omp`, derive the watermark from the contiguous copied prefix and recheck from the beginning if an existing dirty floor cannot be placed. Don't let a plugin watermark certify rows absent from the copied search index. Copy `updated_at`. |
| `session_meta` | `session_id` | Translate `session_id` and `harness`; see every other column below. |

The chunked collection layouts are listed in
`packages/plugin/src/features/magic-context/session-meta-collection-schema.ts`.
`trailing_blank_decisions`, `merged_reasoning_stripped_ids`,
`note_nudge_anchors`, `auto_search_hint_decisions`, `stale_reduce_stripped_ids`,
`stripped_placeholder_ids` and `processed_image_stripped_ids` contain
decisions attached to source message/part identities. Translate those
identities only when the corresponding decision is carried; otherwise reset
the entry (empty string, or `[]` for the nudge and auto-search collections).
`memory_block_ids` is an old rendered-head dependency and resets to `''`.

`session_projects` is written, not copied: `session_id`, `harness` and
`project_path` are the destination's values and `updated_at` is the import
time. `session_agent` is recorded by Setup, not the import. `pending_ops`
drives the first view's drops but isn't copied; neither are history stretches,
rescore jobs, other background work or plugin render caches.

### `session_meta` in detail

The primary key is `session_id` alone, even though the row has `harness`.
The runner's new `Durable` and first view are the authoritative state, not the
plugin's last served prompt. The source `counter`, in particular, is not the
runner `tag_checkpoint`, which comes from the numbered list or the effective
floor. The column groups below use the schema defaults, including nullable
markers, rather than replaying state from the old host.

| Group | Columns and rules |
|---|---|
| Identity | Translate `session_id`, `harness`. |
| Tagging and stripping | Reset `counter`, `tags_version`, `cleared_reasoning_through_tag`, `tool_reclaim_watermark`, `pi_stable_id_scheme`. |
| Cache, usage and scheduler | Reset `last_response_time`, `cache_ttl`, `last_context_percentage`, `last_input_tokens`, `detected_context_limit_provenance`, `observed_safe_input_tokens`, `cache_alert_sent`, `times_execute_threshold_reached`, `new_work_tokens`, `total_input_tokens`, `last_observed_model_key`, `last_usage_context_limit`, `system_prompt_tokens`, `conversation_tokens`, `tool_call_tokens`, `detected_context_limit`, `detected_context_limit_model_key`, `deferred_execute_state`, `served_prefix`, `held_release`, `system_prompt_hash`, `compaction_mode_record`, `is_subagent`. |
| Nudges, notes, synthetic todo | Reset `last_nudge_tokens`, `last_nudge_band`, `last_nudge_undropped`, `last_nudge_level`, `channel2_nudge_state`, `channel2_nudge_claimed_at`, `channel2_nudge_claim_token`, `nudge_anchor_message_id`, `nudge_anchor_text`, `sticky_turn_reminder_text`, `sticky_turn_reminder_message_id`, `note_nudge_trigger_pending`, `note_nudge_trigger_message_id`, `note_nudge_sticky_text`, `note_nudge_sticky_message_id`, `last_todo_state`, `todo_permission_denied`, `todo_synthetic_call_id`, `todo_synthetic_anchor_message_id`, `todo_synthetic_state_json`, `note_last_read_at`. |
| Historian, recovery and host markers | Reset `last_emergency_input_sample`, `last_transform_error`, `compartment_in_progress`, `historian_failure_count`, `historian_last_error`, `historian_last_failure_at`, `pending_compaction_marker_state`, `compaction_marker_target_end_message_id`, `pending_pi_compaction_marker_state`, `prior_boundary_ordinal`, `protected_tokens_effective`, `protected_tokens_pre_snapshot`, `protected_tail_policy_version`, `protected_tail_drain_window_started_at`, `protected_tail_drain_tokens`, `recovery_no_eligible_head_count`, `force_emergency_bypass_window_start`, `force_emergency_bypass_used`, `emergency_drain_active`, `historian_drain_failure_at`, `wrapup_in_progress_state`, `thinking_binding_recovery_target`, `compaction_marker_state`, `recomp_partial_range_start`, `recomp_partial_range_end`, `needs_emergency_recovery`, `emergency_recovery_origin`, `coordinate_generation`, `coordinate_rebase_notice`. |
| Render inputs and upgrade notices | Reset `memory_block_count`, `key_files`, `upgrade_reminded_at`, `upgrade_reminder_last_sent_at`, `upgrade_reminder_count`. |
| Frozen history head | Reset `cached_m0_score_selection_watermark`, `cached_m0_project_memory_epoch`, `cached_m0_workspace_fingerprint`, `cached_m0_project_user_profile_version`, `cached_m0_max_compartment_seq`, `cached_m0_max_memory_id`, `cached_m0_max_mutation_id`, `cached_m0_max_memory_mutation_id`, `cached_m0_project_docs_hash`, `cached_m0_materialized_at`, `cached_m0_session_facts_version`, `cached_m0_system_hash`, `cached_m0_tool_set_hash`, `cached_m0_model_key`, `cached_m0_project_identity`, `cached_m0_last_baseline_end_message_id`, `cached_m0_mural_hash`. |
| Inline legacy payloads (schema 95) | Reset `note_nudge_anchors`, `auto_search_hint_decisions`, `memory_block_cache`, `memory_block_ids`, `cached_m0_bytes`, `cached_m1_bytes`, `cached_m0_upgrade_state`, `stripped_placeholder_ids`, `stale_reduce_stripped_ids`, `processed_image_stripped_ids`, `merged_reasoning_stripped_ids`, `trailing_blank_decisions`, `cached_m0_mural_data_url`. These columns are removed from the snapshot by catch-up, not imported. |
