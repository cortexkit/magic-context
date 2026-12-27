//! Migration 114: `session_agent`, the agent each chat was started under,
//! as its Setup named it; `retire_chats`, what a retire decided for a chat
//! id; `retire_refs`, moved chats Entorhinal lists that hold nothing here;
//! and the one list of the fence that keeps a chat's rows from being written while a
//! retire deletes it ([`crate::retire`]).
//!
//! The fence's triggers cost every live write of every chat (they nearly
//! double a worker pass's write time), for an event that happens a few
//! times a year, so they exist only from the first delete until the next
//! module start with no delete left unfinished: [`create_fence`] runs in
//! the transaction that marks a chat `deleting`, and [`settle`] at start
//! drops them, or restores them while a delete is unfinished. While they
//! exist they cover chats `deleting`, `deleted` and `parked`, because a job that
//! started before a delete can still try to write after it finished. A test
//! fails when a table a retire deletes from is missing from [`FENCED`].

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, OptionalExtension, Transaction};

/// The states in which a chat id is closed on this computer: a retire is
/// deleting it, deleted it, or parked its delete. This is the one place the
/// list is written: every query that must leave closed chats out builds its
/// condition with [`closed_sql`] or [`CLOSED_STATES`], and a test fails on any
/// other query that spells the states itself. A parked chat counts as closed
/// because part of its data may still be stored, and none of it may reach a
/// model or a kept memory again.
pub(crate) const CLOSED_STATES: &str = "('deleting', 'deleted', 'parked')";

/// An SQL condition that holds when the chat id in `column` is closed.
pub(crate) fn closed_sql(column: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM retire_chats retire_closed WHERE retire_closed.session = {column} AND retire_closed.state IN {CLOSED_STATES})"
    )
}

/// Whether a retire has closed a chat in this process since it started:
/// set when a delete raises the fence or a start keeps it for an unfinished
/// delete, cleared only by a start with no delete unfinished. A parked
/// delete takes the fence down but leaves this set, because an index call
/// that was already running for the parked chat must still find it closed.
/// While it is clear the message indexer makes no retire statement at all,
/// so indexing costs nothing extra when nobody is retired.
pub(crate) static RETIRE_SEEN: AtomicBool = AtomicBool::new(false);

/// Record whether a retire has closed a chat in this process since start.
pub(crate) fn retire_seen(seen: bool) {
    RETIRE_SEEN.store(seen, Ordering::SeqCst);
}

