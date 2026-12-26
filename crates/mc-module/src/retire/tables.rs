//! Which `mc.db` rows a retired agent's session takes with it, table by
//! table, and which stay.
//!
//! The rule: text taken from the chat that has not become project property
//! goes; what the project owns stays. Memories of every level, promoted
//! primers, smart notes and the project memory's own decision record stay,
//! even when they name the session that wrote them; that id then points at
//! nothing. Everything else keyed by the session goes: summaries and their
//! derived rows, the message search index, session notes, tags and per-session
//! state, the summarizer's publications and facts (in any state), candidates
//! not yet promoted, observations about the person, run records.
//!
//! [`DELETED`] is the order rows are deleted in. Triggers decide part of it:
//! deleting a tag rewrites the session's `session_meta` row, deleting a
//! summary bumps `compartment_history_versions`, and deleting a metadata chunk
//! bumps `session_meta_collection_revisions`, so each of those tables comes
//! after the table whose trigger writes it. Publications come after the rows
//! that hang off them, since those are found through them.
//!
//! [`IMPORT_SCRUB`] lists the import tables, which are keyed for retirement
//! by the destination chat rather than the legacy source in their primary key.
//!
//! The delete touches only inventoried tables. A table in a store that
//! this build does not create, whatever its columns, stops a retire: the
//! chat is left stored ([`super::decide::unknown_tables_in`], by exact name
//! against the schema inventory). A table this build creates with a column
//! that names a chat fails a test until it is named here with its reason.

/// How the chat's rows of a table are found. The chat id alone decides,
/// under every harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// `session_id`, in a table with a `harness` column (which tells the
    /// retire under which harnesses the chat is held), and this extra filter
    /// when not empty.
    Harness(&'static str),
    /// `session_id`, in a table with no harness column.
    Session,
    /// The full-text message index, through its rowid map, a page at a time.
    /// It and the other tables of [`crate::storage_name::TABLES`] hold the
    /// chat's rows under its storage name.
    /// Each full-text row goes with its map row in the same transaction.
    MessageText,
    /// A publication of the session: `source_session_id`.
    Publication,
    /// A row of one of the session's publications, by `publication_id`.
    OfPublication,
    /// A link between a fact and a block of the session's publications.
    FactLink,
    /// `source_session_id` alone.
    SourceSession,
}

/// One table whose session rows a retire deletes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deleted {
    pub name: &'static str,
    pub scope: Scope,
    /// Whether every row the chat has in the table goes.
    pub rows: ChatRows,
    /// Why the rows go. Only the tests read it: it is the list's record.
    #[cfg_attr(not(test), allow(dead_code))]
    pub reason: &'static str,
}

/// Whether a delete removes every row a chat has in a table and writes no
/// other row there. A store is accepted with columns this build does not
/// know only in such a table, since the text such a column holds goes with
/// its row ([`super::decide::unknown_tables_in`]). Where a row can stay (a
/// conditional scope, a row other chats share, or another chat's row the
/// delete edits to remove a copy of this chat's text), an unknown column
/// could keep the chat's text in a row that stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatRows {
    /// Every row of the chat goes, and no other row is written.
    AllGo,
    /// A row the chat's text can be in stays.
    SomeStay,
}

/// One table that holds a reference to a session, or to a deleted row, and
/// keeps its rows.
#[derive(Clone, Copy, Debug)]
#[cfg(test)]
pub(crate) struct Kept {
    pub name: &'static str,
    /// Why the rows stay. Only the tests read it: it is the list's record.
    #[cfg_attr(not(test), allow(dead_code))]
    pub reason: &'static str,
}

const STATE: &str = "per-session state of the session";
const HOST: &str = "a standalone plugin host's per-session transform state";
const SEARCH: &str = "the session's rows of the message search index";
const RUNS: &str = "run records of the session";
const SUMMARY: &str = "the session's summaries and rows derived from them";
const SECOND_TURN: &str =
    "the summarizer's publications and facts taken from the chat; a fact that became a memory lives on as that memory";

