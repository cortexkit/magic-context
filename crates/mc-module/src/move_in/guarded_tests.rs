use super::*;

#[path = "kept_session_tests.rs"]
mod kept_session_tests;

#[path = "search_move_race_tests.rs"]
mod search_move_race_tests;

#[path = "score_move_tests.rs"]
mod score_move_tests;

fn report(fixture: &Fixture, request: &MoveRequest) -> crate::move_renumber::RunnerMoveObstacles {
    crate::move_in::inspect_runner_list(
        &ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        request,
    )
    .unwrap()
}

#[test]
fn probe_r1_plugin_session_meta_chunks() {
    let fixture = Fixture::new();
    fixture.context().execute_batch("INSERT INTO session_meta_chunks(session_id,column_name,chunk,body)
        VALUES ('oc-synthetic','memory_block_ids','0','[1,'),('oc-synthetic','memory_block_ids','1','2]')").unwrap();
    let req = request(FORWARD);
    assert!(report(&fixture, &req).details.is_empty());
    fixture.run(&req).unwrap();
    let conn = fixture.context();
    assert_eq!(
        rows(
            &conn,
            "SELECT body FROM session_meta_chunks WHERE session_id='cc-synthetic' ORDER BY chunk",
            &[]
        )
        .len(),
        2
    );
    assert_eq!(rows(&conn,"SELECT column_name FROM session_meta_collection_revisions WHERE session_id='cc-synthetic'", &[]).len(),1);
    assert!(rows(
        &conn,
        "SELECT column_name FROM session_meta_collection_revisions WHERE session_id='oc-synthetic'",
        &[]
    )
    .is_empty());
}

#[test]
fn probe_r1_trigger_inventory() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::{collections::BTreeSet, sync::Mutex};
    let mut conn = ContextDb::fresh_in_memory();
    conn.pragma_update(None, "recursive_triggers", true)
        .unwrap();
    let inventory: BTreeSet<_> = runner::tables(&conn)
        .unwrap()
        .into_iter()
        .map(|(table, _, _)| table)
        .collect();
    let programs: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT tbl_name FROM sqlite_schema WHERE type='trigger' ORDER BY tbl_name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let writes = Arc::new(Mutex::new(BTreeSet::new()));
    let observed = Arc::clone(&writes);
    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if let (Some(trigger), action) = (ctx.accessor, ctx.action) {
            let table_name = match action {
                AuthAction::Insert { table_name } | AuthAction::Delete { table_name } => table_name,
                // Replica triggers refresh fields on an existing row;
                // they cannot create or change the owner of that row.
                AuthAction::Update {
                    table_name: "memories" | "memory_observations",
                    column_name,
                } if !matches!(column_name, "session_id" | "source_session_id" | "harness") => {
                    return Authorization::Allow
                }
                AuthAction::Update { table_name, .. } => table_name,
                _ => return Authorization::Allow,
            };
            if inventory.contains(table_name) {
                observed
                    .lock()
                    .unwrap()
                    .insert((trigger.to_owned(), table_name.to_owned()));
            }
        }
        Authorization::Allow
    }))
    .unwrap();
    for table in programs {
        let name = crate::move_batches::quoted(&table);
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_xinfo(?1) WHERE hidden=0")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let changed = columns
            .iter()
            .map(|column| {
                let name = crate::move_batches::quoted(column);
                format!("{name}={name}")
            })
            .collect::<Vec<_>>()
            .join(",");
        for sql in [
            format!("INSERT INTO {name} DEFAULT VALUES"),
            format!("UPDATE {name} SET {changed}"),
            format!("DELETE FROM {name}"),
        ] {
            // Preparing, not executing, lets SQLite identify actions in
            // trigger bodies including quoted names and UPSERT updates.
            conn.prepare(&sql)
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    }
    assert!(!writes.lock().unwrap().is_empty());
    for (trigger, table) in writes.lock().unwrap().iter() {
        assert!(
            runner::TRIGGER_METADATA.contains(&table.as_str()),
            "trigger {trigger} writes keyed table {table} without mover handling"
        );
    }
}