/// How a fenced table's rows name their chat. The fence is keyed by the
/// chat id alone, across every runner and harness, as a retire is.
#[derive(Clone, Copy)]
pub(crate) enum Keyed {
    /// `session_id` (with or without a harness column).
    Session,
    /// `session_id` of a message table, which holds the name the chat's rows
    /// are stored under ([`crate::storage_name`]).
    Stored,
    /// `source_session_id`.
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
    ("memory_stage_attempts", Keyed::Session, ""),
    ("memory_check_attempts", Keyed::Session, ""),
    ("memory_publications", Keyed::SourceSession, ""),
    ("memory_tool_proposals", Keyed::SourceSession, ""),
    // These two are written once per message by the bulk indexer with an
    // UPSERT. A BEFORE INSERT trigger on an upsert table costs about 180 us
    // per row: measured on a release build, 100,000 messages index in about
    // 19 s while the fence stands against about 1.5 s without it, and each
    // of these two triggers alone accounts for it (message_history_index,
    // written once per batch, adds nothing). It is not statement
    // compilation (the statements are cached) nor temp storage
    // (temp_store=MEMORY changes nothing); which internal step costs it is
    // not identified. The cost is accepted because it applies only from a
    // retire until the next start. Measure before adding a per-row trigger
    // to another upsert table.
    ("message_fts_rowid_map", Keyed::Stored, ""),
    ("message_history_source", Keyed::Stored, ""),
    ("message_history_index", Keyed::Session, ""),
    ("synapse_batch_ledger", Keyed::Session, ""),
    ("embedding_measurement_corpus", Keyed::Session, ""),
    ("pending_ops", Keyed::Session, ""),
    ("source_contents", Keyed::Session, ""),
    ("tool_owner_backfill_state", Keyed::Session, ""),
    ("tags", Keyed::Stored, ""),
    ("session_meta_chunks", Keyed::Session, ""),
    ("session_meta_collection_revisions", Keyed::Session, ""),
    ("session_render_cache", Keyed::Session, ""),
    ("temporal_decisions", Keyed::Session, ""),
    ("session_replay_decisions", Keyed::Session, ""),
    ("session_meta", Keyed::Session, ""),
    ("session_projects", Keyed::Session, ""),
    ("compartment_chunk_embeddings", Keyed::Session, ""),
    ("history_stretches", Keyed::Session, ""),
    ("compartment_events", Keyed::Session, ""),
    ("compartment_score_selections", Keyed::Session, ""),
    ("compartment_score_revisions", Keyed::Session, ""),
    ("compartments", Keyed::Session, ""),
    ("compartment_history_versions", Keyed::Session, ""),
    ("compartment_state_lease", Keyed::Session, ""),
    ("compression_depth", Keyed::Session, ""),
    ("session_facts", Keyed::Session, ""),
    ("notes", Keyed::Session, "NEW.type = 'session'"),
    ("recomp_compartments", Keyed::Session, ""),
    ("recomp_facts", Keyed::Session, ""),
    ("primer_candidates", Keyed::Session, ""),
    ("memory_observations", Keyed::Session, ""),
    ("memory_agent_fragments", Keyed::Session, ""),
    ("memory_applied_rows", Keyed::Session, ""),
    ("memory_applied_snapshots", Keyed::Session, ""),
    ("m0_mutation_log", Keyed::Session, ""),
    ("lkg_slots", Keyed::Session, ""),
    ("lkg_slot_chunks", Keyed::Session, ""),
    ("lkg_served_markers", Keyed::Session, ""),
    ("plugin_messages", Keyed::Session, ""),
    ("host_runner_entries", Keyed::Session, ""),
    ("host_runner_ids", Keyed::Session, ""),
    ("host_runner_views", Keyed::Session, ""),
    ("host_runner_state", Keyed::Session, ""),
    ("historian_runs", Keyed::Session, ""),
    ("subagent_invocations", Keyed::Session, ""),
    ("transform_decisions", Keyed::Session, ""),
    ("pending_session_cleanup", Keyed::Session, ""),
    (crate::moved_numbers::TABLE, Keyed::Session, ""),
    (crate::storage_name::STORAGE_NAMES, Keyed::Session, ""),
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

/// The chat a message table's row belongs to now.
macro_rules! stored_chat {
    ($row:literal) => {
        concat!(
            "COALESCE((SELECT s.session_id FROM chat_storage_names s WHERE s.storage_session_id = ",
            $row,
            ".session_id LIMIT 1), ",
            $row,
            ".session_id)"
        )
    };
}

/// The chat id expression of a new row of a table keyed `keyed`.
fn chat(keyed: Keyed) -> &'static str {
    match keyed {
        Keyed::Session => "NEW.session_id",
        // A name a switch left behind can be closed while its rows, stored
        // for the chat that went on, still grow.
        Keyed::Stored => stored_chat!("NEW"),
        Keyed::SourceSession => "NEW.source_session_id",
        Keyed::Publication => {
            "(SELECT p.source_session_id FROM memory_publications p
               WHERE p.publication_id = NEW.publication_id)"
        }
        Keyed::FactLink => {
            "COALESCE(
                 (SELECT p.source_session_id FROM memory_pending_facts f
                    JOIN memory_publications p ON p.publication_id = f.publication_id
                   WHERE f.id = NEW.fact_id),
                 (SELECT p.source_session_id FROM memory_fact_blocks b
                    JOIN memory_publications p ON p.publication_id = b.publication_id
                   WHERE b.id = NEW.block_id))"
        }
    }
}

