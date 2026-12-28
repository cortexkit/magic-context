//! Prove the install statements against the live DDL before the journal
//! makes the install irreversible. The trial reads one chat and writes only
//! to memory; a large archive never takes the live store's write lock.

use rusqlite::{params, params_from_iter, Connection, ErrorCode};

use super::install;
use super::moved::{Install, Scope, SessionKey, MOVED, NOT_MOVED, OWNED_PUBLICATIONS};
use super::snapshot::{fingerprint_for, quoted, table_scope_sql, BaselineForm, Snapshot};
use crate::storage_name::StorageId;

#[cfg(test)]
#[path = "r2_trial.rs"]
mod perf_tests;

pub(super) fn run(
    live: &Connection,
    incoming: &Snapshot,
    mode: install::Mode,
    steps: &[install::Step],
    read_baseline: bool,
) -> Result<Option<String>, Failure> {
    let trial = Connection::open_in_memory().map_err(why)?;
    // The copied summary-index triggers call the same splitter as the live store.
    crate::cjk::register(&trial).map_err(why)?;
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
    let mut existing = foreign_key_failures(&trial)?;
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
    for (failure, count) in foreign_key_failures(&trial)? {
        if count > existing.remove(&failure).unwrap_or_default() {
            let (table, _, _, _) = failure;
            return Err(Failure::Constraint(format!(
                "foreign key check failed for {table}"
            )));
        }
    }
    let baseline = if read_baseline {
        Some(
            fingerprint_for(
                &trial,
                &incoming.header.harness,
                &incoming.header.session,
                BaselineForm::ProjectNeutral,
            )
            .map_err(Failure::Unavailable)?
            .digest,
        )
    } else {
        None
    };
    trial.execute_batch("ROLLBACK").map_err(why)?;
    Ok(baseline)
}

type ForeignKeyFailures = std::collections::BTreeMap<(String, Option<i64>, String, i64), usize>;