const fn deleted(
    name: &'static str,
    scope: Scope,
    rows: ChatRows,
    reason: &'static str,
) -> Deleted {
    Deleted {
        name,
        scope,
        rows,
        reason,
    }
}

/// The table that says under which earlier name a chat's rows of the four
/// message tables are stored ([`crate::storage_name`]).
pub(crate) const STORAGE_NAMES: &str = "chat_storage_names";

const H: Scope = Scope::Harness("");
const S: Scope = Scope::Session;
const ALL: ChatRows = ChatRows::AllGo;
const SOME_STAY: ChatRows = ChatRows::SomeStay;

/// The tables of the inventory's `deleted` class that are not in
/// [`DELETED`], as `(store, table, rows)`: the full-text index's own shadow
/// tables, which FTS5 changes when the index's rows go, and `sessions.db`'s
/// tables, which `Store::clear_session` empties for each of the chat's
/// `(runner, harness)` holders.
pub(crate) const DELETED_ELSEWHERE: &[(&str, &str, ChatRows)] = &[
    // The trigger on compartments removes the indexed row and its postings.
    ("context", "compartments_fts", ALL),
    ("context", "compartments_fts_docsize", ALL),
    ("context", "compartments_fts_data", SOME_STAY),
    ("context", "compartments_fts_idx", SOME_STAY),
    // One row per indexed message: the chat's go.
    ("context", "message_history_fts_content", ALL),
    ("context", "message_history_fts_docsize", ALL),
    // Index segments shared by every chat's messages: rewritten, kept.
    ("context", "message_history_fts_data", SOME_STAY),
    ("context", "message_history_fts_idx", SOME_STAY),
    ("sessions", "app_read_headers", ALL),
    ("sessions", "app_read_message_index", ALL),
    ("sessions", "app_read_messages", ALL),
    ("sessions", "head_murals", ALL),
    ("sessions", "memory_contexts", ALL),
    ("sessions", "sessions", ALL),
    ("sessions", "state_text_refs", ALL),
    // A text another chat still refers to stays.
    ("sessions", "state_texts", SOME_STAY),
    // Only in a store that had a saved state it could not decode.
    ("sessions", "unreadable_states", ALL),
    ("sessions", "view_decisions", ALL),
];

/// Whether the delete removes every row a chat has in `table` of `store`
/// (`context` or `sessions`), as [`DELETED`] or [`DELETED_ELSEWHERE`]
/// declares it. A table neither declares is not.
pub(crate) fn all_rows_go(store: &str, table: &str) -> bool {
    let declared = if store == "context" {
        DELETED
            .iter()
            .find(|one| one.name == table)
            .map(|one| one.rows)
    } else {
        None
    };
    declared
        .or_else(|| {
            DELETED_ELSEWHERE
                .iter()
                .find(|(s, t, _)| *s == store && *t == table)
                .map(|(_, _, rows)| *rows)
        })
        .is_some_and(|rows| rows == ChatRows::AllGo)
}

