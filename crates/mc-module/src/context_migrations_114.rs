//! Migration 114: `session_agent`, which agent each chat belongs to, and the
//! one list of the fence that keeps a chat's rows from being written while
//! its retired agent's chats are deleted ([`crate::retire`]).
//!
//! The fence's triggers cost every live write of every chat (they nearly
//! double a worker pass's write time), for an event that happens a few
//! times a year, so they exist only from the first delete until the next
//! module start with no delete left unfinished: [`create_fence`] runs in
//! the transaction that marks a chat `deleting`, and [`settle`] at start
//! drops them, or restores them while a delete is unfinished. While they
//! exist they cover chats `deleting` and `deleted`, because a job that
//! started before a delete can still try to write after it finished. A test
//! fails when a table a retire deletes from is missing from [`FENCED`].

use rusqlite::{Connection, Transaction};

/// How a fenced table's rows name their chat. The fence engages only for
/// the rows the delete will really remove, which depends on how far the
/// delete reaches (`session_agent.reach`): 0 when another runner holds a
/// chat with the same harness and id, so the shared `context.db` rows stay;
/// 1 when only another harness holds the same id, so rows keyed by harness
/// go and rows keyed by the chat id alone stay; 2 when no other chat has
/// the id.
#[derive(Clone, Copy)]
pub(crate) enum Keyed {
    /// `session_id` and `harness`.
    Harness,
    /// `session_id` alone.
    Session,
    /// `session_id` and the writing agent (`memory_observations`): a row of
    /// the retired agent goes at any reach.
    SessionAndAgent,
    /// `source_session_id` alone.
    SourceSession,
    /// `publication_id` of one of the chat's publications.
    Publication,
    /// A link between a fact and a block of the chat's publications.
    FactLink,
}

/// The fenced tables at schema 114, with an extra row filter where only
/// some of a chat's rows are deleted (smart notes stay).
pub(crate) const FENCED: &[(&str, Keyed, &str)] = &[
    ("memory_fact_block_links", Keyed::FactLink, ""),
    ("memory_pending_facts", Keyed::Publication, ""),
    ("memory_fact_blocks", Keyed::Publication, ""),
    ("memory_activity_ledger", Keyed::Publication, ""),
    ("memory_stage_attempts", Keyed::Harness, ""),
    ("memory_check_attempts", Keyed::Harness, ""),
    ("memory_publications", Keyed::SourceSession, ""),
    ("memory_tool_proposals", Keyed::SourceSession, ""),
    ("message_fts_rowid_map", Keyed::Session, ""),
    ("message_history_source", Keyed::Harness, ""),
    ("message_history_index", Keyed::Harness, ""),
    ("synapse_batch_ledger", Keyed::Session, ""),
    ("embedding_measurement_corpus", Keyed::Session, ""),
    ("pending_ops", Keyed::Harness, ""),
    ("source_contents", Keyed::Harness, ""),
    ("tool_owner_backfill_state", Keyed::Session, ""),
    ("tags", Keyed::Harness, ""),
    ("session_meta_chunks", Keyed::Session, ""),
    ("session_meta_collection_revisions", Keyed::Session, ""),
    ("session_render_cache", Keyed::Session, ""),
    ("temporal_decisions", Keyed::Session, ""),
    ("session_replay_decisions", Keyed::Session, ""),
    ("session_meta", Keyed::Harness, ""),
    ("session_projects", Keyed::Harness, ""),
    ("compartment_chunk_embeddings", Keyed::Harness, ""),
    ("history_stretches", Keyed::Harness, ""),
    ("compartment_events", Keyed::Harness, ""),
    ("compartment_score_selections", Keyed::Session, ""),
    ("compartment_score_revisions", Keyed::Session, ""),
    ("compartments", Keyed::Harness, ""),
    ("compartment_history_versions", Keyed::Session, ""),
    ("compartment_state_lease", Keyed::Session, ""),
    ("compression_depth", Keyed::Harness, ""),
    ("session_facts", Keyed::Harness, ""),
    ("notes", Keyed::Harness, "NEW.type = 'session'"),
    ("recomp_compartments", Keyed::Harness, ""),
    ("recomp_facts", Keyed::Harness, ""),
    ("primer_candidates", Keyed::Harness, ""),
    ("memory_observations", Keyed::SessionAndAgent, ""),
    ("memory_agent_fragments", Keyed::Harness, ""),
    ("memory_applied_rows", Keyed::Harness, ""),
    ("memory_applied_snapshots", Keyed::Harness, ""),
    ("m0_mutation_log", Keyed::Session, ""),
    ("lkg_slots", Keyed::Session, ""),
    ("lkg_slot_chunks", Keyed::Session, ""),
    ("lkg_served_markers", Keyed::Session, ""),
    ("plugin_messages", Keyed::Session, ""),
    ("host_runner_entries", Keyed::Harness, ""),
    ("host_runner_ids", Keyed::Harness, ""),
    ("host_runner_views", Keyed::Harness, ""),
    ("host_runner_state", Keyed::Harness, ""),
    ("historian_runs", Keyed::Harness, ""),
    ("subagent_invocations", Keyed::Harness, ""),
    ("transform_decisions", Keyed::Harness, ""),
    ("pending_session_cleanup", Keyed::Harness, ""),
];

