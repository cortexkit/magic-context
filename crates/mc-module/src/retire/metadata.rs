//! The key families in `mc.db`'s shared metadata table. Unknown
//! families are diagnostic information only: a retire never deletes by
//! inference from an unrecognized key.

use std::collections::BTreeMap;

use rusqlite::{params, Connection};

use crate::{move_batches, move_in, move_renumber};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    MoveRecord,
    Session,
    IndexSkip,
    TagOwner,
    Compartment,
    Kept,
    TransientMove,
    OutgoingHold,
    Retire,
    Global,
}

use Class::*;

// Prefixes end in a colon; other entries are exact singleton keys. Shared
// store openers in unit-test builds reject unclassified writes. Ad hoc raw
// connections and CLI subprocesses are outside that guard. The standalone
// plugin and CLI keys are classed from their known writers, not guarded at
// runtime: a new family is left untouched and counted by `ck doctor`.
const FAMILIES: &[(&str, Class)] = &[
    // The 0.49 plugin and CLI read this as a stand-down marker. They refuse
    // the module's newer store schema, so the marker can go with the chat.
    (move_in::FENCE_PREFIX, MoveRecord),
    (move_in::RUNNER_PROGRESS_PREFIX, MoveRecord),
    (move_renumber::PROGRESS_PREFIX, MoveRecord),
    (move_in::REKEY_PROGRESS_PREFIX, MoveRecord),
    // The harness switch's own record of a move it started, beside the
    // mover's fence for the same old chat name: the new chat's runner,
    // harness and session id and the list's checksum, no chat text. It goes
    // with that fence; one left alone by a crash before the mover's first
    // write has no fence to own it and stays (counted, never deleted).
    (crate::harness_switch::RECORD_PREFIX, MoveRecord),
    ("agent_data_install:", Kept), // Receiver recovery receipt, not chat text.
    (move_batches::BATCH_PREFIX, TransientMove), // May contain staged chat text.
    (crate::agent_data::outgoing::PREFIX, OutgoingHold),
    ("retire_plan:", Retire),
    ("retire_scrub:", Retire),
    (super::rows::PLAN_EPOCH_KEY, Retire),
    (super::rows::UNKNOWN_MEMBER_KEY, Retire),
    // Ids of an erased chat, for the discard still to ask Engram for.
    (super::rows::ERASED_DISCARD_PREFIX, Retire),
    // The id of a deleted chat, which no late import may bring back.
    (crate::import::DELETED_CHAT_PREFIX, Retire),
    ("ck_mc_chunk_cursor:", Global),
    (crate::summary::two_pass::stored_text::CURSOR, Global),
    (crate::child_scopes::STORE_KEY_PREFIX, Global),
    (crate::context_migrations::cjk_117::CURSOR, Global),
    (
        crate::context_migrations::summary_search_123::CURSOR,
        Global,
    ),
    (crate::search::messages::row_map::CLEANUP_DONE, Global),
    (crate::search::messages::row_map::cleanup::SCAN, Global),
    (crate::search::messages::row_map::cleanup::RETRY, Global),
    (crate::search::messages::row_map::cleanup::REVISION, Global),
    (crate::search::messages::row_map::cleanup::DEFERRED, Global),
    ("replica_hub_not_set_up", Global),
    ("replica_join_history_unreadable", Global),
    ("replica_routine_skips", Global),
    // The nightly task kinds of the last memory pack install ck-mc
    // acknowledged, for the settings it declares. No chat data.
    (crate::memory_profile::TASK_KINDS_RECORD_KEY, Global),
    // Standalone plugin keys (including families the Rust mover can update).
    (move_batches::SEARCH_SKIP_PREFIX, IndexSkip),
    ("retrospective_activity:", Session),
    ("pi_rich_text_rows_settled_at:", Session),
    ("tag_revision:", Session),
    ("tag_identity_revision:", Session),
    ("tag_revision_owner:", TagOwner),
    ("legacy_ck_tag_import:", Session),
    ("pi_identity_fold_guards:", Session),
    ("hidden_child:", Session),
    ("chunk_embed_windows:", Compartment),
    ("chunk_embed_backoff:", Compartment),
    ("retrospective_activity_backfill:", Global),
    ("memory_migration_5cat:", Global),
    ("tool_definition_measurements:windowed_since", Global),
    ("v22_legacy_compartment_boundary", Global),
    ("v22_legacy_memory_backfill", Global),
    ("v22_legacy_memory_backfill_cursor", Global),
    ("install_instance_id", Global),
    ("tag_revision_incarnation", Global),
    // Store-wide cache stamps from the plugin: random revisions, no chat data.
    ("chunk_scope_repair_revision", Global),
    ("chunk_scope_repair_binding_revision", Global),
    ("chunk_scope_repair_row_revision", Global),
    ("dreamer_tick_last_failure", Global),
    ("opencode2_hidden_children:", Global),
    ("opencode2_hidden_children_cleanup_complete", Global),
    ("v87_opencode2_relabel", Global),
];