#[test]
fn probe_r1_destination_id_used_by_another_harness() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    fixture.context().execute_batch("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
        VALUES ('cc-synthetic','other-harness','cc-d',5,'v','hash','user',1)").unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "target_exists: message_history_source");
}

#[test]
fn mover_occupancy_checks_every_keyed_table_with_a_unique_key() {
    let seed = Fixture::new();
    let bytes = seed.bytes();
    let conn = seed.context();
    let mut req = request(FORWARD);
    req.session.session = "occupied".into();
    let mut checked = 0;
    let mut inventory = runner::tables(&conn).unwrap();
    inventory.push(("rescore_items".into(), "target_session_id".into(), false));
    for (table, owner, harness) in inventory {
        type Column = (String, String, bool, i64);
        let columns: Vec<Column> = conn.prepare("SELECT name,type,\"notnull\",pk FROM pragma_table_xinfo(?1) WHERE hidden=0 ORDER BY cid").unwrap()
            .query_map([&table], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).unwrap().collect::<Result<_,_>>().unwrap();
        let unique: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) WHERE \"unique\"=1)",
                [&table],
                |row| row.get(0),
            )
            .unwrap();
        if !unique && !columns.iter().any(|column| column.3 > 0) {
            continue;
        }
        let shared: bool = harness
            && conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
          WHERE l.\"unique\"=1 AND EXISTS(SELECT 1 FROM pragma_index_info(l.name) WHERE name=?2)
          AND NOT EXISTS(SELECT 1 FROM pragma_index_info(l.name) WHERE name='harness'))",
                    params![table, owner],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap();
        let mut names = Vec::new();
        let mut vals = Vec::new();
        for (name, kind, required, primary) in columns {
            use rusqlite::types::Value as Sql;
            let val = if name == owner {
                Sql::Text("occupied".into())
            } else if name == "harness" {
                Sql::Text(if shared { "other" } else { "claude-code" }.into())
            } else if required || primary != 0 {
                match kind.to_ascii_uppercase().as_str() {
                    "INTEGER" => Sql::Integer(999),
                    "REAL" => Sql::Real(1.0),
                    "BLOB" => Sql::Blob(vec![0]),
                    _ => Sql::Text("fixture".into()),
                }
            } else {
                Sql::Null
            };
            names.push(crate::move_batches::quoted(&name));
            vals.push(val);
        }
        let place = vec!["?"; names.len()].join(",");
        let name = crate::move_batches::quoted(&table);
        let sql = format!("INSERT INTO {name} ({}) VALUES ({place})", names.join(","));
        let fixture = Fixture::from_bytes(&bytes);
        let seeded = fixture.context();
        seeded.pragma_update(None, "foreign_keys", false).unwrap();
        seeded
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        seeded
            .set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
                false,
            )
            .unwrap();
        seeded
            .execute(&sql, rusqlite::params_from_iter(vals))
            .unwrap_or_else(|error| panic!("{table}: {error}"));
        drop(seeded);
        fixture.refuses_unchanged(&req, &format!("target_exists: {table} "));
        checked += 1;
    }
    assert!(checked >= 20, "only covered {checked} keyed tables");
}

#[test]
fn strict_first_write_detects_a_changed_source_without_starting_the_move() {
    let fixture = Fixture::new();
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            crate::context_db::open_connection(&path, Default::default())
                .unwrap()
                .execute("UPDATE compartments SET title='new title' WHERE id=1", [])
                .unwrap();
        }))
    });
    let req = request(FORWARD);
    assert!(fixture
        .run(&req)
        .unwrap_err()
        .starts_with("move_source_changed:"));
    let conn = fixture.context();
    for key in [
        fence_key("opencode2", SOURCE),
        fence_key("claude-code", "cc-synthetic"),
        runner::progress_key("opencode2", SOURCE),
    ] {
        assert!(crate::move_batches::record(&conn, &key).unwrap().is_none());
    }
    let title: String = conn
        .query_row(
            "SELECT title FROM compartments WHERE id=1 AND session_id='oc-synthetic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "new title");
    fixture.run(&req).unwrap();
}

