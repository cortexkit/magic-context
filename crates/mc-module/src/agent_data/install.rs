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

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, ToSql};
use serde_json::{json, Map, Value};

use super::moved::{self, Install, Mark, Reassigned, Scope, SessionKey, Table, MOVED, NOT_MOVED};
use super::snapshot::{quoted, scope_sql, sha256_hex, stored, table_scope_sql, Snapshot};
use crate::move_batches::{self, Plan};

/// The key the install's plan and progress are saved under.
pub fn key(cut: &str, harness: &str, session: &str) -> String {
    format!("agent_data_install:{}", json!([cut, harness, session]))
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

/// Stage the install of `incoming` for `cut` and apply it.
pub(super) fn stage(
    conn: &mut Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
) -> Result<(), String> {
    let aliases = project_aliases(conn)?;
    let steps = plan_steps(conn, incoming, cut, mode, &aliases)?;
    let plan = Plan::default();
    for step in &steps {
        plan.phase(&step.phase);
        let args: Vec<&dyn ToSql> = step.args.iter().map(|arg| arg as &dyn ToSql).collect();
        plan.execute(&step.sql, &args)
            .map_err(|error| error.to_string())?;
    }
    let header = &incoming.header;
    let mut record = json!({"cut": cut, "harness": header.harness, "session": header.session});
    if let Some(baseline) = mapped_baseline(incoming, &aliases) {
        // The plan must remember what it installed, not treat unrelated
        // writes after an interrupted install as part of the incoming cut.
        record["baseline"] = baseline.into();
    }
    plan.stage(conn, &key(cut, &header.harness, &header.session), record)
}

fn mapped_baseline(incoming: &Snapshot, aliases: &HashMap<String, String>) -> Option<String> {
    let mapped = |value: &Value| value.as_str().and_then(|id| aliases.get(id));
    if !incoming
        .rows
        .tables
        .iter()
        .flatten()
        .any(|row| row.get("project_path").is_some_and(|p| mapped(p).is_some()))
    {
        return None;
    }
    let mut rows = incoming.rows.clone();
    for row in rows.tables.iter_mut().flatten() {
        if let Some(project) = row.get_mut("project_path") {
            if let Some(canonical) = mapped(project) {
                *project = Value::String(canonical.clone());
            }
        }
    }
    Some(sha256_hex(&rows.body()))
}

/// Apply what is left of a staged install. False when no plan is staged
/// under `key`, or its staging was interrupted: the caller stages it again
/// from the snapshot, which an interrupted staging pass leaves safe to do,
/// since it changed no session rows.
pub fn resume(conn: &mut Connection, key: &str) -> Result<bool, String> {
    move_batches::resume(conn, key)
}

/// The completed install's expected fingerprint, using the incoming one
/// unless the write plan mapped one of its project ids.
pub(super) fn done(conn: &Connection, key: &str, incoming: &str) -> Result<Option<String>, String> {
    Ok(move_batches::record(conn, key)?
        .filter(|record| record["state"] == "done")
        .map(|record| record["baseline"].as_str().unwrap_or(incoming).to_owned()))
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
pub(super) fn steps(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
) -> Result<Vec<Step>, String> {
    plan_steps(conn, incoming, cut, mode, &project_aliases(conn)?)
}

fn project_aliases(conn: &Connection) -> Result<HashMap<String, String>, String> {
    crate::legacy_projects::joins::project_aliases(conn).map_err(|error| error.to_string())
}

fn plan_steps(
    conn: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: Mode,
    aliases: &HashMap<String, String>,
) -> Result<Vec<Step>, String> {
    check_store(conn, incoming)?;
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
        let derived = |name| matches!(name, "session_meta" | "session_meta_collection_revisions");
        for other in NOT_MOVED.iter().filter(|other| !derived(other.name)) {
            if let Install::DeletedOnOtherLineage(key, _) = other.install {
                deletes(
                    conn,
                    &mut steps,
                    other.name,
                    key.predicate(),
                    session_args(key, session, harness).as_slice(),
                )?;
            }
        }
        for other in NOT_MOVED.iter().filter(|other| derived(other.name)) {
            if let Install::DeletedOnOtherLineage(key, _) = other.install {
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
    for table in MOVED.iter().rev() {
        if table.name == "compartments" {
            // Clear rows derived from the receiver's old summaries before replacing them.
            for other in NOT_MOVED {
                let scope = match other.install {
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
    }
    for (table, rows) in MOVED.iter().zip(&incoming.rows.tables) {
        for row in rows {
            steps.push(insert(table, row, harness, session, cut, aliases));
        }
    }
    Ok(steps)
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

/// One delete per row in `scope`, each of one row, so a plan unit stays at
/// most one row write per statement like the inserts.
fn deletes(
    conn: &Connection,
    steps: &mut Vec<Step>,
    table: &str,
    scope: &str,
    args: &[&str],
) -> Result<(), String> {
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

fn insert(
    table: &Table,
    row: &Map<String, Value>,
    harness: &str,
    session: &str,
    cut: &str,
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
                        ("project_path", Some(canonical)) => SqlValue::Text(canonical.clone()),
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
                let state = if waiting {
                    "in_flight"
                } else {
                    state.expect("a decoded fact has a state")
                };
                args.push(SqlValue::Text(state.to_owned()));
                "?".to_owned()
            }
            Mark::Reassigned(Reassigned::Reservation) => {
                args.push(if waiting {
                    SqlValue::Text(moved::reservation(cut))
                } else {
                    SqlValue::Null
                });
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
