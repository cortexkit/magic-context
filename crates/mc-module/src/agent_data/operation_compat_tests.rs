use super::crash_tests::stopped_at;
use super::restore::{dump, restore_file, ARCHIVED, RESTORE};
use super::*;

fn completion_row(cut: &str) -> String {
    format!("agent_data_install:{}", json!([cut, HARNESS, "s1"]))
}

fn pin_completion_field(machine: &Machine, cut: &str) {
    let conn = machine.conn();
    let key = completion_row(cut);
    let writes: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations_meta WHERE key GLOB 'agent_data_install:*'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(writes, 1);
    let before = crate::move_batches::record(&conn, &key).unwrap().unwrap();
    assert_eq!(before["state"], "done");
    if std::env::var_os("MC_CAPTURE_QUIET_OPERATIONS_BASE").is_some() {
        assert!(before.get("chat_complete").is_none());
        assert_eq!(conn.execute(
            "UPDATE schema_migrations_meta SET value=json_set(value,'$.chat_complete',json('true')) WHERE key=?1", [&key],
        ).unwrap(), 1);
        let mut expected = before;
        expected["chat_complete"] = true.into();
        assert_eq!(
            crate::move_batches::record(&conn, &key).unwrap().unwrap(),
            expected
        );
    } else {
        assert_eq!(before["chat_complete"], true);
    }
}

fn normalize_seed(machine: &Machine) {
    machine.conn().execute_batch(
        "UPDATE replica_state SET store_id='12345678901234567890123456789012' WHERE id=1;
         BEGIN;
         UPDATE schema_migrations SET applied_at=0;
         -- ANALYZE writes its rows in a platform-dependent order.
         CREATE TEMP TABLE fixture_stats AS
             SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY tbl, idx, stat;
         DELETE FROM sqlite_stat1;
         INSERT INTO sqlite_stat1 (tbl, idx, stat)
             SELECT tbl, idx, stat FROM fixture_stats ORDER BY rowid;
         DROP TABLE fixture_stats;
         COMMIT;
         CREATE TRIGGER fixture_generation AFTER INSERT ON compartment_history_versions BEGIN
             UPDATE compartment_history_versions SET generation='fixture-generation' WHERE session_id=NEW.session_id;
         END;
         VACUUM;
         PRAGMA wal_checkpoint(TRUNCATE);",
    ).unwrap();
}

fn file_hashes(machine: &Machine, label: &str, compact_context: bool) -> String {
    ["context.db", "sessions.db"]
        .into_iter()
        .map(|name| {
            let path = machine.db.with_file_name(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let (path, projection) = if compact_context && name == "context.db" {
                // Unused cells retain bytes of rows that no longer exist,
                // and those bytes differ from run to run. Compare the
                // complete readable image of the store instead.
                let compacted = machine.db.with_file_name("compacted.db");
                conn.execute("VACUUM INTO ?1", [compacted.to_str().unwrap()])
                    .unwrap();
                let tables: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_schema WHERE type='table'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                (compacted, format!("compacted, {tables} tables, "))
            } else {
                (path, String::new())
            };
            let bytes = std::fs::read(path).unwrap();
            format!(
                "{}  {label}/{name} ({projection}{} bytes)\n",
                sha256(&bytes),
                bytes.len()
            )
        })
        .collect()
}

#[tokio::test]
async fn quiet_operation_stores_match_base() {
    let (_, machine) = machines(&[]);
    normalize_seed(&machine);
    machine.conn().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
           VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);"
    ).unwrap();
    let move_request = serde_json::from_str(include_str!(
        "../../testdata/harness-change-move/forward.json"
    ))
    .unwrap();
    let store = Store::open_for_move(&machine.db.with_file_name("sessions.db")).unwrap();
    let db = ContextDb::open_for_move(&machine.db).unwrap();
    db.with_connection(|conn| conn.execute_batch("PRAGMA secure_delete=ON"))
        .unwrap();
    crate::move_in::move_in(db, &store, &Settings::default().into(), &move_request).unwrap();
    let mut actual = file_hashes(&machine, "move", false);

    let (a, b) = machines(&["s1"]);
    normalize_seed(&b);
    seed(&a.conn(), "s1", PROJECT);
    move_session(&a, &b, CUT, "machine-b").await;
    pin_completion_field(&b, CUT);
    actual.push_str(&file_hashes(&b, "install", true));

    let (a, _) = machines(&["s1"]);
    normalize_seed(&a);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    pin_completion_field(&a, RESTORE);
    if std::env::var_os("MC_CAPTURE_QUIET_OPERATIONS_BASE").is_none() {
        // The temporary outgoing owner used a rowid before these two
        // records were allocated. Its removal does not renumber them. The
        // history reindex cursor already occupies one row in the seed store.
        // The extra batch that clears search vectors written after planning
        // advances the completion rowid and bumps the retirement plan epoch, so
        // the restore context hash changes.
        let conn = a.conn();
        let restored = completion_row(RESTORE);
        for (key, rowid) in [
            (crate::retire::rows::PLAN_EPOCH_KEY, 6),
            (restored.as_str(), 39),
        ] {
            let actual: i64 = conn
                .query_row(
                    "SELECT rowid FROM schema_migrations_meta WHERE key=?1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(actual, rowid);
        }
        assert!(crate::agent_data::outgoing::owner(&conn, HARNESS, "s1")
            .unwrap()
            .is_none());
    }
    actual.push_str(&file_hashes(&a, "restore", true));

    if let Some(path) = std::env::var_os("MC_CAPTURE_QUIET_OPERATIONS") {
        std::fs::write(path, &actual).unwrap();
    } else {
        assert_eq!(
            actual,
            include_str!("../../testdata/harness-change-move-125/quiet-operations.sha256")
        );
    }
    eprint!("{actual}");
}

#[tokio::test]
async fn install_resume_and_recovery_can_read_a_progress_row_with_the_completion_field() {
    use crate::agent_data::crash::{Mode, Plan};
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    a.release(CUT, &["s1"], "machine-b").await;
    let finished_chat = Plan::at("activate facts released", 0, Mode::Crash);
    assert!(stopped_at(&finished_chat, b.op("activate", CUT, &["s1"]))
        .await
        .is_none());
    let activating = b.into_image().await;
    let plan = completion_row(CUT);
    let mut results = Vec::new();
    for marked in [false, true] {
        let b = activating.machine();
        let mutation = match marked {
            true => "json_set(value,'$.chat_complete',json('true'))",
            false => "json_remove(value,'$.chat_complete')",
        };
        let replaced = b
            .conn()
            .execute(
                &format!("UPDATE schema_migrations_meta SET value={mutation} WHERE key=?1"),
                [&plan],
            )
            .unwrap();
        assert_eq!(replaced, 1);
        assert!(crate::agent_data::install::resume(&mut b.conn(), &plan).unwrap());
        let b = b.restart().await;
        assert_eq!(b.status(CUT).await, "activated");
        let reply = b.op("activate", CUT, &["s1"]).await.unwrap();
        let conn = b.conn();
        let row = crate::move_batches::record(&conn, &plan).unwrap().unwrap();
        if marked {
            assert_eq!(row["chat_complete"], true);
        }
        conn.execute("UPDATE schema_migrations_meta SET value=json_remove(value,'$.chat_complete') WHERE key=?1", [&plan]).unwrap();
        let sessions = Connection::open(b.db.with_file_name("sessions.db")).unwrap();
        results.push((reply, dump(&conn), dump(&sessions), b.journal_bytes()));
    }
    assert_eq!(results[0], results[1]);
}