#[test]
fn first_write_rechecks_an_occupied_destination_after_staging() {
    let fixture = Fixture::new();
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            Connection::open(path).unwrap().execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('cc-synthetic','claude-code','Other worker',1,1)",[]).unwrap();
        }))
    });
    let req = request(FORWARD);
    assert!(fixture
        .run(&req)
        .unwrap_err()
        .starts_with("target_exists: notes"));
    let conn = fixture.context();
    assert!(
        crate::move_batches::record(&conn, &fence_key("opencode2", SOURCE))
            .unwrap()
            .is_none()
    );
    assert!(
        crate::move_batches::record(&conn, &runner::progress_key("opencode2", SOURCE))
            .unwrap()
            .is_none()
    );
    fixture.refuses_unchanged(&req, "target_exists: notes");
}

fn classification(conn: &Connection, owner: &str) {
    conn.execute("INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,source_session_id,tool_call_part_id,save_ordinal)
        VALUES ('other-project',101,1,?1,'synthetic-part',5)",[owner]).unwrap();
}

fn interrupt_staging(fixture: &Fixture, write: impl FnOnce(&Connection) + 'static) {
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || write(&Connection::open(path).unwrap())));
    });
}

fn assert_no_started_move(fixture: &Fixture, before_state: &[u8]) {
    let conn = fixture.context();
    for key in [
        fence_key("opencode2", SOURCE),
        fence_key("claude-code", "cc-synthetic"),
        runner::progress_key("opencode2", SOURCE),
    ] {
        assert!(crate::move_batches::record(&conn, &key).unwrap().is_none());
    }
    let remaining: i64 = conn
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id=?1",
            [SOURCE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 2);
    assert!(fixture.bytes()[1] == before_state);
}

#[test]
fn start_rechecks_the_values_of_source_rowids_it_planned() {
    let fixture = Fixture::new();
    classification(&fixture.context(), SOURCE);
    let before = fixture.bytes();
    interrupt_staging(&fixture, |conn| {
        conn.execute(
            "UPDATE memory_classification_items SET tool_call_part_id='changed'",
            [],
        )
        .unwrap();
    });
    assert!(fixture
        .run(&request(FORWARD))
        .unwrap_err()
        .starts_with("move_source_changed:"));
    assert_no_started_move(&fixture, &before[1]);
}

