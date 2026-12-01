//! Which `context.db` rows a retired agent's session takes with it, table by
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
//! The delete touches these tables and no others. A table in the schema
//! with a column that names a chat that no list here names stops a retire:
//! the chat is left stored ([`super::decide::unknown_tables`]), and a test
//! fails until the table is named here with its reason.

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
    /// Why the rows go. Only the tests read it: it is the list's record.
    #[cfg_attr(not(test), allow(dead_code))]
    pub reason: &'static str,
}

/// One table that holds a reference to a session, or to a deleted row, and
/// keeps its rows.
#[derive(Clone, Copy, Debug)]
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

const fn deleted(name: &'static str, scope: Scope, reason: &'static str) -> Deleted {
    Deleted {
        name,
        scope,
        reason,
    }
}

const H: Scope = Scope::Harness("");
const S: Scope = Scope::Session;

/// The tables a retire deletes the session's rows from, in deletion order.
pub(crate) const DELETED: &[Deleted] = &[
    // Children of the session's publications first: they are found through
    // the publications.
    deleted("memory_fact_block_links", Scope::FactLink, SECOND_TURN),
    deleted("memory_pending_facts", Scope::OfPublication, SECOND_TURN),
    deleted("memory_fact_blocks", Scope::OfPublication, SECOND_TURN),
    deleted("memory_activity_ledger", Scope::OfPublication, SECOND_TURN),
    deleted("memory_stage_attempts", H, SECOND_TURN),
    deleted("memory_check_attempts", H, SECOND_TURN),
    deleted("memory_publications", Scope::Publication, SECOND_TURN),
    deleted(
        "memory_tool_proposals",
        Scope::SourceSession,
        "proposals against project memory from the chat; a leftover of an older plugin line that nothing writes, reads or decides today",
    ),
    deleted("message_history_fts", Scope::MessageText, SEARCH),
    deleted("message_fts_rowid_map", S, SEARCH),
    deleted("message_history_source", H, SEARCH),
    deleted("message_history_index", H, SEARCH),
    deleted("synapse_batch_ledger", S, SEARCH),
    deleted("embedding_measurement_corpus", S, SEARCH),
    deleted("pending_ops", H, HOST),
    deleted("source_contents", H, HOST),
    deleted("tool_owner_backfill_state", S, HOST),
    // Before session_meta: deleting a tag rewrites the session's meta row.
    deleted("tags", H, "the session's tags and pending drops"),
    deleted("session_meta_chunks", S, HOST),
    deleted("session_meta_collection_revisions", S, HOST),
    deleted("session_render_cache", S, HOST),
    deleted("temporal_decisions", S, HOST),
    deleted("session_replay_decisions", S, HOST),
    deleted("session_meta", H, HOST),
    deleted("session_projects", H, STATE),
    deleted("compartment_chunk_embeddings", H, SUMMARY),
    deleted("history_stretches", H, SUMMARY),
    deleted("compartment_events", H, SUMMARY),
    deleted("compartment_score_selections", S, SUMMARY),
    deleted("compartment_score_revisions", S, SUMMARY),
    deleted("compartments", H, SUMMARY),
    // After compartments: deleting a summary bumps this counter.
    deleted("compartment_history_versions", S, SUMMARY),
    deleted("compartment_state_lease", S, SUMMARY),
    deleted("compression_depth", H, HOST),
    deleted(
        "session_facts",
        H,
        "the session's facts that wait for the summarizer",
    ),
    deleted(
        "notes",
        Scope::Harness("type = 'session'"),
        "session notes; smart notes (type 'smart') belong to the project and stay",
    ),
    deleted("recomp_compartments", H, SUMMARY),
    deleted("recomp_facts", H, SUMMARY),
    deleted(
        "primer_candidates",
        H,
        "questions taken from the chat that are not yet promoted primers",
    ),
    deleted(
        "memory_observations",
        Scope::Session,
        "what the summarizer noticed about the person, read by the review or not; the user memories made from it stay. The replica sends each delete to the user's other computers, whose copies carry no session id",
    ),
    deleted("memory_agent_fragments", H, STATE),
    deleted("memory_applied_rows", H, STATE),
    deleted("memory_applied_snapshots", H, STATE),
    deleted("m0_mutation_log", S, HOST),
    deleted("lkg_slots", S, HOST),
    deleted("lkg_slot_chunks", S, HOST),
    deleted("lkg_served_markers", S, HOST),
    deleted("plugin_messages", S, HOST),
    deleted("host_runner_entries", H, HOST),
    deleted("host_runner_ids", H, HOST),
    deleted("host_runner_views", H, HOST),
    deleted("host_runner_state", H, HOST),
    deleted("historian_runs", H, RUNS),
    deleted("subagent_invocations", H, RUNS),
    deleted("transform_decisions", H, RUNS),
    deleted(
        "pending_session_cleanup",
        H,
        "a queued cleanup of the session, which this deletion does",
    ),
];

/// Tables that refer to a session or to a deleted row and keep their rows.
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

/// Tables with a column that names a chat that are neither deleted from nor
/// kept as project property, because the retire owns them or handles them
/// apart.
pub(crate) const OTHER: &[Kept] = &[
    Kept {
        name: "session_agent",
        reason: "the retire's own record of the agent each chat was stamped for; ids only",
    },
    Kept {
        name: "retire_chats",
        reason: "the retire's own record of what it decided for a chat id; ids only",
    },
    Kept {
        name: "rescore_items",
        reason: "the summary rescore's items; the chat's go with its rescore records (retire/rescore.rs)",
    },
    Kept {
        name: "message_history_orphan_sweep",
        reason: "a global sweep cursor that may name a chat id; no chat text",
    },
    Kept {
        name: "message_time_backfill_state",
        reason: "a global backfill cursor that may name a chat id; no chat text",
    },
];