/// The fence on one table: a row written for a chat being deleted is
/// dropped (`RAISE(IGNORE)` skips that row and keeps the rest of the
/// writer's transaction), and counted on the chat's `retire_chats` row.
pub(crate) fn fence_sql(table: &str, keyed: Keyed, filter: &str) -> String {
    let chat = chat(keyed);
    let deleting = format!(
        "EXISTS (SELECT 1 FROM retire_chats r WHERE r.session = {chat}
                  AND r.state IN {CLOSED_STATES})"
    );
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!("{filter} AND ")
    };
    let count = if UNCOUNTED.contains(&table) {
        String::new()
    } else {
        format!(
            "UPDATE retire_chats SET fenced_writes = fenced_writes + 1
              WHERE session = {chat} AND state IN {CLOSED_STATES};"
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
         WHEN NEW.excerpt IS NOT NULL AND EXISTS (SELECT 1 FROM retire_chats r
              WHERE r.session = NEW.source_session_id AND r.state IN {CLOSED_STATES})
         BEGIN
             UPDATE retire_chats SET fenced_writes = fenced_writes + 1
              WHERE session = NEW.source_session_id AND state IN {CLOSED_STATES};
             UPDATE memory_classification_items SET excerpt = NULL WHERE rowid = NEW.rowid;
         END;"
    )
}

/// The tables migration 114 creates, which its rollback drops.
pub(crate) const TABLES: &[&str] = &["session_agent", "retire_chats", "retire_refs"];

/// `session_agent`, the agent each chat was started under; `retire_chats`,
/// what a retire decided for a chat id; and `retire_refs`. The fence is not
/// created here ([`create_fence`]).
pub(crate) fn session_agent_114(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE session_agent (
             runner TEXT NOT NULL,
             harness TEXT NOT NULL,
             session TEXT NOT NULL,
             agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
             -- Written once, at the chat's first Setup, and never changed.
             -- The role is a record only: no code decides anything by it.
             role TEXT NOT NULL CHECK (role IN ('head', 'delegated')),
             first_seen_at INTEGER NOT NULL,
             PRIMARY KEY (runner, harness, session)
         );
         CREATE INDEX idx_session_agent_agent_id ON session_agent (agent_id);
         CREATE INDEX idx_session_agent_session ON session_agent (session);
         -- One row per chat id a retire decided about, ids and a reason only.
         -- deleting: its rows are being deleted; deleted: they are gone and
         -- the chat id is closed on this computer for ever; parked: its delete
         -- failed the same way at three starts in a row and is no longer
         -- tried, the chat id staying closed; left_stored: Entorhinal lists it
         -- as a retired agent's chat but a condition of the delete does not
         -- hold, with the reason, which a later read may change.
         CREATE TABLE retire_chats (
             session TEXT PRIMARY KEY CHECK (length(trim(session)) > 0),
             -- The retired agent Entorhinal's list named for the chat.
             agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
             state TEXT NOT NULL CHECK (state IN ('deleting', 'deleted', 'parked', 'left_stored')),
             reason TEXT CHECK (
                 (state = 'left_stored' AND reason IS NOT NULL AND reason IN
                     ('not_caught_up', 'held_by_another', 'record_disagrees',
                      'store_not_known', 'list_unknown', 'holder_not_listed',
                      'move_unfinished'))
                 OR (state <> 'left_stored' AND reason IS NULL)),
             state_at INTEGER NOT NULL,
             -- Rows the fence dropped while the chat was being deleted.
             fenced_writes INTEGER NOT NULL DEFAULT 0,
             -- The Engram session refs (one per runner and harness the chat
             -- was held under) whose stream of this module Engram is still
             -- to discard once the chat is deleted; a JSON array, null when
             -- none is left.
             discards TEXT,
             -- How many attempts to finish the delete failed, in total, in a
             -- running module and across starts, and the last error (kept for
             -- ck doctor; never compared).
             attempts INTEGER NOT NULL DEFAULT 0,
             last_error TEXT,
             -- Clause evidence rows of the memories whose quotes of the chat
             -- the delete removed. No writer creates such rows from chat text,
             -- so this is 0 on real stores; any found are left and counted.
             clause_evidence_rows INTEGER NOT NULL DEFAULT 0
         );
         -- Chats Entorhinal lists for a retired agent that were moved to this
         -- computer and never opened here, named by the ref of their move,
         -- for which the module found nothing to delete: no activated import
         -- of the ref (nothing_stored_here), or a move journal it could not
         -- read (journal_unreadable). Refs and times only.
         CREATE TABLE retire_refs (
             ref_kind TEXT NOT NULL,
             ref TEXT NOT NULL,
             found TEXT NOT NULL CHECK (found IN ('nothing_stored_here', 'journal_unreadable')),
             seen_at INTEGER NOT NULL,
             PRIMARY KEY (ref_kind, ref)
         );",
    )
}