#[test]
fn start_rejects_a_source_rowid_that_arrived_above_the_plan() {
    let fixture = Fixture::new();
    let before = fixture.bytes();
    classification(&fixture.context(), "other-chat");
    interrupt_staging(&fixture, |conn| {
        conn.execute("INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,source_session_id,tool_call_part_id,save_ordinal)
            VALUES ('other-project',102,1,?1,'new-source-part',5)",[SOURCE]).unwrap();
    });
    assert!(fixture
        .run(&request(FORWARD))
        .unwrap_err()
        .starts_with("move_source_changed:"));
    assert_no_started_move(&fixture, &before[1]);
}

#[test]
fn start_rejects_a_destination_rowid_that_arrived_above_the_plan() {
    let fixture = Fixture::new();
    let before = fixture.bytes();
    interrupt_staging(&fixture, |conn| classification(conn, "cc-synthetic"));
    assert!(fixture
        .run(&request(FORWARD))
        .unwrap_err()
        .starts_with("target_exists: memory_classification_items"));
    assert_no_started_move(&fixture, &before[1]);
}

#[test]
fn low_rowid_rekeyed_to_the_source_is_reported_at_finish() {
    let fixture = Fixture::new();
    classification(&fixture.context(), "other-chat");
    interrupt_staging(&fixture, |conn| {
        conn.execute("UPDATE memory_classification_items SET source_session_id=?1,save_ordinal=99 WHERE source_session_id='other-chat'",[SOURCE]).unwrap();
    });
    let reply = fixture.run(&request(FORWARD)).unwrap();
    assert_eq!(
        reply.late_source_rows.get("memory_classification_items"),
        Some(&1)
    );
    assert!(reply.source_advanced);
    let owner: String = fixture
        .context()
        .query_row(
            "SELECT source_session_id FROM memory_classification_items",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, SOURCE);
}

#[test]
fn second_finisher_returns_the_first_finishers_late_rows() {
    use std::{cell::RefCell, rc::Rc};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    fixture.context().execute_batch("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('oc-synthetic','opencode2','late note',1,1);
        INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','unlisted',7,'user','late words');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',7,last_insert_rowid(),1);").unwrap();
    let first = Rc::new(RefCell::new(None));
    let observed = Rc::clone(&first);
    let context = fixture.path("context.db");
    let state = fixture.path("sessions.db");
    runner::BEFORE_FINAL_FENCE.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let db = ContextDb::open_for_move(&context).unwrap();
            let store = Store::open_for_move(&state).unwrap();
            let response = move_in(
                db,
                &store,
                &crate::pass::Settings::default().into(),
                &request(FORWARD),
            )
            .unwrap();
            *observed.borrow_mut() = Some(response);
        }))
    });
    let second = fixture.run(&req).unwrap();
    let first = first.borrow_mut().take().unwrap();
    assert!(first.source_advanced);
    assert_eq!(first.late_source_rows.get("notes"), Some(&1));
    let expected = serde_json::to_vec(&first).unwrap();
    assert_eq!(serde_json::to_vec(&second).unwrap(), expected);
    assert_eq!(
        serde_json::to_vec(&fixture.run(&req).unwrap()).unwrap(),
        expected
    );
}

#[test]
fn a_second_mover_can_replace_in_progress_staging_before_the_first_starts() {
    let fixture = Fixture::new();
    fixture.context().execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
      SELECT 'other-source',harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at FROM compartments WHERE session_id='oc-synthetic'").unwrap();
    let context = fixture.path("context.db");
    let state = fixture.path("sessions.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let db = ContextDb::open_for_move(&context).unwrap();
            let store = Store::open_for_move(&state).unwrap();
            let mut second = request(FORWARD);
            second.source_session = Some("other-source".into());
            move_in(
                db,
                &store,
                &crate::pass::Settings::default().into(),
                &second,
            )
            .unwrap();
        }))
    });
    let refused = fixture.run(&request(FORWARD)).unwrap_err();
    assert!(refused.starts_with("move_plan_changed:"), "{refused}");
    let conn = fixture.context();
    assert!(
        crate::move_batches::record(&conn, &fence_key("opencode2", SOURCE))
            .unwrap()
            .is_none()
    );
    let original: i64 = conn
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id=?1",
            [SOURCE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original, 2);
    assert_eq!(
        fixture.fence("claude-code", "cc-synthetic")["source_session"],
        "other-source"
    );
}

#[test]
fn first_write_verifies_the_saved_batch_contents() {
    let fixture = Fixture::new();
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| *hook = Some(Box::new(move || {
        let progress = runner::progress_key("opencode2",SOURCE);
        Connection::open(path).unwrap().execute("UPDATE schema_migrations_meta SET value=json_set(value,'$.phase','other') WHERE instr(key,?1)>0 AND key<>?1",[progress]).unwrap();
    })));
    let req = request(FORWARD);
    assert!(fixture
        .run(&req)
        .unwrap_err()
        .starts_with("move_plan_changed:"));
    assert!(crate::move_batches::record(
        &fixture.context(),
        &runner::progress_key("opencode2", SOURCE)
    )
    .unwrap()
    .is_none());
    fixture.run(&req).unwrap();
}

