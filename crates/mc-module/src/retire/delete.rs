//! Deleting one session's rows from `mc.db` in bounded batches.
//!
//! A long head has several hundred thousand rows, and other sessions write
//! the same store meanwhile. So nothing is deleted in one transaction: each
//! table's rows are found first, without the write lock, then deleted a
//! group at a time by the offline mover's writer
//! ([`crate::move_batches::Writer`]), which ends each write transaction
//! after the mover's window (about 20 ms) and leaves the lock free for at
//! least as long before taking it again. The full-text index is found
//! through its rowid map a page at a time, never by a scan of the index.
//!
//! Every step can run again: each delete names a row by its rowid and
//! checks again that the row is the chat's, so a deletion cut off at any
//! batch is finished by running it again from the top.
//!
//! The chat goes whole, keyed by its chat id under every harness: the
//! retire decided beforehand that everything stored under that id is the
//! retired agent's ([`super::decide`]). Only the tables in
//! [`super::tables`] are touched.
//!
//! The four large message tables are the exception to "keyed by its chat
//! id": a chat that switched harness keeps its rows there under an earlier
//! name ([`crate::storage_name`]). Those rows go with the chat, and the chat
//! id a switch left behind deletes none of them. The mapping that finds them
//! goes last, so a delete cut off part way still finds the rest.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension};

use super::{
    metadata,
    move_records::MoveRecords,
    rows::Stamp,
    tables::{ImportAction, Scope, DELETED, IMPORT_SCRUB, STORAGE_NAMES},
};
use crate::move_batches::{
    harness_rows, message_rowids_for_retire, quoted, write_window_open, Writer,
};
pub(crate) use crate::search::retired_text::message_secure_delete;
use crate::search::retired_text::set_message_secure_delete;
use crate::storage_name::{self, StorageId};

/// Discovery shared by the chats deleted during one round.
#[derive(Default)]
pub(crate) struct DeleteRound {
    /// Count malformed search owners by rowid, once even if several chats
    /// walk the same legacy search table.
    search_owners: Mutex<BTreeSet<i64>>,
    restores: Mutex<super::scrub::RestoreEdges>,
}

impl DeleteRound {
    pub(crate) fn log(&self) {
        let rows = self
            .search_owners
            .lock()
            .expect("retire search owners")
            .len();
        if rows > 0 {
            tracing::warn!(
                rows,
                "ck-mc: retire: left search rows whose chat owner is not text"
            );
        }
    }
}

/// What one session's deletion removed from `mc.db`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Removed {
    /// Rows deleted, across every table.
    pub rows: u64,
    /// Prepared move batches overwritten after finding no progress record.
    pub orphan_move_batches: u64,
    /// Chat excerpts cleared from kept classification rows.
    pub excerpts: u64,
    /// Other sessions' records of the summarizer's second turn (its stored
    /// prompts and replies) whose copies of this session's
    /// text were cleared ([`super::scrub`]).
    pub scrubbed: u64,
    /// Revisions of kept memories whose quotes of the chat were removed
    /// from their history or journal.
    pub quotes: u64,
    /// How many write transactions it took, and the longest one.
    pub transactions: usize,
    pub longest: Duration,
    /// The step (its table) whose write transaction was the longest.
    pub longest_phase: String,
    /// How many rows the longest transaction wrote.
    pub longest_rows: u64,
    /// Whether the longest transaction was its step's first, taken before
    /// the adaptive bound had measured that step.
    pub longest_first: bool,
}

impl Removed {
    pub(crate) fn held(&mut self, phase: &str, held: Duration, rows: u64, first: bool) {
        #[cfg(test)]
        if held > Duration::from_millis(20) {
            eprintln!("retire: a {phase} transaction held the lock {held:?} ({rows} rows)");
        }
        self.transactions += 1;
        if held > self.longest {
            self.longest = held;
            self.longest_phase = phase.to_owned();
            self.longest_rows = rows;
            self.longest_first = first;
        }
    }
}

/// The chat whose rows are deleted.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target<'a> {
    pub session: &'a str,
    /// The retired agent.
    pub agent: &'a str,
}

/// One kind of row write a step makes.
#[derive(Clone)]
struct Step {
    table: String,
    scope: Scope,
    /// The table has no rowid (`WITHOUT ROWID`); its rows are deleted by
    /// their key, a bounded chunk at a time.
    keyed: bool,
}

/// Whose rows of a step's table go, checked again for every row.
enum Owner<'a> {
    /// The rows are keyed by the chat's current id.
    Chat(&'a str),
    /// The rows of a message table stored under `id`. It must still be the
    /// chat's when each row goes: a harness switch that committed meanwhile
    /// gave them to another chat.
    Stored { chat: &'a str, id: StorageId },
    /// The rows of a message table that carry this chat id belong to the chat
    /// that went on from it: this one has none.
    LeftBehind,
}

impl<'a> Owner<'a> {
    /// The owners of the step's rows, one for each id the chat's are under.
    fn of(conn: &Connection, step: &Step, chat: &'a str) -> Result<Vec<Self>, String> {
        if !storage_name::TABLES.contains(&step.table.as_str()) {
            return Ok(vec![Self::Chat(chat)]);
        }
        let mut owners: Vec<_> = storage_name::ids_of_chat(conn, chat)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|id| Self::Stored { chat, id })
            .collect();
        if owners.is_empty() {
            owners.push(Self::LeftBehind);
        }
        Ok(owners)
    }

    /// The id the rows carry.
    fn key(&self) -> Option<&str> {
        match self {
            Self::Chat(chat) => Some(chat),
            Self::Stored { id, .. } => Some(id.as_str()),
            Self::LeftBehind => None,
        }
    }

    fn check(&self, tx: &Connection) -> Result<(), String> {
        let Self::Stored { chat, id } = self else {
            return Ok(());
        };
        let ids = storage_name::ids_of_chat(tx, chat).map_err(|error| error.to_string())?;
        if ids.contains(id) {
            Ok(())
        } else {
            Err("the chat's message rows went to another chat during the delete".into())
        }
    }
}