/// The tables a retire deletes the session's rows from, in deletion order.
pub(crate) const DELETED: &[Deleted] = &[
    // Children of the session's publications first: they are found through
    // the publications.
    deleted("memory_fact_block_links", Scope::FactLink, ALL, SECOND_TURN),
    deleted("memory_pending_facts", Scope::OfPublication, ALL, SECOND_TURN),
    deleted("memory_fact_blocks", Scope::OfPublication, ALL, SECOND_TURN),
    deleted("memory_activity_ledger", Scope::OfPublication, ALL, SECOND_TURN),
    // Some rows stay: the scrub edits other chats' rows here (their
    // copies of this chat's facts), and an unknown column of such a row
    // could keep a copy the scrub cannot clear.
    deleted("memory_stage_attempts", H, SOME_STAY, SECOND_TURN),
    deleted("memory_check_attempts", H, SOME_STAY, SECOND_TURN),
    deleted("memory_publications", Scope::Publication, ALL, SECOND_TURN),
    deleted("memory_tool_proposals", Scope::SourceSession, ALL, "proposals against project memory from the chat; a leftover of an older plugin line that nothing writes, reads or decides today"),
    deleted("message_history_fts", Scope::MessageText, ALL, SEARCH),
    deleted("message_fts_rowid_map", S, ALL, SEARCH),
    deleted("message_history_source", H, ALL, SEARCH),
    deleted("message_history_index", H, ALL, SEARCH),
    deleted("synapse_batch_ledger", S, ALL, SEARCH),
    deleted("embedding_measurement_corpus", S, ALL, SEARCH),
    deleted("pending_ops", H, ALL, HOST),
    deleted("source_contents", H, ALL, HOST),
    deleted("tool_owner_backfill_state", S, ALL, HOST),
    // Before session_meta: deleting a tag rewrites the session's meta row.
    deleted("tags", H, ALL, "the session's tags and pending drops"),
    deleted("session_meta_chunks", S, ALL, HOST),
    deleted("session_meta_collection_revisions", S, ALL, HOST),
    deleted("session_render_cache", S, ALL, HOST),
    deleted("temporal_decisions", S, ALL, HOST),
    deleted("session_replay_decisions", S, ALL, HOST),
    deleted("session_meta", H, ALL, HOST),
    deleted("session_projects", H, ALL, STATE),
    deleted("compartment_chunk_embeddings", H, ALL, SUMMARY),
    deleted("history_stretches", H, ALL, SUMMARY),
    deleted("compartment_events", H, ALL, SUMMARY),
    deleted("compartment_score_selections", S, ALL, SUMMARY),
    deleted("compartment_score_revisions", S, ALL, SUMMARY),
    deleted("compartments", H, ALL, SUMMARY),
    // After compartments: deleting a summary bumps this counter.
    deleted("compartment_history_versions", S, ALL, SUMMARY),
    deleted("compartment_state_lease", S, ALL, SUMMARY),
    deleted("compression_depth", H, ALL, HOST),
    deleted(crate::moved_numbers::TABLE, H, ALL, "what memory and note numbers meant to the chat before it moved to this computer"),
    deleted("session_facts", H, ALL, "the session's facts that wait for the summarizer"),
    deleted("notes", Scope::Harness("type = 'session'"), SOME_STAY, "session notes; smart notes (type 'smart') belong to the project and stay"),
    deleted("recomp_compartments", H, ALL, SUMMARY),
    deleted("recomp_facts", H, ALL, SUMMARY),
    deleted("primer_candidates", H, ALL, "questions taken from the chat that are not yet promoted primers"),
    deleted("memory_observations", Scope::Session, ALL, "what the summarizer noticed about the person, read by the review or not; the user memories made from it stay. The replica sends each delete to the user's other computers, whose copies carry no session id"),
    deleted("memory_agent_fragments", H, ALL, STATE),
    deleted("memory_applied_rows", H, ALL, STATE),
    deleted("memory_applied_snapshots", H, ALL, STATE),
    deleted("m0_mutation_log", S, ALL, HOST),
    deleted("lkg_slots", S, ALL, HOST),
    deleted("lkg_slot_chunks", S, ALL, HOST),
    deleted("lkg_served_markers", S, ALL, HOST),
    deleted("plugin_messages", S, ALL, HOST),
    // Tables of the first plugin versions that real stores still carry and
    // no migration creates now (the inventory's historic section). Present
    // only in stores that lived through those versions.
    deleted("recalls", S, ALL, "originals of the chat's messages recalled by the first plugin versions; no current migration creates or drops the table"),
    deleted("session_notes", S, ALL, "the chat's notes as the first plugin versions kept them; migration 1 moved them into notes, and versions until late April 2026 recreated the table empty"),
    deleted("host_runner_entries", H, ALL, HOST),
    deleted("host_runner_ids", H, ALL, HOST),
    deleted("host_runner_views", H, ALL, HOST),
    deleted("host_runner_state", H, ALL, HOST),
    deleted("historian_runs", H, ALL, RUNS),
    deleted("subagent_invocations", H, ALL, RUNS),
    deleted("transform_decisions", H, ALL, RUNS),
    deleted("pending_session_cleanup", H, ALL, "a queued cleanup of the session, which this deletion does"),
    // Last: until then a delete that starts again finds the chat's rows of
    // the message tables through it.
    deleted(STORAGE_NAMES, H, ALL, "where the session's message search rows are stored"),
];