#[test]
fn probe_r1_old_name_row_in_the_window() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    assert_eq!(fixture.fence("opencode2", SOURCE)["state"], "moving");
    assert_eq!(
        fixture.fence("claude-code", "cc-synthetic")["state"],
        "moving"
    );
    fixture.context().execute_batch("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
        VALUES ('oc-synthetic','opencode2','oc-late',7,'v','hash','user',1);
        INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','oc-late',7,'user','late words');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',7,last_insert_rowid(),1);
        INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('oc-synthetic','opencode2','late note',1,1);").unwrap();
    let mut restarted = request(FORWARD);
    restarted.now += 86_400_000;
    let reply = fixture.run(&restarted).unwrap();
    assert!(reply.source_advanced);
    assert_eq!(reply.late_source_rows.get("notes"), Some(&1));
    assert!(rows(
        &fixture.context(),
        "SELECT message_id FROM message_history_fts WHERE session_id='oc-synthetic'",
        &[]
    )
    .is_empty());
    let stored = fixture.fence("opencode2", SOURCE);
    assert_eq!(stored["moved_at"], req.now);
    assert_eq!(stored["late_source"]["rows"]["notes"], 1);
    assert!(stored.get("prepared").is_none());
    let before = fixture.bytes();
    assert_eq!(
        serde_json::to_vec(&reply).unwrap(),
        serde_json::to_vec(&fixture.run(&req).unwrap()).unwrap()
    );
    assert!(fixture.bytes() == before);
}

#[test]
fn probe_r10_overlapping_ranges_on_one_entry() {
    for merge in [true, false] {
        let fixture = Fixture::new();
        fixture.carry_rows();
        fixture.colliding_blocks("tool", false);
        let conn = fixture.context();
        conn.execute(
            "UPDATE memory_fact_blocks SET start_ordinal=4 WHERE start_ordinal=5",
            [],
        )
        .unwrap();
        let mut req = request(FORWARD);
        if !merge {
            req.messages.as_mut().unwrap()[5].merged_into = None;
        }
        assert!(report(&fixture, &req).details.is_empty());
        assert_eq!(fixture.run(&req).unwrap().consolidated_blocks, 1);
        let joined: String = conn
            .query_row(
                "SELECT joined_text FROM memory_fact_blocks WHERE start_ordinal=5",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(joined, "first / tool: second");
    }
}

#[test]
fn a_head_that_cannot_render_refuses_in_the_rehearsal_before_writes() {
    let fixture = Fixture::new();
    // Numbering only reads endpoints; the view must also decode the body.
    fixture
        .context()
        .execute("UPDATE compartments SET p1=x'ff' WHERE id=1", [])
        .unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "history_head_unavailable:");
}

#[test]
fn prepared_views_match_rendering_after_rekey_for_forward_reverse_and_same_ids() {
    for (reverse, ids) in [(false, true), (true, true), (false, false)] {
        let fixture = Fixture::new();
        fixture.carry_rows();
        fixture.stretch(1, 1, 1, 2, true);
        fixture
            .context()
            .execute(
                "UPDATE message_fts_rowid_map SET message_time_ms=1704240000000",
                [],
            )
            .unwrap();
        if reverse {
            fixture.run(&request(FORWARD)).unwrap();
        }
        let req = if reverse {
            request(REVERSE)
        } else if ids {
            request(FORWARD)
        } else {
            same_id()
        };
        let first = fixture.run(&req).unwrap();
        let db = Arc::new(ContextDb::open_for_move(&fixture.path("context.db")).unwrap());
        let source = (
            req.source_harness.as_deref().unwrap(),
            req.source_session.as_deref().unwrap(),
        );
        let progress = crate::move_batches::record(
            &fixture.context(),
            &runner::progress_key(source.0, source.1),
        )
        .unwrap()
        .unwrap();
        let after = runner::render_rekeyed_for_test(db, &req, &progress).unwrap();
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&after).unwrap(),
            "reverse={reverse}; explicit ids={ids}"
        );
    }
}

