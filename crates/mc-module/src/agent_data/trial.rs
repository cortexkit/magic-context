//! Prove the install statements against the live DDL before the journal
//! makes the install irreversible. The trial reads one chat and writes only
//! to memory; a large archive never takes the live store's write lock.

use rusqlite::{params_from_iter, Connection, ErrorCode};

use super::install;
use super::moved::{Install, Scope, SessionKey, MOVED, NOT_MOVED, OWNED_PUBLICATIONS};
use super::snapshot::{quoted, table_scope_sql, Snapshot};

pub(super) fn run(
    live: &Connection,
    incoming: &Snapshot,
    cut: &str,
    mode: install::Mode,
) -> Result<(), Failure> {
    install::check_store(live, incoming).map_err(Failure::Constraint)?;
    let steps = install::steps(live, incoming, cut, mode).map_err(Failure::Unavailable)?;
    let trial = Connection::open_in_memory().map_err(why)?;
    let ddl = live
        .prepare(
            "SELECT type, sql FROM sqlite_schema
             WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*'
               AND name NOT IN (SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow')
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'view' THEN 1 WHEN 'index' THEN 2 ELSE 3 END, rowid",
        )
        .and_then(|mut s| {
            s.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(why)?;
    trial
        .execute_batch("PRAGMA foreign_keys=OFF; BEGIN")
        .map_err(why)?;
    for (kind, sql) in &ddl {
        if kind != "trigger" {
            trial.execute_batch(sql).map_err(why)?;
        }
    }
    copy_chat(live, &trial, incoming, mode.discards_lineage()).map_err(why)?;
    // Load the rows as they are, without firing their insert triggers a
    // second time. Install triggers run starting from this exact state.
    for (kind, sql) in &ddl {
        if kind == "trigger" {
            trial.execute_batch(sql).map_err(why)?;
        }
    }
    trial.execute_batch("COMMIT").map_err(why)?;
    // Match the installer and also check deferred/disabled foreign keys on
    // the final image. No unrelated chat rows were loaded into this image.
    let foreign_keys: i64 = live
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .map_err(why)?;
    let recursive: i64 = live
        .pragma_query_value(None, "recursive_triggers", |row| row.get(0))
        .map_err(why)?;
    trial
        .pragma_update(None, "foreign_keys", foreign_keys)
        .map_err(why)?;
    trial
        .pragma_update(None, "recursive_triggers", recursive)
        .map_err(why)?;
    trial.execute_batch("BEGIN").map_err(why)?;
    for step in steps {
        let changed = trial
            .prepare_cached(&step.sql)
            .and_then(|mut s| s.execute(params_from_iter(step.args.iter())))
            .map_err(|error| {
                let context = format!("{}: {error}", step.phase);
                if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) {
                    Failure::Constraint(context)
                } else {
                    Failure::Unavailable(context)
                }
            })?;
        if step.phase.starts_with("agent_data/insert/") && changed != 1 {
            return Err(Failure::Constraint(format!(
                "{} did not insert its row",
                step.phase
            )));
        }
    }
    let broken: Option<String> = {
        let mut statement = trial.prepare("PRAGMA foreign_key_check").map_err(why)?;
        let mut rows = statement.query([]).map_err(why)?;
        rows.next()
            .map_err(why)?
            .map(|row| row.get(0))
            .transpose()
            .map_err(why)?
    };
    if let Some(table) = broken {
        return Err(Failure::Constraint(format!(
            "foreign key check failed for {table}"
        )));
    }
    trial.execute_batch("ROLLBACK").map_err(why)
}

#[derive(Debug)]
pub(super) enum Failure {
    Constraint(String),
    Unavailable(String),
}

fn why(error: rusqlite::Error) -> Failure {
    Failure::Unavailable(error.to_string())
}

fn copy_chat(
    live: &Connection,
    trial: &Connection,
    incoming: &Snapshot,
    discard_lineage: bool,
) -> rusqlite::Result<()> {
    let session = incoming.header.session.as_str();
    let harness = incoming.header.harness.as_str();
    let both = &[session, harness];
    for table in MOVED {
        let scope = match table.scope {
            Scope::Publication(_) => format!("publication_id IN ({OWNED_PUBLICATIONS})"),
            Scope::PublicationFact => format!("fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id IN ({OWNED_PUBLICATIONS}))"),
            _ => table_scope_sql(table),
        };
        copy(live, trial, table.name, &scope, both)?;
    }
    for table in NOT_MOVED {
        match table.install {
            Install::DeletedWithCompartments => copy(
                live,
                trial,
                table.name,
                &super::snapshot::scope_sql(Scope::Compartment),
                both,
            )?,
            Install::DeletedForSession => copy(
                live,
                trial,
                table.name,
                SessionKey::HarnessAndId.predicate(),
                both,
            )?,
            Install::DeletedOnOtherLineage(key, _) if discard_lineage => copy(
                live,
                trial,
                table.name,
                key.predicate(),
                &install::session_args(key, session, harness),
            )?,
            _ => {}
        }
    }
    // The summary triggers upsert this chat's existing revision. The UPDATE
    // trigger also consults a singleton store setting, not another chat.
    copy(
        live,
        trial,
        "compartment_history_versions",
        "session_id = ?1",
        &[session],
    )?;
    copy(live, trial, "context_privilege_state", "id = 1", &[])
}

fn copy(
    live: &Connection,
    trial: &Connection,
    name: &str,
    scope: &str,
    args: &[&str],
) -> rusqlite::Result<()> {
    let columns = live
        .prepare("SELECT name FROM pragma_table_xinfo(?1) WHERE hidden = 0 ORDER BY cid")?
        .query_map([name], |row| Ok(quoted(&row.get::<_, String>(0)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let placeholders = vec!["?"; columns.len()].join(", ");
    let columns = columns.join(", ");
    let name = quoted(name);
    let mut read = live.prepare(&format!("SELECT {columns} FROM {name} WHERE {scope}"))?;
    let mut write = trial.prepare(&format!(
        "INSERT INTO {name} ({columns}) VALUES ({placeholders})"
    ))?;
    let mut rows = read.query(params_from_iter(args))?;
    while let Some(row) = rows.next()? {
        let values = (0..row.as_ref().column_count())
            .map(|column| row.get::<_, rusqlite::types::Value>(column))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        write.execute(params_from_iter(values))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::read::SessionRef;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use rusqlite::params;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    const INSERT: &str = "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES ('chat','pi',?1,?1,?1,'summary',?2,0)";

    fn snapshot(conn: &mut Connection) -> Snapshot {
        let session = SessionRef::new("thalamus-harness", "pi", "chat");
        let outgoing = super::super::snapshot::read(conn, &session).unwrap();
        super::super::snapshot::decode(&outgoing.bytes).unwrap()
    }

    #[test]
    fn silent_trigger_refusals_do_not_pass_the_trial() {
        let mut store = crate::context_db::ContextDb::fresh_in_memory();
        store.execute(INSERT, params![1, "old summary"]).unwrap();
        let incoming = snapshot(&mut store);
        store.execute_batch("CREATE TRIGGER skip_summary BEFORE INSERT ON compartments BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        let error = run(&store, &incoming, "restore", install::Mode::SameLineage).unwrap_err();
        assert!(
            matches!(&error, Failure::Constraint(why) if why.contains("did not insert its row")),
            "{error:?}"
        );
    }

    #[test]
    fn dangling_foreign_keys_do_not_pass_a_trial_with_foreign_keys_off() {
        let mut store = crate::context_db::ContextDb::fresh_in_memory();
        store.execute_batch("PRAGMA foreign_keys=OFF;
            INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('chat','pi','project',0);").unwrap();
        let incoming = snapshot(&mut store);
        store.execute_batch("DROP TABLE session_projects;
            CREATE TABLE session_projects(session_id TEXT NOT NULL, harness TEXT NOT NULL,
              project_path TEXT NOT NULL REFERENCES project_state(project_path), updated_at INTEGER NOT NULL,
              PRIMARY KEY(session_id,harness));").unwrap();
        let error = run(&store, &incoming, "restore", install::Mode::SameLineage).unwrap_err();
        assert!(
            matches!(&error, Failure::Constraint(why) if why.contains("foreign key check failed for session_projects")),
            "{error:?}"
        );
    }

    #[test]
    fn a_large_chat_trial_still_reads_while_a_live_writer_holds_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let mut live = Connection::open(&path).unwrap();
        let body = "summary text ".repeat(256);
        let tx = live.transaction().unwrap();
        for i in 1..=5_000 {
            tx.prepare_cached(INSERT)
                .unwrap()
                .execute(params![i, &body])
                .unwrap();
        }
        tx.commit().unwrap();
        let incoming = snapshot(&mut live);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        for phase in ["import", "activate"] {
            let started = std::time::Instant::now();
            let tx = live.transaction().unwrap();
            run(&tx, &incoming, "restore", install::Mode::SameLineage).unwrap();
            tx.rollback().unwrap();
            eprintln!(
                "5000-summary {phase} trial took {} ms while a live writer held the lock",
                started.elapsed().as_millis()
            );
        }
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn carried_triggers_read_only_trial_dependencies() {
        let mut store = crate::context_db::ContextDb::fresh_in_memory();
        let reads = Arc::new(Mutex::new(BTreeMap::<String, BTreeSet<String>>::new()));
        for table in MOVED {
            let names: Vec<String> = store
                .prepare("SELECT name FROM sqlite_schema WHERE type='trigger' AND tbl_name=?1")
                .unwrap()
                .query_map([table.name], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for name in names {
                reads.lock().unwrap().entry(name).or_default();
            }
        }
        let captured = Arc::clone(&reads);
        store
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                let (Some(trigger), AuthAction::Read { table_name, .. }) =
                    (ctx.accessor, ctx.action)
                else {
                    return Authorization::Allow;
                };
                if let Some(tables) = captured.lock().unwrap().get_mut(trigger) {
                    tables.insert(table_name.into());
                }
                Authorization::Allow
            }))
            .unwrap();
        for table in MOVED {
            let qname = quoted(table.name);
            let assignments = table
                .columns
                .iter()
                .map(|column| {
                    let name = quoted(column.name);
                    format!("{name} = {name}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            for sql in [
                format!("INSERT INTO {qname} DEFAULT VALUES"),
                format!("DELETE FROM {qname} WHERE rowid = 0"),
                format!("UPDATE {qname} SET {assignments}"),
            ] {
                store.prepare(&sql).unwrap();
            }
        }
        let got = reads
            .lock()
            .unwrap()
            .iter()
            .map(|(trigger, tables)| (trigger.clone(), tables.iter().cloned().collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        let expected = [
            (
                "compartment_history_ad",
                &["compartment_history_versions", "compartments"][..],
            ),
            (
                "compartment_history_ai",
                &["compartment_history_versions", "compartments"][..],
            ),
            (
                "compartment_history_au",
                &[
                    "compartment_history_versions",
                    "compartments",
                    "context_privilege_state",
                ][..],
            ),
            ("compartment_score_selections_no_update", &[][..]),
        ]
        .into_iter()
        .map(|(trigger, tables)| {
            (
                trigger.to_owned(),
                tables.iter().map(|s| (*s).to_owned()).collect(),
            )
        })
        .collect::<Vec<_>>();
        assert_eq!(
            got, expected,
            "a carried trigger gained an input; review whether the trial may copy it"
        );
    }
}