/// Drop the fence's triggers on the tables keyed by storage name, in the
/// caller's transaction. A migration does this when it adds or removes the
/// table their text reads; [`settle`] puts them back in this build's text
/// while a delete is unfinished.
pub(crate) fn drop_stored_fence(conn: &Connection) -> rusqlite::Result<()> {
    for (table, ..) in FENCED
        .iter()
        .filter(|(_, keyed, _)| matches!(keyed, Keyed::Stored))
    {
        for name in [fence_trigger(table), rekey_trigger(table)] {
            conn.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{name}\""))?;
        }
    }
    Ok(())
}

/// Create the fence's triggers that are missing, in the caller's
/// transaction.
pub(crate) fn create_fence(conn: &Connection) -> rusqlite::Result<()> {
    let missing = missing_fence(conn)?;
    // The trigger predicates read the chat's current state themselves. Once
    // the fence is complete, closing another chat needs no schema changes or
    // table-metadata reads beyond checking that the triggers are still there.
    if missing.is_empty() {
        retire_seen(true);
        return Ok(());
    }
    let absent = missing.len() == triggers().len();
    for (table, keyed, filter) in FENCED {
        conn.execute_batch(&fence_sql(table, *keyed, filter))?;
    }
    for (name, on) in EXCERPT_FENCE {
        conn.execute_batch(&excerpt_fence_sql(name, on))?;
    }
    for (table, keyed, _) in FENCED {
        if let Some(sql) = rekey_fence_sql(conn, table, *keyed)? {
            conn.execute_batch(&sql)?;
        }
    }
    retire_seen(true);
    if absent {
        tracing::info!(
            "ck-mc: retire: the fence that keeps writes off chats being deleted is raised; until the next module start a bulk message index runs about ten times slower"
        );
    }
    Ok(())
}

/// The name of the trigger that keeps rows of `table` from being re-keyed
/// to or from a closed chat id.
pub(crate) fn rekey_trigger(table: &str) -> String {
    format!("retire_fence_rekey_{table}")
}

/// A backstop behind the movers' own check ([`crate::move_batches`]): while
/// the fence stands, a statement that moves a row of `table` out of a closed
/// chat id or into one (a change of its chat id or harness) is aborted, so
/// the writer's transaction rolls back and nothing is left half re-keyed.
/// A row moved out of a chat being deleted would escape its delete; one
/// moved into a closed id would be dropped or deleted with it. Only
/// statements that set those columns pay for it. `None` for a table keyed
/// through publications, whose rows carry no chat id.
fn rekey_fence_sql(
    conn: &Connection,
    table: &str,
    keyed: Keyed,
) -> rusqlite::Result<Option<String>> {
    let column = match keyed {
        Keyed::Session | Keyed::Stored => "session_id",
        Keyed::SourceSession => "source_session_id",
        Keyed::Publication | Keyed::FactLink => return Ok(None),
    };
    let harness: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'harness')",
        [table],
        |row| row.get(0),
    )?;
    let (columns, changed) = if harness {
        (
            format!("{column}, harness"),
            format!("(NEW.{column} IS NOT OLD.{column} OR NEW.harness IS NOT OLD.harness)"),
        )
    } else {
        (
            column.to_owned(),
            format!("NEW.{column} IS NOT OLD.{column}"),
        )
    };
    Ok(Some(format!(
        "CREATE TRIGGER IF NOT EXISTS {trigger} BEFORE UPDATE OF {columns} ON {table}
         WHEN {changed} AND ({old} OR {new})
         BEGIN SELECT RAISE(ABORT, 'session_retired: a retire closed this chat id; nothing was re-keyed'); END;",
        trigger = rekey_trigger(table),
        old = closed_sql(&match keyed {
            Keyed::Stored => stored_chat!("OLD").to_owned(),
            _ => format!("OLD.{column}"),
        }),
        new = closed_sql(&match keyed {
            Keyed::Stored => stored_chat!("NEW").to_owned(),
            _ => format!("NEW.{column}"),
        }),
    )))
}