#[test]
fn probe_r1_sessions_store_busy_at_save() {
    use std::sync::mpsc;
    use std::time::Duration;

    type BusyGate = (mpsc::Sender<()>, mpsc::Receiver<()>);
    thread_local! {
        static BUSY_SAVE: std::cell::RefCell<Option<BusyGate>> = const { std::cell::RefCell::new(None) };
    }

    // SQLite calls its busy handler only once the write is actually blocked.
    fn busy_save(attempt: i32) -> bool {
        if attempt != 0 {
            return false;
        }
        let (contested, release) = BUSY_SAVE.take().unwrap();
        contested.send(()).is_ok() && release.recv_timeout(Duration::from_secs(120)).is_ok()
    }

    let fixture = Fixture::new();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("finish"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    let blocker = Connection::open(fixture.path("sessions.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (contested, wait) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let retry = std::thread::spawn(move || {
        crate::store::BEFORE_SAVE.set(Some(Box::new(move |conn| {
            let milliseconds: i64 = conn
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(
                milliseconds, 5_000,
                "the move save must retry a busy writer"
            );
            BUSY_SAVE.set(Some((contested, resume)));
            conn.busy_handler(Some(busy_save)).unwrap();
        })));
        fixture.run(&req)
    });
    let reached = wait.recv_timeout(Duration::from_secs(120));
    blocker.execute_batch("ROLLBACK").unwrap();
    let _ = release.send(());
    let result = retry.join().unwrap();
    reached.expect("the retry must reach the contested save");
    result.unwrap();
}

#[test]
fn shared_search_key_keeps_a_late_row_when_only_the_harness_changes() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let mut req = same_id();
    req.session.session = SOURCE.into();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    let conn = fixture.context();
    conn.execute_batch("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('oc-synthetic','oc-3',3,'user','late sapphirework');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES ('oc-synthetic',3,last_insert_rowid(),1);
        INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at) VALUES ('oc-synthetic','opencode2','oc-3',3,'v','hash','user',1);").unwrap();
    let reply = fixture.run(&req).unwrap();
    assert!(reply.late_source_rows.is_empty() && !reply.source_advanced);
    let hits:i64=conn.query_row("SELECT count(*) FROM message_history_fts f JOIN message_fts_rowid_map m ON f.rowid=m.fts_rowid WHERE f.session_id='oc-synthetic' AND message_history_fts MATCH 'sapphirework'",[], |row| row.get(0)).unwrap();
    assert_eq!(hits, 1);
    let leftovers:i64=conn.query_row("SELECT count(*) FROM message_history_source WHERE session_id='oc-synthetic' AND harness='opencode2'",[], |row| row.get(0)).unwrap();
    assert_eq!(leftovers, 0);
}

#[test]
fn a_plan_from_this_build_resumes_after_its_provisional_records_are_removed() {
    for phase in ["stage/ready", "finish"] {
        let fixture = Fixture::new();
        fixture.carry_rows();
        let seed = fixture.bytes();
        let req = request(FORWARD);
        let expected = Fixture::from_bytes(&seed).run(&req).unwrap();
        CRASH_PHASE.with_borrow_mut(|crash| *crash = Some(phase));
        assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
        let conn = fixture.context();
        // Exercise the unguarded resume path with the executable plan this
        // build just staged, not a plan serialized by a different build.
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key IN (?1,?2)",
            params![
                fence_key("opencode2", SOURCE),
                fence_key("claude-code", "cc-synthetic")
            ],
        )
        .unwrap();
        let resumed = fixture.run(&req).unwrap();
        assert_eq!(
            serde_json::to_vec(&expected).unwrap(),
            serde_json::to_vec(&resumed).unwrap()
        );
    }
}