/// Delete every row of the chat that [`super::tables`] says goes, under
/// every harness, clear the chat excerpts of the rows it keeps and the
/// copies of its text in other records. No other table is touched.
///
/// Every write transaction of the delete runs with SQLite's `secure_delete`
/// on, on this connection: a deleted or rewritten row's bytes, and a page
/// freed by the delete, are overwritten with zeros rather than left in the
/// store's file, where the chat's text could otherwise be read back after
/// it is gone. The setting is restored to what it was afterwards, also when
/// the delete fails.
#[cfg(test)]
pub(crate) fn delete_session(conn: &mut Connection, target: Target) -> Result<Removed, String> {
    let records = MoveRecords::read(conn).map_err(|error| error.to_string())?;
    delete_with_move_records(conn, target, &records)
}

#[cfg(test)]
pub(crate) fn delete_with_move_records(
    conn: &mut Connection,
    target: Target,
    records: &MoveRecords,
) -> Result<Removed, String> {
    let mut harnesses = BTreeSet::new();
    if records.saw_scratch {
        for table in super::holders::harness_tables(conn).map_err(|error| error.to_string())? {
            harnesses.extend(
                super::holders::table_harnesses(conn, &table, target.session)
                    .map_err(|error| error.to_string())?,
            );
        }
    }
    delete_with_harnesses(conn, target, records, harnesses, &DeleteRound::default())
}

pub(crate) fn delete_with_harnesses(
    conn: &mut Connection,
    target: Target,
    records: &MoveRecords,
    harnesses: BTreeSet<String>,
    deletion: &DeleteRound,
) -> Result<Removed, String> {
    delete_chat_rows(
        conn,
        target.session,
        Purpose::Retire(target.agent),
        records,
        harnesses,
        deletion,
    )
}

/// Erase a chat without retiring any agent memory. The caller has already
/// proved that no other chat uses this bare id, which the shared FTS requires.
pub(crate) fn erase_chat(
    conn: &mut Connection,
    session: &str,
    harness: String,
    stamp: Option<&Stamp>,
) -> Result<(), String> {
    let records = MoveRecords::read(conn).map_err(|error| error.to_string())?;
    let warnings = DeleteRound::default();
    delete_chat_rows(
        conn,
        session,
        Purpose::Erase(stamp),
        &records,
        BTreeSet::from([harness]),
        &warnings,
    )?;
    warnings.log();
    Ok(())
}

/// A verified project receipt authorizes erasing this chat's reviewed data.
/// Observations and answer candidates belong to separately selectable groups.
pub(crate) fn erase_project_chat(
    conn: &mut Connection,
    session: &str,
    harness: String,
) -> Result<(), String> {
    let records = MoveRecords::read(conn).map_err(|error| error.to_string())?;
    let warnings = DeleteRound::default();
    delete_chat_rows(
        conn,
        session,
        Purpose::ProjectRemoval,
        &records,
        BTreeSet::from([harness]),
        &warnings,
    )?;
    warnings.log();
    Ok(())
}

#[derive(Clone, Copy)]
enum Purpose<'a> {
    Retire(&'a str),
    Erase(Option<&'a Stamp>),
    ProjectRemoval,
}

fn delete_chat_rows(
    conn: &mut Connection,
    session: &str,
    purpose: Purpose<'_>,
    records: &MoveRecords,
    mut harnesses: BTreeSet<String>,
    deletion: &DeleteRound,
) -> Result<Removed, String> {
    // A resumed retire can use a fresh connection. Deleting its compartments
    // also deletes their postings, which requires the same CJK tokenizer.
    crate::cjk::register(conn).map_err(|error| error.to_string())?;
    let before: i64 = conn
        .pragma_query_value(None, "secure_delete", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "secure_delete", 1)
        .map_err(|e| e.to_string())?;
    let deleted = (|| {
        harnesses.extend(
            super::rows::stamps(conn, session)
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|(_, harness, _)| harness),
        );
        delete_overwriting(conn, session, purpose, records, &harnesses, deletion)
    })();
    let restored = conn
        .pragma_update(None, "secure_delete", before)
        .map_err(|e| e.to_string());
    let removed = deleted?;
    restored?;
    Ok(removed)
}