fn names(class: Class) -> impl Iterator<Item = &'static str> {
    FAMILIES
        .iter()
        .filter_map(move |&(name, kind)| (class == kind).then_some(name))
}

fn class(key: &str) -> Option<Class> {
    FAMILIES.iter().find_map(|&(name, class)| {
        (key == name || (name.ends_with(':') && key.starts_with(name))).then_some(class)
    })
}

pub(crate) fn move_families() -> [&'static str; 5] {
    names(MoveRecord)
        .collect::<Vec<_>>()
        .try_into()
        .expect("five move record families")
}

pub(crate) fn session_keys(session: &str) -> impl Iterator<Item = String> + '_ {
    names(Session).map(move |prefix| format!("{prefix}{session}"))
}

pub(crate) fn outgoing_hold_range(session: &str) -> (String, String) {
    debug_assert_eq!(
        names(OutgoingHold).next(),
        Some(crate::agent_data::outgoing::PREFIX)
    );
    crate::agent_data::outgoing::session_bounds(session)
}

pub(crate) fn compartment_keys(id: i64) -> impl Iterator<Item = String> {
    names(Compartment).map(move |prefix| format!("{prefix}{id}"))
}

pub(crate) fn tag_owner_range(session: &str) -> (String, String) {
    let prefix = names(TagOwner).next().expect("tag owner family");
    // Same encoding as the plugin's tagTombstoneOwnerRange: only the
    // session is JSON-quoted; the harness suffix need not be known.
    let stem = format!("{prefix}{}", serde_json::json!(session));
    (format!("{stem}:"), format!("{stem};"))
}

pub(crate) fn index_skip_range(session: &str) -> (String, String) {
    debug_assert_eq!(
        names(IndexSkip).next(),
        Some(move_batches::SEARCH_SKIP_PREFIX)
    );
    move_batches::search_skip_bounds(session)
}

/// Only the offline diagnostic enumerates the key column. A retire deletes
/// by exact key or the indexed range for one owner, never by scanning it.
pub(crate) fn unknown(conn: &Connection) -> rusqlite::Result<BTreeMap<String, u64>> {
    let mut statement = conn.prepare("SELECT key FROM schema_migrations_meta")?;
    let mut rows = statement.query([])?;
    let mut counts = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        if class(&key).is_none() {
            // A bare key may itself be private; name only family prefixes.
            let prefix = key
                .split_once(':')
                .map_or("no_prefix", |(prefix, _)| prefix);
            *counts.entry(prefix.to_owned()).or_default() += 1;
        }
    }
    Ok(counts)
}

pub(crate) fn erase_exact(
    tx: &Connection,
    keys: impl IntoIterator<Item = String>,
) -> rusqlite::Result<u64> {
    let mut statement = tx.prepare_cached("DELETE FROM schema_migrations_meta WHERE key = ?1")?;
    let mut removed = 0;
    for key in keys {
        removed += statement.execute([key])? as u64;
    }
    Ok(removed)
}

pub(crate) fn has_session_key(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let mut exists =
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1)")?;
    for key in session_keys(session) {
        if exists.query_row([key], |row| row.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Delete metadata in one chat's indexed range, in bounded transactions.
/// The caller has already enabled secure deletion on the connection.
pub(crate) fn erase_range(
    conn: &mut Connection,
    bounds: (String, String),
    phase: &str,
    removed: &mut super::delete::Removed,
) -> Result<(), String> {
    let (low, high) = bounds;
    let any: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key >= ?1 AND key < ?2)",
            params![low, high],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !any {
        return Ok(());
    }
    let mut writer = move_batches::Writer::new(conn)?;
    let mut first = true;
    loop {
        let limit = writer.limit(phase).min(256);
        let gone = writer.grouped(phase, |tx| {
            // Bound the erase by its last key. SQLite can plan a table
            // scan for DELETE ... IN (SELECT ... LIMIT ...), even when
            // the subquery itself uses the index.
            tx.prepare_cached("DELETE FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                WHERE key >= ?1 AND key < ?2 AND key <= COALESCE((
                    SELECT key FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
                    WHERE key >= ?1 AND key < ?2 ORDER BY key LIMIT 1 OFFSET (?3 - 1)
                ), ?2)")
                .and_then(|mut statement| statement.execute(params![low, high, limit as i64]))
                .map_err(|error| error.to_string())
        })?;
        removed.held(phase, writer.last_held(), gone as u64, first);
        removed.rows += gone as u64;
        first = false;
        if gone < limit {
            break;
        }
    }
    writer.finish()
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "metadata_test_guard.rs"]
pub(crate) mod test_guard;
