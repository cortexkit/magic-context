//! The install of a snapshot on the receiver, as the offline mover's write
//! plan ([`crate::move_batches`]): staged in `schema_migrations_meta` under
//! a key for the cut and the session, then applied in short transactions
//! that each advance the plan's cursor, so a crash resumes where it stopped
//! and no batch is applied twice. A cut is one move attempt; its id comes
//! with every step of that move, so two attempts never share a plan.
//!
//! The plan first deletes the receiver's rows in the session's selection,
//! children before parents, then inserts the snapshot's rows, parents
//! before children. A reference is resolved when its row is inserted, by a
//! subquery on the receiver's rows for the session, so the plan binds no
//! row id of either machine. Publications are appended to the receiver's
//! backlog in their rank order. A fact waiting for a second turn is
//! inserted `in_flight` under the cut's reservation, so no second turn on
//! the receiver takes it before the move activates; every other fact keeps
//! its state and has no reservation.

use std::collections::HashMap;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, ToSql, TransactionBehavior};
use serde_json::{json, Map, Value};

use super::moved::{self, Install, Mark, Reassigned, Scope, SessionKey, Table, MOVED, NOT_MOVED};
use super::snapshot::{quoted, scope_sql, stored, table_scope_sql, BaselineForm, Rows, Snapshot};
use crate::move_batches::{self, Plan};
use crate::moved_numbers;
use crate::storage_name::{self, StorageId, StorageName};

/// The key the install's plan and progress are saved under.
pub(crate) const KEY_PREFIX: &str = "agent_data_install:";

pub fn key(cut: &str, harness: &str, session: &str) -> String {
    format!("{KEY_PREFIX}{}", json!([cut, harness, session]))
}

pub(crate) fn holds_move(harness: &str, session: &str, cut: &str) -> String {
    format!("chat_held: {harness}/{session} is held by install or restore cut {cut}; nothing of the chat was changed; run the same request again later")
}