/// Drop every trigger of the fence that exists, unless a chat is still
/// being deleted, in the caller's transaction. Returns whether it dropped
/// them. A parked delete calls this: see [`crate::retire::rows::park`].
pub(crate) fn drop_fence_unless_deleting(conn: &Connection) -> rusqlite::Result<bool> {
    let deleting: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM retire_chats WHERE state = 'deleting')",
        [],
        |row| row.get(0),
    )?;
    if deleting {
        return Ok(false);
    }
    for name in triggers() {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{name}\""))?;
    }
    // The process keeps knowing that a retire closed a chat: an index call
    // that was already running for the parked chat must still find it
    // closed ([`crate::retire::fence::message_text_fenced`]), and it asks
    // the chat's retire row, not these triggers.
    tracing::info!(
        "ck-mc: retire: a delete was parked and none is left unfinished; the fence is removed"
    );
    Ok(true)
}

/// Drop every trigger of the fence that exists.
#[cfg(test)]
pub(crate) fn drop_fence(conn: &Connection) -> rusqlite::Result<()> {
    for name in triggers() {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{name}\""))?;
    }
    Ok(())
}

/// The fence's triggers the store does not have.
pub(crate) fn missing_fence(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    // SQLite cannot seek sqlite_schema by name. Read it once, not once for
    // every expected trigger, then compare the exact names.
    let present: HashSet<String> = conn
        .prepare_cached(
            "SELECT name FROM sqlite_schema
              WHERE type = 'trigger' AND name LIKE 'retire\\_fence\\_%' ESCAPE '\\'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(triggers()
        .into_iter()
        .filter(|name| !present.contains(name))
        .collect())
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
        "SELECT EXISTS(SELECT 1 FROM retire_chats WHERE state = 'deleting')",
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
        // Tests run many stores in one process, side by side: one store's
        // start must not clear the flag another store's closed chats rely on.
        #[cfg(not(test))]
        retire_seen(false);
        // Normally no trigger of the fence exists: one read finds which do,
        // instead of a check and a drop per trigger at every start.
        let standing: Vec<String> = tx
            .prepare(
                "SELECT name FROM sqlite_schema
                  WHERE type = 'trigger' AND name LIKE 'retire\\_fence\\_%' ESCAPE '\\'",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let ours = triggers();
        let standing: Vec<String> = standing
            .into_iter()
            .filter(|name| ours.contains(name))
            .collect();
        if !standing.is_empty() {
            tracing::info!(
                "ck-mc: retire: no chat is being deleted; the fence is removed at start"
            );
        }
        for name in standing {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{name}\""))?;
        }
        // A delete cut off between its last message-index batch and turning
        // the index's secure-delete option off again leaves it on, which only
        // slows later deletes from the index. No delete is unfinished now.
        let secure: Option<i64> = tx
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM message_history_fts_config WHERE k = 'secure-delete'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if secure.is_some_and(|on| on != 0) {
            tx.execute(
                "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', 0)",
                [],
            )?;
        }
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
        .chain(
            FENCED
                .iter()
                .filter(|(_, keyed, _)| {
                    matches!(keyed, Keyed::Session | Keyed::Stored | Keyed::SourceSession)
                })
                .map(|(table, ..)| rekey_trigger(table)),
        )
        .collect()
}

/// Every trigger of the fence with the table it is on, sorted. The retire's
/// check of a store's triggers knows them ([`crate::retire::decide`]); they
/// are also pinned in `testdata/retire-fence-triggers.json`, which the
/// schema check of the upgrade rehearsal (a trial upgrade of copies of real
/// stores) reads, so a store copied between a retire and the next start is
/// accepted there.
pub(crate) fn triggers_with_tables() -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = FENCED
        .iter()
        .map(|(table, ..)| (fence_trigger(table), (*table).to_owned()))
        .chain(
            EXCERPT_FENCE
                .iter()
                .map(|(name, _)| ((*name).to_owned(), "memory_classification_items".to_owned())),
        )
        .chain(
            FENCED
                .iter()
                .filter(|(_, keyed, _)| {
                    matches!(keyed, Keyed::Session | Keyed::Stored | Keyed::SourceSession)
                })
                .map(|(table, ..)| (rekey_trigger(table), (*table).to_owned())),
        )
        .collect();
    all.sort();
    all
}