/// [`delete_session`]'s work, with `secure_delete` already on.
fn delete_overwriting(
    conn: &mut Connection,
    session: &str,
    purpose: Purpose<'_>,
    records: &MoveRecords,
    harnesses: &BTreeSet<String>,
    deletion: &DeleteRound,
) -> Result<Removed, String> {
    // An empty id is what observations copied from another computer carry;
    // it never names a chat of this one.
    if session.trim().is_empty()
        || matches!(purpose, Purpose::Retire(agent) if !super::usable_agent(agent))
    {
        return Err("refusing to delete rows of an empty chat id or agent".into());
    }
    let steps = steps(conn)?;
    let mut removed = Removed::default();
    let staging = super::move_records::remove_staging(conn, session, harnesses)?;
    removed.rows += staging.rows;
    removed.orphan_move_batches = staging.orphan_batches;
    let unclaimed = {
        // Save which facts, items and shared observations are the chat's
        // before any of them goes, so their copies can be found after (see
        // `super::scrub`).
        let mut material = super::scrub::collect(conn, session)
            .map_err(|error| format!("collecting the chat's facts: {error}"))?;
        if !matches!(purpose, Purpose::ProjectRemoval) {
            material.observations.extend(
                super::scrub::observations(conn, session)
                    .map_err(|error| format!("collecting the chat's observations: {error}"))?,
            );
        }
        if !material.nothing() {
            super::scrub::save(conn, session, &material)
                .map_err(|error| format!("saving the chat's fact ids: {error}"))?;
        }
        super::scrub::unclaimed(conn, session, &material).map_err(|error| {
            format!("finding unclaimed second turns with the chat's text: {error}")
        })?
    };
    hand_back_facts(conn, session, &unclaimed)
        .map_err(|error| format!("handing back facts the chat's second turns hold: {error}"))?;
    if let Purpose::Retire(agent) = purpose {
        delete_agent_memory(conn, agent, &mut removed)?;
    }
    let mut owned = Vec::new();
    for step in steps {
        for owner in Owner::of(conn, &step, session)? {
            owned.push((step.clone(), owner));
        }
    }
    for (step, owner) in owned {
        if step.table == "session_projects" {
            let started = Instant::now();
            let count = release_and_unbind(conn, session, harnesses, purpose)
                .map_err(|error| error.to_string())?;
            if count > 0 {
                removed.held(
                    "retire/session_projects",
                    started.elapsed(),
                    count as u64,
                    true,
                );
                removed.rows += count as u64;
                #[cfg(test)]
                interrupt::after_batch()?;
            }
            continue;
        }
        if matches!(purpose, Purpose::ProjectRemoval)
            && matches!(
                step.table.as_str(),
                "memory_observations" | "primer_candidates"
            )
        {
            continue;
        }
        if matches!(purpose, Purpose::Erase(_) | Purpose::ProjectRemoval)
            && step.table == "session_meta"
        {
            // Until the erase finishes, keep the preset marker as evidence
            // for a retry even when there is no saved runner state.
            continue;
        }
        if matches!(purpose, Purpose::Erase(_) | Purpose::ProjectRemoval)
            && step.table == STORAGE_NAMES
        {
            // Goes with the ownership proof at the very end.
            continue;
        }
        if step.scope == Scope::Publication {
            // The chat's kept classification rows lose their excerpt
            // before the publications go; neither depends on the other.
            clear_excerpts(conn, session, &mut removed)?;
        }
        if step.keyed {
            apply_keyed_step(conn, &step, session, &mut removed)?;
            continue;
        }
        let rows = if matches!(purpose, Purpose::Erase(_) | Purpose::ProjectRemoval)
            && step.scope == Scope::MessageText
        {
            match &owner {
                Owner::Stored { id, .. } => message_rowids_for_retire(conn, id)
                    .map(|(rows, _)| rows)
                    .map_err(|error| error.to_string())?,
                Owner::Chat(_) | Owner::LeftBehind => Vec::new(),
            }
        } else {
            discover(conn, &step, &owner, deletion)?
        };
        if step.scope == Scope::MessageText {
            // FTS5 otherwise keeps a deleted row's words in the index's
            // segment data until it next merges them; with `secure-delete`
            // on, each delete removes them at once. The option is a stored
            // setting of the table that makes every later delete from the
            // index several times slower, so it is off again whenever this
            // step ends: after its rows, after a failure part way, and when
            // a retry finds the rows already gone after an earlier attempt
            // was cut off before it could turn the option off. A crash in
            // between leaves it on until the next start turns it off. Once
            // used, the index is FTS5 format 5, which SQLite before 3.42
            // cannot read.
            if rows.is_empty() {
                secure_delete_off(conn)?;
                metadata::erase_range(
                    conn,
                    metadata::index_skip_range(session),
                    "retire/message_index_skip",
                    &mut removed,
                )?;
                continue;
            }
            secure_delete(conn, true)?;
            // The adaptive bound sizes this step's transactions by measured
            // time, but its 18 ms window times only the delete statements:
            // with the index's secure-delete on, FTS5 rewrites the index's
            // segments at commit, after the window. So a batch of long
            // messages can hold the write lock for hundreds of milliseconds
            // (535 ms measured in a 200,000-message delete), and the bound
            // shrinks only after that slow commit. This is accepted: a
            // retire is rare and other writers wait rather than fail. If it
            // ever matters, the fix is a cap on the message text bytes per
            // transaction.
            let applied = apply(conn, &step, &rows, &owner, &mut removed);
            let off = secure_delete(conn, false);
            applied?;
            off?;
            metadata::erase_range(
                conn,
                metadata::index_skip_range(session),
                "retire/message_index_skip",
                &mut removed,
            )?;
            continue;
        }
        apply(conn, &step, &rows, &owner, &mut removed)?;
    }
    // Keep an unfinished import visible to search-row discovery until the
    // text is gone. A retry must still find text written before its map phase.
    scrub_import(conn, session, &mut removed)?;
    {
        // The rescore's records name chats by id alone.
        let snapshots = super::rescore::snapshots(conn, session).map_err(|e| e.to_string())?;
        let rescored = batched(
            conn,
            "retire/rescore",
            &snapshots,
            &mut removed,
            |tx, rowid| super::rescore::remove(tx, rowid, session).map_err(|e| e.to_string()),
        )?;
        removed.rows += rescored;
        let stray = super::rescore::stray_items(conn, session).map_err(|e| e.to_string())?;
        let strays = batched(
            conn,
            "retire/rescore_items",
            &stray,
            &mut removed,
            |tx, rowid| {
                tx.execute(
                    "DELETE FROM rescore_items WHERE rowid = ?1 AND target_session_id = ?2",
                    rusqlite::params![rowid, session],
                )
                .map(|changed| changed as u64)
                .map_err(|e| e.to_string())
            },
        )?;
        removed.rows += strays;
    }
    let material = super::scrub::saved(conn, session)
        .map_err(|error| format!("reading the session's fact ids: {error}"))?;
    if let Some(material) = material {
        // The deleted observations' copies held for memory sharing.
        let copies = super::scrub::replica_copies(conn, &material.observations)
            .map_err(|error| format!("finding shared copies: {error}"))?;
        let cleared = batched(
            conn,
            "retire/replica_outbox",
            &copies.published,
            &mut removed,
            |tx, rowid| {
                tx.execute(
                    "UPDATE replica_outbox SET frozen = 'null'
                  WHERE rowid = ?1 AND state = 'published' AND change <> 'delete'",
                    [rowid],
                )
                .map(|n| n as u64)
                .map_err(|e| e.to_string())
            },
        )?;
        let unsent = batched(
            conn,
            "retire/replica_outbox_unsent",
            &copies.unsent,
            &mut removed,
            |tx, rowid| {
                tx.execute(
                    "DELETE FROM replica_outbox
                      WHERE rowid = ?1 AND state IN ('pending', 'sending') AND change <> 'delete'",
                    [rowid],
                )
                .map(|n| n as u64)
                .map_err(|e| e.to_string())
            },
        )?;
        let dropped = batched(
            conn,
            "retire/replica_passed",
            &copies.passed,
            &mut removed,
            |tx, rowid| {
                tx.execute("DELETE FROM replica_passed WHERE rowid = ?1", [rowid])
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            },
        )?;
        removed.scrubbed += cleared + unsent + dropped;
        // A send still active at the first scan could have parked before
        // its last piece of the chat's material was removed.
        let unclaimed =
            super::scrub::unclaimed(conn, session, &material).map_err(|error| error.to_string())?;
        if !unclaimed.is_empty() {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            let given_up =
                crate::summary::two_pass::turn_two::give_up_unclaimed_keys(&tx, &unclaimed)
                    .map_err(|error| error.to_string())?;
            tx.commit().map_err(|error| error.to_string())?;
            given_up.log();
        }
        // Only now, with the facts gone and the excerpts cleared: a stage
        // that closed before this point is found here, and one that closes
        // later finds its material gone in its own closing transaction.
        {
            let (stages, checks) = super::scrub::closed(conn, session, &material)
                .map_err(|error| format!("finding second-turn copies: {error}"))?;
            let stages = batched(conn, "retire/stages", &stages, &mut removed, |tx, rowid| {
                super::scrub::scrub_stage(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            })?;
            let checks = batched(conn, "retire/checks", &checks, &mut removed, |tx, rowid| {
                super::scrub::scrub_check(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            })?;
            removed.scrubbed += stages + checks;
        }
        // The words kept memories' revisions quoted from the chat as
        // evidence: removed from the history and journal of decisions on
        // the chat's facts, with the text around them.
        let (history, journal, memories) = super::scrub::evidence_rows(
            conn,
            &material,
            &mut deletion.restores.lock().expect("retire restore links"),
        )
        .map_err(|error| format!("finding quoted evidence: {error}"))?;
        let quoted = batched(
            conn,
            "retire/history_evidence",
            &history,
            &mut removed,
            |tx, rowid| {
                super::scrub::scrub_history(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            },
        )?;
        let journaled = batched(
            conn,
            "retire/journal_evidence",
            &journal,
            &mut removed,
            |tx, rowid| {
                super::scrub::scrub_journal(tx, rowid)
                    .map(|n| n as u64)
                    .map_err(|e| e.to_string())
            },
        )?;
        removed.quotes += quoted + journaled;
        // Recorded before the saved ids are forgotten, so a delete a
        // restart cuts off after this point still reports it.
        let clause_rows = super::scrub::clause_rows(conn, &memories)
            .map_err(|error| format!("counting clause evidence: {error}"))?;
        conn.execute(
            "UPDATE retire_chats SET clause_evidence_rows = ?2 WHERE session = ?1",
            rusqlite::params![session, clause_rows],
        )
        .map_err(|error| format!("recording clause evidence: {error}"))?;
        super::scrub::forget(conn, session)
            .map_err(|error| format!("forgetting the session's fact ids: {error}"))?;
    }
    if metadata::has_session_key(conn, session).map_err(|error| error.to_string())? {
        let phase = "retire/session_metadata";
        let mut writer = Writer::new(conn)?;
        let rows = writer.grouped(phase, |tx| {
            metadata::erase_exact(tx, metadata::session_keys(session))
                .map(|n| n as usize)
                .map_err(|error| error.to_string())
        })? as u64;
        removed.held(phase, writer.last_held(), rows, true);
        removed.rows += rows;
        writer.finish()?;
    }
    metadata::erase_range(
        conn,
        metadata::outgoing_hold_range(session),
        "retire/outgoing_hold",
        &mut removed,
    )?;
    metadata::erase_range(
        conn,
        metadata::tag_owner_range(session),
        "retire/tag_revision_owner",
        &mut removed,
    )?;
    if records.keys(session).next().is_some() {
        // Delete the chat's metadata last. Remove each proof and the move
        // records it identifies together so a restart never loses the proof.
        let phase = "retire/move_records";
        let mut writer = Writer::new(conn)?;
        let rows = writer.grouped(phase, |tx| {
            records.remove(tx, session).map(|rows| rows as usize)
        })? as u64;
        removed.held(phase, writer.last_held(), rows, true);
        removed.rows += rows;
        writer.finish()?;
    }
    removed.rows += crate::agent_data::restored_baseline::remove_chat(conn, session)
        .map_err(|error| error.to_string())? as u64;
    if matches!(purpose, Purpose::Erase(_) | Purpose::ProjectRemoval) {
        // Keep the ownership proof and preset marker until the context rows
        // are gone, then clear both in the same commit. Erase leaves no receipt.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if let Purpose::Erase(Some(stamp)) = purpose {
            let deleted = stamp
                .delete_delegated(&tx, session)
                .map_err(|error| error.to_string())?;
            if deleted != 1 {
                return Err("the chat's delegated stamp changed during erase".into());
            }
            removed.rows += 1;
        }
        // Project removal keeps the stamp, like retire: it is identity
        // evidence of who opened the chat, not chat content
        // (`tables::identity_evidence`).
        removed.rows += tx
            .execute("DELETE FROM session_meta WHERE session_id=?1", [session])
            .map_err(|error| error.to_string())? as u64;
        removed.rows +=
            storage_name::clear_chat_id(&tx, session).map_err(|error| error.to_string())? as u64;
        tx.commit().map_err(|error| error.to_string())?;
    }
    Ok(removed)
}

fn release_and_unbind(
    conn: &mut Connection,
    session: &str,
    harnesses: &BTreeSet<String>,
    purpose: Purpose<'_>,
) -> rusqlite::Result<usize> {
    use mc_db::side_chats::{self, Scope as ReleaseScope};
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let bindings = tx
        .prepare("SELECT harness, project_path FROM session_projects WHERE session_id = ?1")?
        .query_map([session], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut names = harnesses.clone();
    names.extend(bindings.iter().map(|(harness, _)| harness.clone()));
    let mut scopes = Vec::new();
    for harness in &names {
        let scope = ReleaseScope::Chat { harness, session };
        if side_chats::generation(&tx, scope)? == 0 {
            scopes.push(scope);
        }
    }
    let now = crate::memory_writes::now_ms();
    let mut projects: BTreeSet<_> = bindings.into_iter().map(|(_, project)| project).collect();
    if projects.is_empty() && !scopes.is_empty() {
        projects.extend(side_chats::attributed_projects(&tx, session, now)?);
    }
    scopes.extend(projects.iter().map(|p| {
        if matches!(purpose, Purpose::ProjectRemoval) {
            ReleaseScope::Project(p)
        } else {
            ReleaseScope::ProjectNightly(p)
        }
    }));
    // Recording the chat's permanent deletion marker makes this safe to
    // repeat if retirement stops after removing its project binding.
    side_chats::deleted(&tx, &scopes, now)?;
    let removed = tx.execute(
        "DELETE FROM session_projects WHERE session_id = ?1",
        [session],
    )?;
    tx.commit()?;
    Ok(removed)
}

/// Hand back the facts of other chats that the chat's second turns hold. Its
/// stage rows are deleted below, and such a fact would stay reserved for ever
/// under a stage that no longer exists. A send or reply this process still
/// works on finds its facts gone and applies nothing.
///
/// A reply an earlier module process saved and nobody has taken up is also
/// given up when it is the chat's own, or another chat's that carried this
/// chat's text (`unclaimed`, from [`super::scrub::unclaimed`]). Closed here,
/// its copies of the text are cleared with those of the other closed stages.
fn hand_back_facts(
    conn: &mut Connection,
    session: &str,
    unclaimed: &[String],
) -> rusqlite::Result<()> {
    use crate::summary::two_pass::turn_two;
    const OF_CHAT: &str = "s.session_id = ?1";
    // Read from the few held facts to their stages: the stages of a chat have
    // no index, and their rows hold whole prompts and replies.
    const HELD_BY_CHAT: &str = "SELECT f.id FROM memory_pending_facts f
        JOIN memory_stage_attempts s ON s.stage_key = f.reserved_stage_key
        WHERE f.state = 'in_flight' AND s.session_id = ?1";
    let held: bool = conn.query_row(
        &format!("SELECT EXISTS({HELD_BY_CHAT})"),
        [session],
        |row| row.get(0),
    )?;
    // Nearly every delete finds none, and then takes no write lock for it.
    // A turn that parks later must check its material at the parking write.
    if !held
        && unclaimed.is_empty()
        && turn_two::unclaimed_stages(conn, OF_CHAT, &[&session])?.is_empty()
    {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let given_up = turn_two::give_up_unclaimed(&tx, OF_CHAT, &[&session])?;
    let carried = turn_two::give_up_unclaimed_keys(&tx, unclaimed)?;
    tx.execute(
        &format!(
            "UPDATE memory_pending_facts
             SET state = 'retryable', reason = 'chat_deleted', reserved_stage_key = NULL
             WHERE id IN ({HELD_BY_CHAT})"
        ),
        [session],
    )?;
    tx.commit()?;
    given_up.log();
    carried.log();
    Ok(())
}

fn delete_agent_memory(
    conn: &mut Connection,
    agent: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let key = crate::memory_levels::agent_staging_key(agent);
    const OWN_MEMORY: &str = "SELECT id FROM memories WHERE level = 'agent' AND owner_id = ?1";
    const OWN_STAGE: &str = "SELECT stage_key FROM memory_stage_attempts WHERE project_path = ?2
        AND json_extract(CASE WHEN json_valid(request_json) THEN request_json END, '$.agentMemoryOwner') = ?1";
    const OWN_PUBLICATION: &str = "SELECT publication_id FROM memory_stage_attempts WHERE project_path = ?2
        AND stage = 'turn_one' AND json_extract(CASE WHEN json_valid(request_json) THEN request_json END, '$.agentMemoryOwner') = ?1";
    const OWN_FACT: &str =
        "SELECT id FROM memory_pending_facts WHERE project_path = ?2 AND publication_id IN";
    let own_fact = format!("{OWN_FACT} ({OWN_PUBLICATION})");
    let payload = "CASE WHEN json_valid(receipt_json) THEN receipt_json END";
    let marker = format!("json_extract({payload}, '$.agentMemoryOwner') = ?1");
    // Older builds recorded even successful workspace writes under the agent.
    let shared_write = format!(
        "json_extract({payload}, '$.state') = 'applied'
        AND EXISTS(SELECT 1 FROM memories WHERE level = 'workspace'
            AND id = json_extract({payload}, '$.memoryId'))"
    );
    let own_receipt = format!(
        "project_path = ?2 AND ({marker} OR fact_id IN ({own_fact}))
        AND NOT COALESCE(({shared_write}), 0)"
    );
    let own_journal = format!(
        "project_path = ?2 AND ({marker})
        AND NOT COALESCE(({shared_write}), 0)"
    );
    let found: bool = conn
        .query_row(
            &format!(
                "SELECT EXISTS({OWN_MEMORY}) OR EXISTS({OWN_STAGE})
               OR EXISTS(SELECT 1 FROM memory_decision_receipts WHERE {own_receipt})
               OR EXISTS(SELECT 1 FROM memory_journal WHERE {own_journal})"
            ),
            rusqlite::params![agent, key],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !found {
        return Ok(());
    }
    let phase = "retire/agent_memory";
    let mut writer = Writer::new(conn)?;
    let apply = |tx: &Connection| -> rusqlite::Result<usize> {
        let mut rows = 0;
        // Agent-wide staging deletion can reach another chat before that
        // chat's retire. Keep the fact ids needed to scrub its shared decisions.
        let mut statement = tx.prepare(&format!(
            "SELECT DISTINCT p.source_session_id FROM memory_publications p
             JOIN memory_pending_facts f ON f.publication_id = p.publication_id
             JOIN memory_decision_receipts r ON r.fact_id = f.id
             WHERE f.id IN ({own_fact}) AND (r.project_path <> ?2 OR ({shared_write}))"
        ))?;
        let chats = statement
            .query_map(rusqlite::params![agent, key], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for chat in chats {
            let material = super::scrub::collect(tx, &chat)?;
            super::scrub::save(tx, &chat, &material)?;
        }
        // History holds old copies of the text, not just memory ids.
        // Replica edit protection may have only a journal key, with no history row.
        let replica_edit_key = mc_db::keeper_protect::REPLICA_EDIT_KEY_SQL;
        rows += tx.execute(
            &format!(
                "DELETE FROM memory_journal WHERE ({own_journal}) OR decision_key IN
            (SELECT decision_key FROM memory_history WHERE memory_id IN ({OWN_MEMORY})) OR decision_key IN
            (SELECT decision_key FROM memory_decision_receipts WHERE {own_receipt}) OR decision_key IN
            (SELECT {replica_edit_key} FROM ({OWN_MEMORY}) m)"
            ),
            rusqlite::params![agent, key],
        )?;
        rows += tx.execute(
            &format!("DELETE FROM memory_decision_receipts WHERE {own_receipt}"),
            rusqlite::params![agent, key],
        )?;
        for table in [
            "memory_history",
            "memory_clause_evidence",
            "memory_classification_items",
        ] {
            rows += tx.execute(
                &format!("DELETE FROM {table} WHERE memory_id IN ({OWN_MEMORY})"),
                [agent],
            )?;
        }
        for (table, left, right) in [
            ("memory_conflict_links", "left_id", "right_id"),
            ("memory_successor_links", "source_id", "successor_id"),
        ] {
            rows += tx.execute(&format!("DELETE FROM {table} WHERE {left} IN ({OWN_MEMORY}) OR {right} IN ({OWN_MEMORY})"), [agent])?;
        }
        // The ordinary DELETE lets replication capture a tombstone for a
        // shared row, just like a memory deleted outside retirement.
        const DELETE: &str = "DELETE FROM memories WHERE level = 'agent' AND owner_id = ?1";
        if mc_db::shared_store::change_over::started(tx)? {
            let globals = tx
                .prepare_cached(&format!("{DELETE} RETURNING global_id"))?
                .query_map([agent], |row| row.get::<_, Option<String>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows += globals.len();
            for id in globals.into_iter().flatten() {
                mc_db::shared_store::erase(tx, &id)?;
            }
        } else {
            rows += tx.execute(DELETE, [agent])?;
        }
        for sql in [
            format!("DELETE FROM memory_check_attempts WHERE json_extract(CASE WHEN json_valid(decision_key) THEN decision_key END, '$[5]') IN ({OWN_STAGE})"),
            format!("DELETE FROM memory_fact_block_links WHERE fact_id IN ({own_fact}) OR block_id IN
                (SELECT id FROM memory_fact_blocks WHERE publication_id IN ({OWN_PUBLICATION}))"),
            format!("DELETE FROM memory_pending_facts WHERE id IN ({own_fact})"),
            format!("DELETE FROM memory_fact_blocks WHERE publication_id IN ({OWN_PUBLICATION})"),
            format!("DELETE FROM memory_activity_ledger WHERE publication_id IN ({OWN_PUBLICATION})"),
            format!("DELETE FROM memory_publications WHERE publication_id IN ({OWN_PUBLICATION})"),
            format!("DELETE FROM memory_stage_attempts WHERE stage_key IN ({OWN_STAGE})"),
        ] {
            rows += tx.execute(&sql, rusqlite::params![agent, key])?;
        }
        Ok(rows)
    };
    let rows = writer.grouped(phase, |tx| apply(tx).map_err(|error| error.to_string()))? as u64;
    removed.held(phase, writer.last_held(), rows, true);
    removed.rows += rows;
    writer.finish()
}

/// Delete a table's rows with no rowids, by key, when the table is keyed by
/// the chat id.
fn apply_keyed_step(
    conn: &mut Connection,
    step: &Step,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    if !matches!(step.scope, Scope::Harness(_) | Scope::Session) {
        return Err(format!(
            "{} has no rowids and is not keyed by the session",
            step.table
        ));
    }
    apply_keyed(conn, step, session, removed)
}

/// The deletion steps: [`DELETED`], as far as the schema has each table.
/// Nothing else is deleted; a table the list does not know stops the
/// retire before it starts ([`super::decide`]).
fn steps(conn: &Connection) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for table in DELETED {
        // SQLite's own record of whether the table has rowids, not a
        // search of its SQL text, which a comment could fool.
        let found: Option<bool> = conn
            .query_row(
                "SELECT wr FROM pragma_table_list(?1) WHERE schema = 'main' AND type IN ('table', 'virtual')",
                [table.name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(keyed) = found {
            steps.push(Step {
                table: table.name.to_owned(),
                scope: table.scope,
                keyed,
            });
        }
    }
    Ok(steps)
}

/// Turn FTS5's `secure-delete` option of the message search index on or
/// off.
fn secure_delete(conn: &Connection, on: bool) -> Result<(), String> {
    set_message_secure_delete(conn, on)
        .map_err(|error| format!("message_history_fts secure-delete: {error}"))
}

/// Turn FTS5's `secure-delete` option of the message search index off when
/// its stored setting says it is on; otherwise write nothing.
fn secure_delete_off(conn: &Connection) -> Result<(), String> {
    if message_secure_delete(conn)
        .map_err(|error| format!("message_history_fts secure-delete: {error}"))?
    {
        secure_delete(conn, false)?;
    }
    Ok(())
}

fn indexed_by_session(conn: &Connection, table: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
            JOIN pragma_index_info(l.name) i WHERE i.seqno = 0 AND i.name = 'session_id' AND l.partial = 0)",
        [table],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

const PUBLICATIONS: &str =
    "SELECT publication_id FROM memory_publications WHERE source_session_id = ?1";

/// The rowids of the session's rows of the step's table, read without the
/// write lock.
fn discover(
    conn: &Connection,
    step: &Step,
    owner: &Owner<'_>,
    deletion: &DeleteRound,
) -> Result<Vec<i64>, String> {
    let Some(session) = owner.key() else {
        return Ok(Vec::new());
    };
    let rowids = |sql: &str| -> Result<Vec<i64>, String> {
        conn.prepare(sql)
            .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
            .map_err(|error| error.to_string())
    };
    let table = quoted(&step.table);
    match step.scope {
        Scope::Harness(_) if matches!(owner, Owner::Stored { .. }) => {
            stored_harness_rows(conn, step, owner)
        }
        Scope::Harness(_) => Ok(harness_rows(conn, &step.table, session)?
            .into_iter()
            .map(|(rowid, _)| rowid)
            .collect()),
        Scope::Session => session_rows(conn, &step.table, session),
        Scope::MessageText => {
            let Owner::Stored { id, .. } = owner else {
                return Err("the message text is keyed by its storage name".into());
            };
            let (rows, unowned) =
                message_rowids_for_retire(conn, id).map_err(|error| error.to_string())?;
            deletion
                .search_owners
                .lock()
                .expect("retire search owners")
                .extend(unowned);
            Ok(rows)
        }
        Scope::Publication | Scope::SourceSession => rowids(&format!(
            "SELECT rowid FROM {table} WHERE source_session_id = ?1 ORDER BY rowid"
        )),
        Scope::OfPublication => rowids(&format!(
            "SELECT rowid FROM {table} WHERE publication_id IN ({PUBLICATIONS}) ORDER BY rowid"
        )),
        Scope::FactLink => rowids(&format!("SELECT rowid FROM {table} WHERE {}", FACT_LINK)),
    }
}

/// The rowids of a message table with a harness column that the chat owns: a
/// row another harness wrote under the same id is not the chat's.
fn stored_harness_rows(
    conn: &Connection,
    step: &Step,
    owner: &Owner<'_>,
) -> Result<Vec<i64>, String> {
    let Owner::Stored { chat, id } = owner else {
        return Ok(Vec::new());
    };
    let mut ours: BTreeMap<String, bool> = BTreeMap::new();
    let mut rows = Vec::new();
    for (rowid, harness) in harness_rows(conn, &step.table, id.as_str())? {
        let own = match ours.get(&harness) {
            Some(&own) => own,
            None => {
                let (_, current) = storage_name::current_of(conn, &harness, id.as_str())
                    .map_err(|error| error.to_string())?;
                *ours.entry(harness).or_insert(current == *chat)
            }
        };
        if own {
            rows.push(rowid);
        }
    }
    Ok(rows)
}

/// The rowids of a table's rows of the session, for a table without a
/// harness column: through an index on `session_id` when there is one, else
/// by bounded rowid pages, as [`harness_rows`] does for the others.
fn session_rows(conn: &Connection, table: &str, session: &str) -> Result<Vec<i64>, String> {
    let quoted_table = quoted(table);
    if indexed_by_session(conn, table)? {
        return conn
            .prepare(&format!(
                "SELECT rowid FROM {quoted_table} WHERE session_id = ?1 ORDER BY rowid"
            ))
            .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
            .map_err(|error| error.to_string());
    }
    let mut found = Vec::new();
    let mut cursor = i64::MIN;
    loop {
        let rows: Vec<(i64, Option<String>)> = conn
            .prepare(&format!(
                "SELECT rowid, session_id FROM {quoted_table} WHERE rowid > ?1 ORDER BY rowid LIMIT 512"
            ))
            .and_then(|mut statement| {
                statement
                    .query_map([cursor], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(|error| error.to_string())?;
        let Some(last) = rows.last() else { break };
        cursor = last.0;
        found.extend(
            rows.into_iter()
                .filter(|(_, owner)| owner.as_deref() == Some(session))
                .map(|(rowid, _)| rowid),
        );
    }
    Ok(found)
}

const FACT_LINK: &str = "fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id IN (SELECT publication_id FROM memory_publications WHERE source_session_id = ?1))
     OR block_id IN (SELECT id FROM memory_fact_blocks WHERE publication_id IN (SELECT publication_id FROM memory_publications WHERE source_session_id = ?1))";

/// The statements that delete one row, checking again that it is the
/// chat's: `?1` is its rowid and `?2` the chat id.
fn statements(step: &Step) -> Vec<String> {
    let table = quoted(&step.table);
    let session_check = |extra: &str| {
        let extra = if extra.is_empty() {
            String::new()
        } else {
            format!(" AND ({extra})")
        };
        format!("DELETE FROM {table} WHERE rowid = ?1 AND session_id = ?2{extra}")
    };
    match step.scope {
        Scope::Harness(extra) => vec![session_check(extra)],
        Scope::Session => vec![session_check("")],
        // The full-text row and its map row go together.
        Scope::MessageText => vec![
            "DELETE FROM message_history_fts WHERE rowid = ?1 AND session_id = ?2".into(),
            "DELETE FROM message_fts_rowid_map WHERE fts_rowid = ?1 AND session_id = ?2".into(),
        ],
        Scope::Publication | Scope::SourceSession => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND source_session_id = ?2"
        )],
        Scope::OfPublication => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND publication_id IN ({})",
            PUBLICATIONS.replace("?1", "?2")
        )],
        Scope::FactLink => vec![format!(
            "DELETE FROM {table} WHERE rowid = ?1 AND ({})",
            FACT_LINK.replace("?1", "?2")
        )],
    }
}

fn apply(
    conn: &mut Connection,
    step: &Step,
    rows: &[i64],
    owner: &Owner<'_>,
    removed: &mut Removed,
) -> Result<(), String> {
    let Some(session) = owner.key() else {
        return Ok(());
    };
    // Deleting a tag makes the store's trigger write the `session_meta` row
    // of the id the tag carries. When that id is an earlier name of the chat,
    // no row was there and none may be left.
    let foreign_tag =
        step.table == "tags" && matches!(owner, Owner::Stored { chat, id } if id.as_str() != *chat);
    let statements = statements(step);
    let phase = format!("retire/{}", step.table);
    let deleted = batched(conn, &phase, rows, removed, |tx, rowid| {
        owner.check(tx)?;
        if step.table == "compartments" {
            let id: Option<i64> = tx
                .prepare_cached(
                    "DELETE FROM compartments WHERE rowid=?1 AND session_id=?2 RETURNING id",
                )
                .and_then(|mut statement| {
                    statement
                        .query_row(rusqlite::params![rowid, session], |row| row.get(0))
                        .optional()
                })
                .map_err(|error| error.to_string())?;
            return match id {
                Some(id) => metadata::erase_exact(tx, metadata::compartment_keys(id))
                    .map(|rows| rows + 1)
                    .map_err(|error| error.to_string()),
                None => Ok(0),
            };
        }
        let had_meta = foreign_tag && has_session_meta(tx, session)?;
        let mut deleted = 0;
        for sql in &statements {
            if step.table == "memory_observations"
                && mc_db::shared_store::change_over::started(tx).map_err(|e| e.to_string())?
            {
                let global = tx
                    .prepare_cached(&format!("{sql} RETURNING global_id"))
                    .and_then(|mut statement| {
                        statement
                            .query_row(rusqlite::params![rowid, session], |row| {
                                row.get::<_, Option<String>>(0)
                            })
                            .optional()
                    })
                    .map_err(|e| e.to_string())?;
                deleted += u64::from(global.is_some());
                if let Some(Some(global)) = global {
                    mc_db::shared_store::erase(tx, &global).map_err(|e| e.to_string())?;
                }
                continue;
            }
            let mut statement = tx.prepare_cached(sql).map_err(|e| e.to_string())?;
            let changed = statement
                .execute(rusqlite::params![rowid, session])
                .map_err(|e| format!("{}: {e}", step.table))?;
            deleted += changed as u64;
        }
        if foreign_tag && !had_meta {
            tx.prepare_cached("DELETE FROM session_meta WHERE session_id = ?1")
                .and_then(|mut statement| statement.execute([session]))
                .map_err(|error| error.to_string())?;
        }
        Ok(deleted)
    })?;
    removed.rows += deleted;
    Ok(())
}

fn has_session_meta(conn: &Connection, session: &str) -> Result<bool, String> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM session_meta WHERE session_id = ?1)")
        .and_then(|mut statement| statement.query_row([session], |row| row.get(0)))
        .map_err(|error| error.to_string())
}

/// How many rows one statement of [`apply_keyed`] deletes at most.
const KEYED_CHUNK: usize = 256;

/// Delete the session's rows of a table without rowids, by key, in the
/// mover's bounded write transactions, until none is left. Such tables keep
/// per-session state, some of it in large values (the chunks of a session's
/// metadata and of its cached render), so each transaction deletes at most
/// the adaptive bound's number of rows: one at first, then as many as the
/// measured time allows, like every other step. Their key always starts
/// with the session.
fn apply_keyed(
    conn: &mut Connection,
    step: &Step,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let key: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")
        .and_then(|mut statement| {
            statement
                .query_map([&step.table], |row| row.get(0))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    let key = key
        .iter()
        .map(|name| quoted(name))
        .collect::<Vec<_>>()
        .join(", ");
    let table = quoted(&step.table);
    let mut filter = "session_id = ?1".to_owned();
    if let Scope::Harness(extra) = step.scope {
        if !extra.is_empty() {
            filter.push_str(&format!(" AND ({extra})"));
        }
    }
    let sql = format!(
        "DELETE FROM {table} WHERE ({key}) IN (SELECT {key} FROM {table} WHERE {filter} LIMIT ?2)"
    );
    let phase = format!("retire/{}", step.table);
    let mut writer = Writer::new(conn)?;
    let mut first = true;
    loop {
        let mut deleted = 0u64;
        let mut done = false;
        let limit = writer.limit(&phase);
        writer.grouped(&phase, |tx| {
            let started = Instant::now();
            let mut count = 0;
            while count < limit && (count == 0 || write_window_open(started)) {
                // A statement takes at most what is left of the bound, and
                // at most a chunk, so one statement never runs long.
                let take = (limit - count).min(KEYED_CHUNK);
                let mut statement = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
                let changed = statement
                    .execute(rusqlite::params![session, take as i64])
                    .map_err(|e| format!("{}: {e}", step.table))?;
                deleted += changed as u64;
                count += changed;
                if changed < take {
                    done = true;
                    break;
                }
            }
            // The bound counts rows; a transaction that found none still
            // counts as one unit of work.
            Ok(count.max(1))
        })?;
        removed.rows += deleted;
        removed.held(&phase, writer.last_held(), deleted, first);
        first = false;
        #[cfg(test)]
        interrupt::after_batch()?;
        if done {
            break;
        }
    }
    writer.finish()
}

/// Run `write` for each of `rows` in the mover's bounded write
/// transactions: each takes as many rows as fit its window, and the lock is
/// left free between them. Returns the sum of what `write` returned.
fn batched(
    conn: &mut Connection,
    phase: &str,
    rows: &[i64],
    removed: &mut Removed,
    write: impl Fn(&Connection, i64) -> Result<u64, String>,
) -> Result<u64, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut rows = rows.iter().copied();
    let mut pending = rows.next();
    let mut total = 0;
    let mut writer = Writer::new(conn)?;
    let mut first = true;
    while pending.is_some() {
        let limit = writer.limit(phase);
        let mut changed = 0u64;
        let mut written = 0u64;
        writer.grouped(phase, |tx| {
            let started = Instant::now();
            let mut count = 0;
            while count < limit && (count == 0 || write_window_open(started)) {
                let Some(rowid) = pending else { break };
                changed += write(tx, rowid)?;
                pending = rows.next();
                count += 1;
                written += 1;
            }
            Ok(count)
        })?;
        total += changed;
        removed.held(phase, writer.last_held(), written, first);
        first = false;
        #[cfg(test)]
        interrupt::after_batch()?;
    }
    writer.finish()?;
    Ok(total)
}

fn scrub_import(conn: &mut Connection, session: &str, removed: &mut Removed) -> Result<(), String> {
    for step in IMPORT_SCRUB {
        let pending = step
            .pending_rows(conn, session)
            .map_err(|e| e.to_string())?;
        let sql = step.erase_row_sql();
        let phase = format!("retire/{}", step.table);
        let changed = batched(conn, &phase, &pending, removed, |tx, rowid| {
            tx.prepare_cached(&sql)
                .and_then(|mut stmt| stmt.execute(rusqlite::params![rowid, session]))
                .map(|n| n as u64)
                .map_err(|e| e.to_string())
        })?;
        match step.action {
            ImportAction::Delete => removed.rows += changed,
            ImportAction::Tombstone { .. } => removed.scrubbed += changed,
        }
    }
    Ok(())
}

/// Clear the chat excerpt of the session's classification rows, which stay
/// because they are about project memories.
fn clear_excerpts(
    conn: &mut Connection,
    session: &str,
    removed: &mut Removed,
) -> Result<(), String> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memory_classification_items'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if exists.is_none() {
        return Ok(());
    }
    let rows: Vec<i64> = conn
        .prepare(
            "SELECT rowid FROM memory_classification_items
              WHERE source_session_id = ?1 AND excerpt IS NOT NULL ORDER BY rowid",
        )
        .and_then(|mut statement| statement.query_map([session], |row| row.get(0))?.collect())
        .map_err(|error| error.to_string())?;
    let cleared = batched(conn, "retire/excerpts", &rows, removed, |tx, rowid| {
        tx.prepare_cached(
            "UPDATE memory_classification_items SET excerpt = NULL
              WHERE rowid = ?1 AND source_session_id = ?2",
        )
        .and_then(|mut statement| statement.execute(rusqlite::params![rowid, session]))
        .map(|changed| changed as u64)
        .map_err(|e| e.to_string())
    })?;
    removed.excerpts += cleared;
    Ok(())
}

/// A test stops a deletion after a number of committed batches, the way a
/// restart would cut it off.
#[cfg(test)]
pub(crate) mod interrupt {
    use std::cell::Cell;

    thread_local! {
        static AFTER: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Stop the next deletion on this thread right after its `batches`-th
    /// commit from now (at least one).
    pub(crate) fn after(batches: usize) {
        AFTER.with(|after| after.set(Some(batches.max(1))));
    }

    /// Forget a stop that a delete with fewer batches never reached.
    pub(crate) fn clear() {
        AFTER.with(|after| after.set(None));
    }

    pub(super) fn after_batch() -> Result<(), String> {
        AFTER.with(|after| match after.get() {
            Some(1) => {
                after.set(None);
                Err("interrupted".into())
            }
            Some(left) => {
                after.set(Some(left - 1));
                Ok(())
            }
            None => Ok(()),
        })
    }
}