/// A durable install claim of this exact name, regardless of runner.
pub(crate) fn owner(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> Result<Option<String>, String> {
    let plans = crate::retire::rows::unfinished_plans(conn, session).map_err(|e| e.to_string())?;
    Ok(plans.into_iter().find_map(|plan| {
        let [cut, held_harness, held_session] =
            serde_json::from_str::<[String; 3]>(plan.strip_prefix(KEY_PREFIX)?).ok()?;
        (held_harness == harness && held_session == session).then_some(cut)
    }))
}

/// Read the exact name's fence and any runner progress named by its retire
/// index in one statement. A completed fence does not hold a name. The
/// index is by session ID, so a progress row must match the harness too.
pub(crate) const MOVER_HOLD_QUERY: &str =
    "SELECT key, value FROM schema_migrations_meta WHERE key = ?1
    UNION ALL
    SELECT names.value, (SELECT value FROM schema_migrations_meta WHERE key = names.value)
    FROM json_each((SELECT CASE WHEN json_valid(value) THEN value END
                    FROM schema_migrations_meta WHERE key = ?2)) names
    WHERE names.value GLOB (?3 || '*')";

pub(super) fn mover_holds(conn: &Connection, at: &SessionRef) -> Result<bool, String> {
    use crate::{move_in, retire::rows};

    let fence = move_in::fence_key(&at.harness, &at.session);
    let progress = move_in::runner_progress_key(&at.harness, &at.session);
    let index = rows::plan_key(&at.session);
    let read = || -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(MOVER_HOLD_QUERY)?;
        let mut rows = stmt.query(params![fence, index, move_in::RUNNER_PROGRESS_PREFIX])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let raw: Option<String> = row.get(1)?;
            let body = raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            if key == fence {
                if body.is_some_and(|body| body["state"] == "moving") {
                    return Ok(true);
                }
            } else if key == progress
                || body.is_some_and(|body| {
                    body["target"]["harness"] == at.harness
                        && body["target"]["session"] == at.session
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    };
    read().map_err(|e| e.to_string())
}

pub(crate) enum ClaimRefusal {
    Retired(SessionRef),
    Mover(usize),
}

/// The first context write of activation (including a retry that had not
/// claimed yet). A retire or a runner move that wins the write lock first
/// must be observed before any of the cut's names are taken.
pub(crate) fn claim(
    conn: &mut Connection,
    cut: &str,
    claims: &[SessionRef],
) -> Result<Option<ClaimRefusal>, String> {
    use crate::retire::rows;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    #[cfg(feature = "context-db-timing")]
    let (started, changes) = (std::time::Instant::now(), tx.total_changes());
    for at in claims {
        if rows::closed_chat(&tx, &at.session).map_err(|e| e.to_string())? {
            return Ok(Some(ClaimRefusal::Retired(at.clone())));
        }
    }
    for (index, at) in claims.iter().enumerate() {
        if mover_holds(&tx, at)? {
            return Ok(Some(ClaimRefusal::Mover(index)));
        }
    }
    for at in claims {
        rows::name_plan(
            &tx,
            std::slice::from_ref(&at.session),
            &key(cut, &at.harness, &at.session),
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    #[cfg(feature = "context-db-timing")]
    crate::context_db::timing::transaction(
        "install/claim",
        conn.total_changes() - changes,
        started.elapsed(),
    );
    Ok(None)
}

/// Undo [`claim`] for an install that will not run: an abort of its cut.
/// The key is read first, and nothing is written when there is no claim
/// to remove, so an abort with nobody retired runs no write statement and
/// cannot fail on a store whose write lock another connection holds.
pub(super) fn unclaim(conn: &Connection, session: &str, plan_key: &str) -> Result<(), String> {
    let named = crate::retire::rows::unfinished_plans(conn, session).map_err(|e| e.to_string())?;
    if !named.iter().any(|plan| plan == plan_key) {
        return Ok(());
    }
    crate::retire::rows::unname_plan(conn, &[session.to_owned()], plan_key)
        .map_err(|e| e.to_string())
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    /// Also used on a first install, where there is no closed copy to discard.
    SameLineage,
    /// A restore over a copy released by a different cut.
    OtherLineage,
}

impl Mode {
    pub(super) fn discards_lineage(self) -> bool {
        matches!(self, Self::OtherLineage)
    }
}

/// Stage an install directly in tests that exercise the write plan.
#[cfg(test)]
pub(super) fn stage(
    conn: &mut Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
) -> Result<(), String> {
    prepare(conn, incoming, cut, mode)?.stage(conn)?;
    unclaim(
        conn,
        &incoming.header.session,
        &key(cut, &incoming.header.harness, &incoming.header.session),
    )
}

/// The statements the trial exercises are the ones activation stages.
pub(super) struct InstallPlan {
    pub steps: Vec<Step>,
    cut: String,
    harness: String,
    session: String,
    pub legacy_key: bool,
    raw_fallback: Option<String>,
}

impl InstallPlan {
    pub fn stage(self, conn: &mut Connection) -> Result<(), String> {
        let plan = Plan::default();
        // The plan names the chat id it writes rows into, so a batch of it
        // is refused once that id is closed by a retire.
        plan.guard(&[&self.session]);
        for step in self.steps {
            plan.phase(&step.phase);
            let args: Vec<&dyn ToSql> = step.args.iter().map(|arg| arg as &dyn ToSql).collect();
            plan.execute(&step.sql, &args)
                .map_err(|error| error.to_string())?;
        }
        let key = key(&self.cut, &self.harness, &self.session);
        let mut record = json!({"cut": self.cut, "harness": self.harness, "session": self.session});
        if let Some(raw) = self.raw_fallback {
            record["baseline"] = raw.into();
        }
        plan.stage(conn, &key, record)
    }
}

pub(super) fn prepare(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
) -> Result<InstallPlan, String> {
    prepare_recovery(conn, incoming, cut, mode, false)
}

pub(super) fn prepare_recovery(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
    needs_raw: bool,
) -> Result<InstallPlan, String> {
    let aliases = project_aliases(conn)?;
    let steps = plan_steps(conn, incoming, cut, mode, &aliases)?;
    let legacy_key = incoming.rows.tables.iter().flatten().any(|row| {
        crate::legacy_projects::PROJECT_COLUMNS
            .iter()
            .any(|column| {
                row.get(*column)
                    .and_then(Value::as_str)
                    .is_some_and(|project| {
                        crate::legacy_projects::is_legacy_key(
                            aliases.get(project).map_or(project, String::as_str),
                        )
                    })
            })
    });
    // The body's own digest covers the list of numbers, which no comparison
    // of a chat's rows reads.
    let numbered = !incoming.rows.table(moved_numbers::TABLE).is_empty();
    let raw_fallback = if needs_raw && (numbered || !aliases.is_empty()) {
        let mut rows = incoming.rows.clone();
        let mut changed = numbered;
        for row in rows.tables.iter_mut().flatten() {
            for name in crate::legacy_projects::PROJECT_COLUMNS {
                if let Some(field) = row.get_mut(*name) {
                    if let Some(value) = field.as_str().and_then(|project| aliases.get(project)) {
                        *field = Value::String(value.clone());
                        changed = true;
                    }
                }
            }
        }
        changed.then(|| rows.baseline(BaselineForm::Raw))
    } else {
        None
    };
    Ok(InstallPlan {
        steps,
        legacy_key,
        cut: cut.to_owned(),
        harness: incoming.header.harness.clone(),
        session: incoming.header.session.clone(),
        raw_fallback,
    })
}

/// Apply what is left of a staged install. False when no plan is staged
/// under `key`, or its staging was interrupted: the caller stages it again
/// from the snapshot, which an interrupted staging pass leaves safe to do,
/// since it changed no session rows.
pub fn resume(conn: &mut Connection, key: &str) -> Result<bool, String> {
    move_batches::resume(conn, key)
}

/// Older in-progress installs recorded the expected raw body digest in the
/// write cursor if a recorded join changed a project id. Otherwise they
/// expected the incoming snapshot's raw body digest. An install whose body
/// lists numbers records its digest without them.
pub(super) fn done(conn: &Connection, key: &str, incoming: &str) -> Result<Option<String>, String> {
    Ok(move_batches::record(conn, key)?
        .filter(|record| record["state"] == "done")
        .map(|record| record["baseline"].as_str().unwrap_or(incoming).to_owned()))
}

const CHAT_COMPLETE: &str = "chat_complete";

pub(super) fn completed(
    conn: &Connection,
    key: &str,
    incoming: &str,
) -> Result<Option<String>, String> {
    Ok(move_batches::record(conn, key)?
        .filter(|record| record["state"] == "done" && record[CHAT_COMPLETE] == true)
        .map(|record| record["baseline"].as_str().unwrap_or(incoming).to_owned()))
}

pub(super) fn finish_chat(conn: &Connection, key: &str) -> Result<bool, String> {
    // The chat's install is complete, including the separate runner-state
    // clear. Record it before releasing ownership so recovery never clears
    // state a local move wrote after that release.
    let updated = conn
        .execute(
            "UPDATE schema_migrations_meta SET value=json_set(value, ?2, json('true'))
         WHERE key=?1 AND json_extract(value,'$.state')='done'",
            params![key, format!("$.{CHAT_COMPLETE}")],
        )
        .map_err(|error| error.to_string())?;
    Ok(updated == 1)
}

/// Finish the context half only after the old runner state has been cleared.
pub(super) fn release_chat(
    tx: &Connection,
    harness: &str,
    session: &str,
    cut: &str,
    plan: &str,
) -> Result<Option<usize>, String> {
    let released = tx
        .execute(
            &format!(
                "UPDATE memory_pending_facts SET state = 'retryable', reserved_stage_key = NULL
             WHERE state = 'in_flight' AND reserved_stage_key = ?3 AND publication_id IN ({})",
                moved::publications()
            ),
            params![session, harness, moved::reservation(cut)],
        )
        .map_err(|error| error.to_string())?;
    if !finish_chat(tx, plan)? {
        return Ok(None);
    }
    crate::retire::rows::unname_plan(tx, &[session.to_owned()], plan)
        .map_err(|error| error.to_string())?;
    Ok(Some(released))
}

/// Check that this store can hold every row of `incoming`: each carried
/// column exists, and none of the store's NOT NULL columns is null in the
/// body. The decoder already checked the rows against the moved list.
pub fn check_store(conn: &Connection, incoming: &Snapshot) -> Result<(), String> {
    for (table, rows) in MOVED.iter().zip(&incoming.rows.tables) {
        let not_null: HashMap<String, bool> = conn
            .prepare("SELECT name, \"notnull\" FROM pragma_table_info(?1)")
            .and_then(|mut statement| {
                statement
                    .query_map(params![table.name], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(|error| error.to_string())?;
        for column in table.carried() {
            let Some(required) = not_null.get(column.name) else {
                return Err(format!(
                    "{}.{} does not exist in this store",
                    table.name, column.name
                ));
            };
            if *required && rows.iter().any(|row| row[column.name].is_null()) {
                return Err(format!(
                    "a {} row has no {}, which this store requires",
                    table.name, column.name
                ));
            }
        }
    }
    Ok(())
}

/// One write of the plan.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Step {
    pub phase: String,
    pub sql: String,
    pub args: Vec<SqlValue>,
}

/// The plan's writes, in order.
#[cfg(test)]
pub(super) fn steps(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
) -> Result<Vec<Step>, String> {
    plan_steps(conn, incoming, cut, mode, &project_aliases(conn)?)
}

fn project_aliases(conn: &Connection) -> Result<HashMap<String, String>, String> {
    crate::legacy_projects::joins::project_aliases(conn)
}

fn plan_steps(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
    aliases: &HashMap<String, String>,
) -> Result<Vec<Step>, String> {
    let harness = incoming.header.harness.as_str();
    let session = incoming.header.session.as_str();
    let mut steps = Vec::new();
    // Read these before deleting facts or first-turn rows that establish
    // eligibility. The same lineage replaces only backlog. A different
    // lineage replaces the whole timeline, including decided publications.
    let selection = match mode {
        Mode::SameLineage => moved::publications(),
        Mode::OtherLineage => moved::OWNED_PUBLICATIONS.into(),
    };
    let publications: Vec<String> = conn
        .prepare(&format!(
            "SELECT publication_id FROM memory_publications
             WHERE publication_id IN ({selection}) ORDER BY commit_order"
        ))
        .and_then(|mut statement| {
            statement
                .query_map(params![session, harness], |row| row.get(0))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    // Remove tags and chunks before the host metadata that their delete
    // triggers can touch. Only a restore over another lineage does this.
    if mode.discards_lineage() {
        let index = index_name(conn, harness, session).map_err(|error| error.to_string())?;
        let derived = |name| matches!(name, "session_meta" | "session_meta_collection_revisions");
        for other in NOT_MOVED.iter().filter(|other| !derived(other.name)) {
            if let Install::DeletedOnOtherLineage(key, _) = other.install {
                let before = steps.len();
                deletes(
                    conn,
                    &mut steps,
                    other.name,
                    key.predicate(),
                    kept_under(other.name, key, &index, session, harness).as_slice(),
                )?;
                if other.name == "message_history_index" && steps.len() > before {
                    // Delete the gap record in the same batch as the watermark:
                    // its ranges belong to the transcript being discarded.
                    steps.push(Step {
                        phase: "agent_data/delete/message_history_index".into(),
                        sql: "DELETE FROM schema_migrations_meta WHERE key=?1".into(),
                        args: vec![SqlValue::Text(crate::metadata_keys::search_gaps::key(
                            session,
                        ))],
                    });
                }
            }
        }
        // The triggers write the metadata under the name on the deleted row,
        // which after a harness switch is the one the chat had before it.
        let mut names = vec![(session, harness)];
        if index.session() != session {
            names.push((index.session(), index.harness()));
        }
        for other in NOT_MOVED.iter().filter(|other| derived(other.name)) {
            if let Install::DeletedOnOtherLineage(key, _) = other.install {
                for (session, harness) in &names {
                    // A delete trigger can create the metadata even if there
                    // was no row to count while building the plan.
                    steps.push(Step {
                        phase: format!("agent_data/delete/{}", other.name),
                        sql: format!(
                            "DELETE FROM {} WHERE {}",
                            quoted(other.name),
                            key.predicate()
                        ),
                        args: session_args(key, session, harness)
                            .into_iter()
                            .map(|arg| SqlValue::Text(arg.to_owned()))
                            .collect(),
                    });
                }
            }
        }
    }
    for table in MOVED.iter().rev() {
        let mut late_vectors = Vec::new();
        if table.name == "compartments" {
            // Clear rows derived from the receiver's old summaries before replacing them.
            for other in NOT_MOVED {
                let scope = match other.install {
                    Install::DeletedWithCompartments
                        if other.name == "compartment_chunk_embeddings" =>
                    {
                        late_vectors.extend(vector_deletes(conn, &mut steps, session, harness)?);
                        continue;
                    }
                    Install::DeletedWithCompartments => Scope::Compartment,
                    Install::DeletedForSession => Scope::Session(""),
                    Install::Untouched(_) | Install::DeletedOnOtherLineage(..) => continue,
                };
                deletes(
                    conn,
                    &mut steps,
                    other.name,
                    &scope_sql(scope),
                    &[session, harness],
                )?;
            }
        }
        match table.scope {
            Scope::Session(_) | Scope::Compartment => deletes(
                conn,
                &mut steps,
                table.name,
                &table_scope_sql(table),
                &[session, harness],
            )?,
            Scope::Publication(filter) => {
                let scope = match mode {
                    Mode::SameLineage if !filter.is_empty() => {
                        format!("publication_id = ?3 AND {filter}")
                    }
                    _ => "publication_id = ?3".into(),
                };
                for publication in &publications {
                    deletes(
                        conn,
                        &mut steps,
                        table.name,
                        &scope,
                        &[session, harness, publication.as_str()],
                    )?;
                }
            }
            Scope::PublicationFact => {
                for publication in &publications {
                    deletes(
                        conn,
                        &mut steps,
                        table.name,
                        "fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id = ?3)",
                        &[session, harness, publication.as_str()],
                    )?;
                }
            }
        }
        steps.extend(late_vectors);
    }
    steps.extend(insert_steps(
        conn,
        &incoming.rows,
        harness,
        session,
        Some(cut),
        aliases,
    )?);
    Ok(steps)
}

fn vector_deletes(
    conn: &Connection,
    steps: &mut Vec<Step>,
    session: &str,
    harness: &str,
) -> Result<Vec<Step>, String> {
    let names = || {
        [
            SqlValue::Text(session.into()),
            SqlValue::Text(harness.into()),
        ]
    };
    let mut statement = conn
        .prepare(
            "SELECT c.id, e.id FROM compartments c
           LEFT JOIN compartment_chunk_embeddings e ON e.compartment_id=c.id
             AND e.session_id=c.session_id AND e.harness=c.harness
         WHERE c.session_id=?1 AND c.harness=?2 ORDER BY c.id, e.id",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([session, harness], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
        })
        .map_err(|error| error.to_string())?;
    let mut parents = Vec::new();
    for row in rows {
        let (parent, vector) = row.map_err(|error| error.to_string())?;
        if parents.last() != Some(&parent) {
            parents.push(parent);
        }
        if let Some(vector) = vector {
            let [session, harness] = names();
            steps.push(Step {
                phase: "agent_data/delete/compartment_chunk_embeddings".into(),
                sql: "DELETE FROM compartment_chunk_embeddings
                      WHERE id=?1 AND compartment_id=?2 AND session_id=?3 AND harness=?4
                        AND EXISTS (SELECT 1 FROM compartments c
                          WHERE c.id=?2 AND c.session_id=?3 AND c.harness=?4)"
                    .into(),
                args: vec![
                    SqlValue::Integer(vector),
                    SqlValue::Integer(parent),
                    session,
                    harness,
                ],
            });
        }
    }
    // Upkeep can add vectors after the plan is written. Sweep in groups once
    // the old summaries are gone, so upkeep can no longer write for them.
    parents
        .chunks(200)
        .map(|parents| {
            let [session, harness] = names();
            Ok(Step {
                phase: "agent_data/clear/late_summary_vectors".into(),
                sql: "DELETE FROM compartment_chunk_embeddings
                  WHERE compartment_id IN (SELECT value FROM json_each(?3))
                    AND session_id=?1 AND harness=?2
                    AND NOT EXISTS (SELECT 1 FROM compartments c WHERE c.id=compartment_id)"
                    .into(),
                args: vec![
                    session,
                    harness,
                    SqlValue::Text(
                        serde_json::to_string(parents).map_err(|error| error.to_string())?,
                    ),
                ],
            })
        })
        .collect()
}

fn insert_steps(
    conn: &Connection,
    rows: &Rows,
    harness: &str,
    session: &str,
    cut: Option<&str>,
    aliases: &HashMap<String, String>,
) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (table, rows) in MOVED.iter().zip(&rows.tables) {
        for row in rows {
            if table.name == moved_numbers::TABLE {
                let cut = cut.expect("the move snapshot carries its number meanings");
                steps.extend(numbers(conn, table, row, harness, session, cut, aliases)?);
            } else {
                steps.push(insert(table, row, harness, session, cut, aliases));
            }
        }
    }
    Ok(steps)
}

/// Within the caller's transaction, add a chat that neither backup store
/// had. No remote sender is waiting for these rows, so no move is recorded.
pub(crate) fn restore_rows(
    conn: &Connection,
    rows: &Rows,
    harness: &str,
    session: &str,
) -> rusqlite::Result<()> {
    let aliases = HashMap::new();
    for (table, rows) in MOVED.iter().zip(&rows.tables) {
        for row in rows {
            let step = insert(table, row, harness, session, None, &aliases);
            conn.prepare_cached(&step.sql)?
                .execute(params_from_iter(step.args))?;
        }
    }
    Ok(())
}

pub(super) fn session_args<'a>(
    key: SessionKey,
    session: &'a str,
    harness: &'a str,
) -> Vec<&'a str> {
    match key {
        SessionKey::Id => vec![session],
        SessionKey::HarnessAndId => vec![session, harness],
    }
}

/// Where this computer keeps the chat's message index. After a harness switch
/// that is under the name the chat had before. A name that a switch left has
/// none; [`super::snapshot::left_by_switch`] refused it before any plan.
pub(super) fn index_name(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<StorageName> {
    Ok(storage_name::storage_of(conn, harness, session)?
        .expect("a name that a switch left is refused before its install is planned"))
}

/// The arguments of `key`'s predicate for the rows of `table` that belong to
/// the chat whose index is `index`.
pub(super) fn kept_under<'a>(
    table: &str,
    key: SessionKey,
    index: &'a StorageName,
    session: &'a str,
    harness: &'a str,
) -> Vec<&'a str> {
    if storage_name::TABLES.contains(&table) {
        session_args(key, index.session(), index.harness())
    } else {
        session_args(key, session, harness)
    }
}

/// One delete per row in `scope`, each of one row, so a plan unit stays at
/// most one row write per statement like the inserts.
fn deletes(
    conn: &Connection,
    steps: &mut Vec<Step>,
    table: &str,
    scope: &str,
    args: &[&str],
) -> Result<(), String> {
    if table == "message_history_fts" {
        let [session] = args else {
            return Err("search index install deletion requires one chat id".into());
        };
        let stored = StorageId::stored((*session).to_owned());
        let (rowids, _) = crate::move_batches::message_rowids_for_retire(conn, &stored)
            .map_err(|error| error.to_string())?;
        // Already-saved pre-upgrade plans still replay their session predicate
        // delete; only newly prepared plans carry explicit rowids.
        for rowid in rowids {
            steps.push(Step {
                phase: "agent_data/delete/message_history_fts".into(),
                sql: "DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2".into(),
                args: vec![
                    SqlValue::Integer(rowid),
                    SqlValue::Text((*session).to_owned()),
                ],
            });
        }
        return Ok(());
    }
    let quoted_table = quoted(table);
    let count: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM {quoted_table} WHERE {scope}"),
            params_from_iter(args),
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if count == 0 {
        return Ok(());
    }
    let without_rowid: bool = conn
        .query_row(
            "SELECT wr FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let key = if without_rowid {
        let keys = conn
            .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")
            .and_then(|mut s| {
                s.query_map([table], |row| Ok(quoted(&row.get::<_, String>(0)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?;
        keys.join(", ")
    } else {
        "rowid".into()
    };
    let sql = format!("DELETE FROM {quoted_table} WHERE ({key}) IN (SELECT {key} FROM {quoted_table} WHERE {scope} LIMIT 1)");
    for _ in 0..count {
        steps.push(Step {
            phase: format!("agent_data/delete/{table}"),
            sql: sql.clone(),
            args: args
                .iter()
                .map(|arg| SqlValue::Text((*arg).to_owned()))
                .collect(),
        });
    }
    Ok(())
}

/// Store what the chat's old numbers mean, without those that mean the same
/// memory or note here. A chat with none left gets no row. A memory that
/// arrives between this plan and its last write changes nothing: the stored
/// pair is looked up again whenever the chat uses its number.
fn numbers(
    conn: &Connection,
    table: &Table,
    row: &Map<String, Value>,
    harness: &str,
    session: &str,
    cut: &str,
    aliases: &HashMap<String, String>,
) -> Result<[Step; 2], String> {
    let mut row = row.clone();
    let memories = row["memories"].as_str().expect("a decoded list is text");
    let left = moved_numbers::unclear_here(conn, memories).map_err(|error| error.to_string())?;
    row.insert("memories".into(), left.into());
    Ok([
        insert(table, &row, harness, session, Some(cut), aliases),
        Step {
            phase: format!("agent_data/clear/{}", table.name),
            sql: moved_numbers::DELETE_EMPTY.into(),
            args: [session, harness]
                .map(|arg| SqlValue::Text(arg.to_owned()))
                .into(),
        },
    ])
}

fn insert(
    table: &Table,
    row: &Map<String, Value>,
    harness: &str,
    session: &str,
    cut: Option<&str>,
    aliases: &HashMap<String, String>,
) -> Step {
    let state = table
        .columns
        .iter()
        .find(|column| column.mark == Mark::Reassigned(Reassigned::FactState))
        .and_then(|column| row.get(column.name))
        .and_then(Value::as_str);
    let waiting = state == Some("retryable");
    let mut columns = Vec::new();
    let mut values = Vec::new();
    let mut args = Vec::new();
    for column in table.columns {
        let value = match column.mark {
            Mark::Excluded(_) => continue,
            Mark::Value => {
                let value = &row[column.name];
                args.push(
                    match (column.name, value.as_str().and_then(|key| aliases.get(key))) {
                        // Only project_path is carried today. Use the same
                        // project column list as the mover for later tables.
                        (column, Some(canonical))
                            if crate::legacy_projects::PROJECT_COLUMNS.contains(&column) =>
                        {
                            SqlValue::Text(canonical.clone())
                        }
                        _ => stored(value),
                    },
                );
                "?".to_owned()
            }
            Mark::Reference { table: target, .. } => {
                let key = &row[column.name];
                if key.is_null() {
                    args.push(SqlValue::Null);
                    "?".to_owned()
                } else {
                    resolve(
                        moved::table(target).expect("references name moved tables"),
                        key,
                        harness,
                        session,
                        &mut args,
                    )
                }
            }
            Mark::Reassigned(Reassigned::SessionId) => {
                args.push(SqlValue::Text(session.to_owned()));
                "?".to_owned()
            }
            Mark::Reassigned(Reassigned::Harness) => {
                args.push(SqlValue::Text(harness.to_owned()));
                "?".to_owned()
            }
            // Appended after the receiver's own publications, in the order
            // the plan inserts them, which is their rank.
            Mark::Reassigned(Reassigned::CommitOrder) => {
                "(SELECT COALESCE(MAX(commit_order), 0) + 1 FROM memory_publications)".to_owned()
            }
            Mark::Reassigned(Reassigned::FactState) => {
                let state = if waiting && cut.is_some() {
                    "in_flight"
                } else {
                    state.expect("a decoded fact has a state")
                };
                args.push(SqlValue::Text(state.to_owned()));
                "?".to_owned()
            }
            Mark::Reassigned(Reassigned::MemoryNumbers) => {
                args.push(stored(&row[column.name]));
                "?".to_owned()
            }
            Mark::Reassigned(Reassigned::NoteNumbers) => {
                args.push(stored(&row[column.name]));
                args.extend([session, harness].map(|arg| SqlValue::Text(arg.to_owned())));
                moved_numbers::INSTALL_NOTES.to_owned()
            }
            Mark::Reassigned(Reassigned::Reservation) => {
                args.push(cut.filter(|_| waiting).map_or(SqlValue::Null, |cut| {
                    SqlValue::Text(moved::reservation(cut))
                }));
                "?".to_owned()
            }
        };
        columns.push(quoted(column.name));
        values.push(value);
    }
    Step {
        phase: format!("agent_data/insert/{}", table.name),
        sql: format!(
            "INSERT INTO {} ({}) VALUES ({})",
            quoted(table.name),
            columns.join(", "),
            values.join(", ")
        ),
        args,
    }
}

/// The SQL that finds, on the receiver, the session's row of `target` with
/// natural key `key`, pushing its bound values onto `args` in the order
/// they appear.
fn resolve(
    target: &Table,
    key: &Value,
    harness: &str,
    session: &str,
    args: &mut Vec<SqlValue>,
) -> String {
    let id = target.id.expect("a referenced table names its id column");
    // A publication is named by its id on every machine.
    if target.key == [id] && target.column(id).map(|column| column.mark) == Some(Mark::Value) {
        args.push(stored(key));
        return "?".to_owned();
    }
    let parts: Vec<&Value> = match target.key {
        [_] => vec![key],
        _ => key
            .as_array()
            .expect("a decoded key of several columns is an array")
            .iter()
            .collect(),
    };
    let mut conditions = Vec::new();
    for column in target.columns {
        let bound = match column.mark {
            Mark::Reassigned(Reassigned::SessionId) => session,
            Mark::Reassigned(Reassigned::Harness) => harness,
            _ => continue,
        };
        conditions.push(format!("{} = ?", quoted(column.name)));
        args.push(SqlValue::Text(bound.to_owned()));
    }
    for (column, part) in target.key.iter().zip(parts) {
        let condition = match target.column(column).map(|column| column.mark) {
            Some(Mark::Reference { table: inner, .. }) => resolve(
                moved::table(inner).expect("references name moved tables"),
                part,
                harness,
                session,
                args,
            ),
            _ => {
                args.push(stored(part));
                "?".to_owned()
            }
        };
        conditions.push(format!("{} = {condition}", quoted(column)));
    }
    format!(
        "(SELECT {} FROM {} WHERE {})",
        quoted(id),
        quoted(target.name),
        conditions.join(" AND ")
    )
}

#[cfg(test)]
#[path = "install_search_delete_tests.rs"]
mod search_delete_tests;