pub(crate) struct ImportScrub {
    pub table: &'static str,
    pub action: ImportAction,
}

pub(crate) enum ImportAction {
    Delete,
    Tombstone { payload: &'static [&'static str] },
}

/// Scrub by `destination_session`. Project replies have no destination and
/// stay; chat records keep their source and destination identities until the
/// same legacy chat is imported again, so that a late repeat of the first
/// import cannot bring the deleted chat back.
pub(crate) const IMPORT_SCRUB: &[ImportScrub] = &[
    ImportScrub {
        table: "mc_import_replies",
        action: ImportAction::Delete,
    },
    ImportScrub {
        table: "mc_import_records",
        action: ImportAction::Tombstone {
            payload: &[
                "import_id",
                "agent_id",
                "session_ref",
                "list_checksum",
                "request_digest",
                "durable",
                "reply",
                "completed_at_ms",
            ],
        },
    },
];

/// Who started each chat. Retire and project removal keep every row: it is
/// identity evidence, not chat content. Only `chat.erase` of a delegated
/// chat deletes its stamp (see `delete_overwriting`).
pub(crate) const STAMP_TABLE: &str = "session_agent";

impl ImportScrub {
    /// The condition that holds for a row this scrub has finished: a
    /// tombstone that keeps only the source and destination identities.
    /// `None` for a table whose rows the scrub deletes. Column names get
    /// `prefix` (such as `"r."`) so the condition fits an aliased query.
    pub(crate) fn tombstone_sql(&self, prefix: &str) -> Option<String> {
        let ImportAction::Tombstone { payload } = self.action else {
            return None;
        };
        let mut sql = format!("{prefix}state = 'retired'");
        for column in payload {
            sql.push_str(&format!(" AND {prefix}{column} IS NULL"));
        }
        Some(sql)
    }
}

/// Identity evidence: the rows a finished retire keeps of a chat on purpose.
/// The stamp in [`STAMP_TABLE`] records who started the chat, and a finished
/// [`IMPORT_SCRUB`] tombstone says which legacy chat it came from. Each entry
/// is a table and the SQL condition (columns prefixed with `prefix`) that
/// selects its evidence rows. Anything else a chat still has is content.
pub(crate) fn identity_evidence(prefix: &str) -> Vec<(&'static str, String)> {
    std::iter::once((STAMP_TABLE, "1".to_owned()))
        .chain(
            IMPORT_SCRUB
                .iter()
                .filter_map(|step| Some((step.table, step.tombstone_sql(prefix)?))),
        )
        .collect()
}

/// Tables that refer to a session or to a deleted row and keep their rows.
/// The record of why each stays; the tests hold the schema to it.
#[cfg(test)]
pub(crate) const KEPT: &[Kept] = &[
    Kept {
        name: "memories",
        reason: "project memories of every level; source_session_id and source_agent_id are ids, no chat text",
    },
    Kept {
        name: "memory_classification_items",
        reason: "the queue that scores a saved project memory; the session's rows keep their place and lose only their chat excerpt",
    },
    Kept {
        name: "memory_decision_receipts",
        reason: "the project memory's record of the decisions applied to it",
    },
    Kept {
        name: "migration_pending",
        reason: "a plugin host's journal of an offline move on this machine",
    },
    Kept {
        name: "primers",
        reason: "promoted primers are project property; their source ids then point at nothing",
    },
];