/// Tables a delete writes through its own triggers: deleting a tag rewrites
/// the chat's `session_meta` row, deleting a summary bumps its
/// `compartment_history_versions` row and deleting a metadata chunk bumps
/// its `session_meta_collection_revisions` row. Their fence drops those
/// writes as it drops any other, but does not count them, so a count above
/// zero always means some other writer reached a chat being deleted.
const UNCOUNTED: &[&str] = &[
    "session_meta",
    "compartment_history_versions",
    "session_meta_collection_revisions",
];

/// The name of the fence trigger on `table`.
pub(crate) fn fence_trigger(table: &str) -> String {
    format!("retire_fence_{table}")
}

/// The condition under which a new row of a table keyed `keyed` belongs to
/// a chat whose rows are being deleted, and the chat id expression the
/// count is kept under.
fn condition(keyed: Keyed) -> (String, String) {
    const DELETING: &str = "a.state IN ('deleting', 'deleted')";
    match keyed {
        Keyed::Harness => (
            format!(
                "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = NEW.session_id
                    AND a.harness = NEW.harness AND {DELETING} AND a.reach >= 1)"
            ),
            "NEW.session_id".into(),
        ),
        Keyed::Session => (
            format!(
                "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = NEW.session_id
                    AND {DELETING} AND a.reach = 2)"
            ),
            "NEW.session_id".into(),
        ),
        Keyed::SessionAndAgent => (
            format!(
                "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = NEW.session_id
                    AND {DELETING} AND (a.reach = 2 OR a.agent_id = NEW.agent_id))"
            ),
            "NEW.session_id".into(),
        ),
        Keyed::SourceSession => (
            format!(
                "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = NEW.source_session_id
                    AND {DELETING} AND a.reach = 2)"
            ),
            "NEW.source_session_id".into(),
        ),
        Keyed::Publication => {
            let chat = "(SELECT p.source_session_id FROM memory_publications p
                          WHERE p.publication_id = NEW.publication_id)";
            (
                format!(
                    "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = {chat}
                        AND {DELETING} AND a.reach = 2)"
                ),
                chat.into(),
            )
        }
        Keyed::FactLink => {
            let chat = "COALESCE(
                 (SELECT p.source_session_id FROM memory_pending_facts f
                    JOIN memory_publications p ON p.publication_id = f.publication_id
                   WHERE f.id = NEW.fact_id),
                 (SELECT p.source_session_id FROM memory_fact_blocks b
                    JOIN memory_publications p ON p.publication_id = b.publication_id
                   WHERE b.id = NEW.block_id))";
            (
                format!(
                    "EXISTS (SELECT 1 FROM session_agent a WHERE a.session = {chat}
                        AND {DELETING} AND a.reach = 2)"
                ),
                chat.into(),
            )
        }
    }
}

/// The fence on one table: a row written for a chat being deleted is
/// dropped (`RAISE(IGNORE)` skips that row and keeps the rest of the
/// writer's transaction), and counted on the chat's `session_agent` row.
pub(crate) fn fence_sql(table: &str, keyed: Keyed, filter: &str) -> String {
    let (deleting, chat) = condition(keyed);
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!("{filter} AND ")
    };
    let count = if UNCOUNTED.contains(&table) {
        String::new()
    } else {
        format!(
            "UPDATE session_agent SET fenced_writes = fenced_writes + 1
              WHERE session = {chat} AND state IN ('deleting', 'deleted');"
        )
    };
    format!(
        "CREATE TRIGGER IF NOT EXISTS {trigger} BEFORE INSERT ON {table}
         WHEN {filter}{deleting}
         BEGIN {count} SELECT RAISE(IGNORE); END;",
        trigger = fence_trigger(table),
    )
}

/// The classification queue keeps a chat's rows (they are about project
/// memories) but not their chat excerpt: one written for a chat being
/// deleted is cleared as it lands.
pub(crate) const EXCERPT_FENCE: &[(&str, &str)] = &[
    (
        "retire_fence_excerpt_insert",
        "AFTER INSERT ON memory_classification_items",
    ),
    (
        "retire_fence_excerpt_update",
        "AFTER UPDATE OF excerpt ON memory_classification_items",
    ),
];