/// Count the identities SQLite reports, including multiplicity when it has
/// no rowid to report. Only failures added by these steps may refuse them.
fn foreign_key_failures(db: &Connection) -> Result<ForeignKeyFailures, Failure> {
    let mut found = ForeignKeyFailures::new();
    let mut statement = db.prepare("PRAGMA foreign_key_check").map_err(why)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map_err(why)?;
    for row in rows {
        *found.entry(row.map_err(why)?).or_default() += 1;
    }
    Ok(found)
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
    let index = install::index_name(live, harness, session)?;
    for table in MOVED {
        let scope = match table.scope {
            Scope::Publication(_) => format!("publication_id IN ({OWNED_PUBLICATIONS})"),
            Scope::PublicationFact => format!("fact_id IN (SELECT id FROM memory_pending_facts WHERE publication_id IN ({OWNED_PUBLICATIONS}))"),
            _ => table_scope_sql(table),
        };
        copy(live, trial, table.name, &scope, both)?;
    }
    for table in NOT_MOVED {
        if table.name == "message_history_fts" && discard_lineage {
            // The install plan addresses these rows by rowid. The trial
            // needs those same rowids, not ids allocated by its empty FTS.
            copy_search(live, trial, index.id())?;
            continue;
        }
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
                &install::kept_under(table.name, key, &index, session, harness),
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

fn copy_search(live: &Connection, trial: &Connection, id: &StorageId) -> rusqlite::Result<()> {
    let (rowids, _) = crate::move_batches::message_rowids_for_retire(live, id)?;
    let mut read = live.prepare(
        "SELECT message_id, message_ordinal, role, content FROM message_history_fts
        WHERE rowid=?1 AND session_id=?2",
    )?;
    let mut write = trial.prepare(
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
        VALUES (?1,?2,?3,?4,?5,?6)",
    )?;
    for rowid in rowids {
        let payload = read.query_row(params![rowid, id], |row| {
            (0..4)
                .map(|column| row.get::<_, rusqlite::types::Value>(column))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        write.execute(params![
            rowid,
            id,
            &payload[0],
            &payload[1],
            &payload[2],
            &payload[3]
        ])?;
    }
    Ok(())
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

    #[test]
    fn restore_trial_keeps_rowids_addressed_by_the_install_plan() {
        let live = crate::context_db::ContextDb::fresh_in_memory();
        let trial = crate::context_db::ContextDb::fresh_in_memory();
        live.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
            (332,'restore','m1',1,'user','old words'),(448,'elsewhere','other',1,'user','other words');
            INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('restore',1,332),('elsewhere',1,448);").unwrap();
        copy_search(&live, &trial, &StorageId::own("restore")).unwrap();
        assert_eq!(
            trial
                .query_row(
                    "SELECT rowid,session_id FROM message_history_fts",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                )
                .unwrap(),
            (332, "restore".into())
        );
    }

    const INSERT: &str = "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES ('chat','pi',?1,?1,?1,'summary',?2,0)";

    fn snapshot(conn: &mut Connection) -> Snapshot {
        let session = SessionRef::new("thalamus-harness", "pi", "chat");
        let outgoing = super::super::snapshot::read(conn, &session).unwrap();
        super::super::snapshot::decode(&outgoing.bytes).unwrap()
    }

    /// The trial holds a switched chat's messages under the name where the
    /// live store keeps them, because the plan addresses them there.
    #[test]
    fn the_trial_copies_the_index_under_the_name_a_switch_kept() {
        use crate::storage_name::{set, StorageName, TABLES};
        let mut live = crate::context_db::ContextDb::fresh_in_memory();
        let incoming = snapshot(&mut live);
        let (harness, session) = (&incoming.header.harness, &incoming.header.session);
        set(
            &live,
            (harness, session),
            &StorageName::own("codex", "before"),
        )
        .unwrap();
        live.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (7,'before','m1',1,'user','words');
            INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('before',1,7);
            INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at) VALUES ('before','codex','m1',1,'v','h','user',1);
            INSERT INTO tags(session_id,harness,message_id,type,tag_number) VALUES ('before','codex','m1','message',1);").unwrap();
        let trial = crate::context_db::ContextDb::fresh_in_memory();
        copy_chat(&live, &trial, &incoming, true).unwrap();
        for table in TABLES {
            let rows: i64 = trial
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id = 'before'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 1, "{table}");
        }
    }

    fn verify(store: &Connection, incoming: &Snapshot) -> Result<Option<String>, Failure> {
        let mode = install::Mode::SameLineage;
        let plan = install::prepare(store, incoming, "restore", mode).unwrap();
        run(store, incoming, mode, &plan.steps, true)
    }

    #[test]
    fn silent_trigger_refusals_do_not_pass_the_trial() {
        let mut store = crate::context_db::ContextDb::fresh_in_memory();
        store.execute(INSERT, params![1, "old summary"]).unwrap();
        let incoming = snapshot(&mut store);
        store.execute_batch("CREATE TRIGGER skip_summary BEFORE INSERT ON compartments BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        let error = verify(&store, &incoming).unwrap_err();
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
        let error = verify(&store, &incoming).unwrap_err();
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
        let mut live = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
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
            let mode = install::Mode::SameLineage;
            let plan = install::prepare(&tx, &incoming, "restore", mode).unwrap();
            run(&tx, &incoming, mode, &plan.steps, phase == "activate").unwrap();
            tx.rollback().unwrap();
            eprintln!(
                "5000-summary {phase} trial took {} ms while a live writer held the lock",
                started.elapsed().as_millis()
            );
        }
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn a_live_writer_commits_while_the_trial_holds_its_read_view() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;
        // Linux: <0.22 s; Windows Arm estimate at 25x: 5.5 s.
        const WATCHDOG: Duration = Duration::from_secs(300);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let mut live = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
        live.execute(INSERT, params![1, "summary"]).unwrap();
        let incoming = snapshot(&mut live);
        let mode = install::Mode::SameLineage;
        let plan = install::prepare(&live, &incoming, "restore", mode).unwrap();
        let (begin, awaiting) = mpsc::channel();
        let (complete, completed) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let conn = Connection::open(path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            awaiting
                .recv_timeout(WATCHDOG)
                .expect("the trial's SQLite progress callback signals the writer");
            let result = conn.execute_batch("BEGIN IMMEDIATE;
                INSERT INTO context_store_meta(key,value) VALUES ('trial writer witness','committed'); COMMIT;");
            complete.send(result).unwrap();
        });
        let armed = Arc::new(AtomicBool::new(false));
        let witness = Arc::new(Mutex::new(None));
        let (signal, wrote) = (Arc::clone(&armed), Arc::clone(&witness));
        let completed = Mutex::new(completed);
        live.progress_handler(
            1,
            Some(move || {
                if signal.swap(false, Ordering::SeqCst) && begin.send(()).is_ok() {
                    *wrote.lock().unwrap() = completed.lock().unwrap().recv_timeout(WATCHDOG).ok();
                }
                false
            }),
        )
        .unwrap();
        let tx = live.transaction().unwrap();
        tx.query_row("SELECT count(*) FROM compartments", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
        armed.store(true, Ordering::SeqCst);
        run(&tx, &incoming, mode, &plan.steps, true).unwrap();
        witness
            .lock()
            .unwrap()
            .take()
            .expect("the trial's SQLite progress callback waits for the writer's result")
            .expect("the writer can commit while the trial holds its read transaction");
        tx.rollback().unwrap();
        writer.join().unwrap();
    }

    #[test]
    fn trial_copies_the_singleton_read_by_a_summary_rewrite_trigger() {
        let mut store = crate::context_db::ContextDb::fresh_in_memory();
        store.execute(INSERT, params![1, "summary"]).unwrap();
        let incoming = snapshot(&mut store);
        store.execute_batch("PRAGMA recursive_triggers=ON;
            INSERT OR REPLACE INTO context_privilege_state(id,enabled) VALUES (1,1);
            CREATE TRIGGER exercise_summary_rewrite_mode AFTER INSERT ON compartments BEGIN
              UPDATE compartments SET title=NEW.title WHERE id=NEW.id;
              SELECT CASE WHEN (SELECT rewrite_version FROM compartment_history_versions
                WHERE session_id=NEW.session_id) <> 0 THEN RAISE(ABORT, 'unexpected rewrite version') END;
            END;").unwrap();
        verify(&store, &incoming).unwrap();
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
            // The word index of summaries is in the trial, too, and starts
            // empty there.
            (
                "compartments_fts_delete",
                &["compartments", "compartments_fts_docsize"][..],
            ),
            ("compartments_fts_insert", &["compartments"][..]),
            (
                "compartments_fts_update",
                &["compartments", "compartments_fts_docsize"][..],
            ),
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