fn excerpt_fence_sql(name: &str, on: &str) -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS {name} {on}
         WHEN NEW.excerpt IS NOT NULL AND EXISTS (SELECT 1 FROM session_agent a
              WHERE a.session = NEW.source_session_id AND a.state IN ('deleting', 'deleted')
                AND a.reach = 2)
         BEGIN
             UPDATE session_agent SET fenced_writes = fenced_writes + 1
              WHERE session = NEW.source_session_id AND state IN ('deleting', 'deleted');
             UPDATE memory_classification_items SET excerpt = NULL WHERE rowid = NEW.rowid;
         END;"
    )
}

/// `session_agent`, its indexes, and this store's random retire id, which
/// the one-time attribution pass records its completion under, so a store
/// rolled back and upgraded again runs the pass again. The fence is not
/// created here ([`create_fence`]).
pub(crate) fn session_agent_114(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE session_agent (
             runner TEXT NOT NULL,
             harness TEXT NOT NULL,
             session TEXT NOT NULL,
             agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
             -- A record only: every chat of a retired agent is deleted
             -- whatever its role, and no code decides anything by it.
             role TEXT NOT NULL CHECK (role IN ('head', 'delegated')),
             first_seen_at INTEGER NOT NULL,
             -- When a check first saw the agent retired, for people to read;
             -- the proof itself is kept in memory on a monotonic clock.
             gone_seen_at INTEGER,
             -- recorded: the chat belongs to the agent. deleting: its rows
             -- are being deleted and nothing writes or serves for it.
             -- deleted: its rows are gone; the row stays, ids only, so the
             -- chat is never recorded for an agent again.
             state TEXT NOT NULL DEFAULT 'recorded'
                 CHECK (state IN ('recorded', 'deleting', 'deleted')),
             state_at INTEGER,
             -- How far the delete reaches: 0 own state only, 1 rows keyed by
             -- harness too, 2 rows keyed by the chat id alone too.
             reach INTEGER NOT NULL DEFAULT 0 CHECK (reach IN (0, 1, 2)),
             -- Rows the fence dropped while the chat was being deleted.
             fenced_writes INTEGER NOT NULL DEFAULT 0,
             -- 0 for a row a move brought, until the chat's first Setup
             -- here confirms or corrects its agent; 1 otherwise.
             confirmed INTEGER NOT NULL DEFAULT 1 CHECK (confirmed IN (0, 1)),
             PRIMARY KEY (runner, harness, session)
         );
         CREATE INDEX idx_session_agent_agent_id ON session_agent (agent_id);
         CREATE INDEX idx_session_agent_session ON session_agent (session, harness);
         INSERT OR REPLACE INTO schema_migrations_meta (key, value)
             VALUES ('retire_store_id', lower(hex(randomblob(16))));",
    )
}

/// Create the fence's triggers that are missing, in the caller's
/// transaction.
pub(crate) fn create_fence(conn: &Connection) -> rusqlite::Result<()> {
    for (table, keyed, filter) in FENCED {
        conn.execute_batch(&fence_sql(table, *keyed, filter))?;
    }
    for (name, on) in EXCERPT_FENCE {
        conn.execute_batch(&excerpt_fence_sql(name, on))?;
    }
    Ok(())
}

/// Drop every trigger of the fence that exists.
pub(crate) fn drop_fence(conn: &Connection) -> rusqlite::Result<()> {
    for name in triggers() {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{name}\""))?;
    }
    Ok(())
}

/// The fence's triggers the store does not have.
pub(crate) fn missing_fence(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut missing = Vec::new();
    for name in triggers() {
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'trigger' AND name = ?1)",
            [&name],
            |row| row.get(0),
        )?;
        if !present {
            missing.push(name);
        }
    }
    Ok(missing)
}

/// What [`settle`] did at start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fence {
    /// No delete is unfinished: the fence is gone.
    Dropped,
    /// A delete is unfinished: the fence is complete.
    Kept,
}

/// At module start, before anything writes: with no chat `deleting`, drop
/// the fence; with one, make sure every trigger exists (a restored or
/// edited store must not leave a chat being deleted unfenced). Never
/// called by a process that may still run jobs from before a delete.
pub(crate) fn settle(conn: &mut Connection) -> rusqlite::Result<Fence> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let deleting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_agent WHERE state = 'deleting')",
        [],
        |row| row.get(0),
    )?;
    let fence = if deleting {
        let missing = missing_fence(&tx)?;
        if !missing.is_empty() {
            tracing::warn!(
                missing = missing.len(),
                "ck-mc: retire: a chat is being deleted but the store lacks part of the fence; it is restored"
            );
        }
        create_fence(&tx)?;
        Fence::Kept
    } else {
        drop_fence(&tx)?;
        Fence::Dropped
    };
    tx.commit()?;
    Ok(fence)
}

/// The names of every trigger of the fence.
pub(crate) fn triggers() -> Vec<String> {
    FENCED
        .iter()
        .map(|(table, ..)| fence_trigger(table))
        .chain(EXCERPT_FENCE.iter().map(|(name, _)| (*name).to_owned()))
        .collect()
}
