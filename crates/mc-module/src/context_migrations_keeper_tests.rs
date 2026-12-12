use super::tests_115::{read_rows, schema, store_at_115};
use super::*;

const TABLES: [&str; 12] = [
    "keeper_daily_lists",
    "keeper_daily_slot_counts",
    "keeper_daily_slots",
    "keeper_list_item_memories",
    "keeper_list_items",
    "keeper_memory_state",
    "keeper_passes",
    "keeper_proposals",
    "keeper_receipts",
    "keeper_session_memories",
    "keeper_sessions",
    "keeper_verdicts",
];

fn populate_115(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
              normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
              VALUES (11, 'project', 'project', 'swe:project-rules', 'PROJECT_RULES',
                      'Live memory', 'live', 1, 1, 1, 2, 'active', 2),
                     (12, 'project', 'project', 'swe:project-rules', 'PROJECT_RULES',
                      'Archived memory', 'archived', 1, 1, 1, 2, 'archived', 2),
                     (13, 'project', 'project', 'swe:project-rules', 'PROJECT_RULES',
                      'Permanent memory', 'permanent', 1, 1, 1, 2, 'permanent', 1);
         INSERT INTO memory_history (memory_id, revision, previous_text, applied_at, reason,
                                     evidence_json, source_ids_json, decision_key, before_json, after_json)
              VALUES (12, 2, 'Archived memory', 2, 'obsolete', '[]', '[]', 'retire:12',
                      '{\"revision\":1,\"status\":\"active\"}', '{\"revision\":2,\"status\":\"archived\"}');
         INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
              VALUES ('project', 'retire:12', 'archive', '{}', 2);
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                                   title, content, created_at)
              VALUES ('chat', 'pi', 1, 0, 10, 'Title', 'Historical summary', 8);
         INSERT INTO mc_import_replies VALUES ('import.project', 'import', 'project', '',
                                              NULL, 'hash', X'7B7D');",
    )
    .unwrap();
}

#[test]
fn keeper_migration_round_trips_a_populated_store_copy() {
    let dir = tempfile::tempdir().unwrap();
    let source = store_at_115(&dir.path().join("source.db"));
    populate_115(&source);
    let path = dir.path().join("mc.db");
    source
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let mut conn = Connection::open(&path).unwrap();
    let before = schema(&conn);
    let old_data: Vec<_> = before
        .iter()
        .filter(|(kind, _, _, ddl, _)| {
            kind == "table"
                && !ddl
                    .as_ref()
                    .is_some_and(|ddl| ddl.starts_with("CREATE VIRTUAL TABLE"))
        })
        .map(|(_, table, _, _, _)| {
            let mut query = format!("SELECT * FROM {}", crate::move_batches::quoted(table));
            if table == "schema_migrations" {
                query.push_str(" WHERE version != 116");
            }
            (read_rows(&conn, &query), query)
        })
        .collect();

    assert_eq!(upgrade_through(&mut conn, 115, 116).unwrap(), 116);
    let after = schema(&conn);
    assert_eq!(
        after
            .iter()
            .filter(|(kind, table, _, _, _)| kind == "table" && table.starts_with("keeper_"))
            .map(|(_, table, _, _, _)| table.as_str())
            .collect::<Vec<_>>(),
        TABLES
    );
    let memory_triggers = ["memories_keeper_purge", "memories_keeper_supersede"];
    for trigger in memory_triggers {
        assert!(
            after.iter().any(|(kind, table, name, _, _)| {
                kind == "trigger" && table == "memories" && name == trigger
            }),
            "missing migration trigger {trigger}"
        );
    }
    assert_eq!(
        after
            .into_iter()
            .filter(|(_, table, name, _, _)| !table.starts_with("keeper_")
                && !memory_triggers.contains(&name.as_str()))
            .collect::<Vec<_>>(),
        before
    );
    for (rows, query) in &old_data {
        assert_eq!(&read_rows(&conn, query), rows, "upgrading changed {query}");
    }
    for table in TABLES {
        assert!(
            read_rows(&conn, &format!("SELECT * FROM {table}")).is_empty(),
            "{table}"
        );
    }
    drop(conn);

    // The operator can optionally point the test at a ck-mc built before 116.
    if let Some(binary) = std::env::var_os("MC_KEEPER_PRE_MIGRATION_BINARY") {
        let run = || {
            std::process::Command::new(&binary)
                .arg("rollback-context-115")
                .arg("--check")
                .arg("--give-up-imports")
                .arg("--db")
                .arg(&path)
                .output()
                .unwrap()
        };
        let refused = run();
        assert!(!refused.status.success(), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr)
                .contains("expected schema version 115, found 116"),
            "{refused:?}"
        );
        check_rollback_context_116(&path, false).unwrap();
        rollback_context_116(&path, false).unwrap();
        let opened = run();
        assert!(opened.status.success(), "{opened:?}");
        assert!(
            String::from_utf8_lossy(&opened.stdout).contains("would downgrade schema 115 to 114"),
            "{opened:?}"
        );
        eprintln!(
            "pre-migration ck-mc: {}",
            String::from_utf8_lossy(&opened.stdout).trim()
        );
    } else {
        check_rollback_context_116(&path, false).unwrap();
        rollback_context_116(&path, false).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    assert_eq!(schema(&conn), before);
    for (rows, query) in old_data {
        assert_eq!(
            read_rows(&conn, &query),
            rows,
            "downgrading changed {query}"
        );
    }
    assert_eq!(live_schema_version(&source).unwrap(), 115);
}

fn populate_116(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO keeper_passes (run_id, project_id, pass_date, project_folder)
              VALUES ('run', 'project', '2026-12-10', '/checkout');
         INSERT INTO keeper_sessions (run_id, session_index) VALUES ('run', 0), ('run', 1);
         INSERT INTO keeper_session_memories (run_id, session_index, memory_id, position, reserved)
              VALUES ('run', 0, 11, 0, 1), ('run', 0, 12, 1, 1), ('run', 1, 13, 0, 1);
         UPDATE keeper_sessions SET status = 'started', deadline_at_ms = 9 WHERE session_index = 0;
         UPDATE keeper_session_memories SET shown = 1, reserved = 0, revision = 2 WHERE session_index = 0;
         INSERT INTO keeper_receipts VALUES ('run', 0, 11, 'applied'), ('run', 0, 12, 'proposed'),
                                           ('run', 1, 13, 'refused');
         INSERT INTO keeper_memory_state (project_id, memory_id, next_look_date, interval_days)
              VALUES ('project', 11, '2026-12-24', 14);
         INSERT INTO keeper_verdicts (run_id, session_index, memory_id, survivor_id, verdict_json, route_json)
              VALUES ('run', 0, 11, NULL, '{}', '{}'), ('run', 0, 12, 11, '{}', '{}');
         INSERT INTO keeper_proposals (project_id, memory_id, memory_revision, survivor_id,
                                       survivor_revision, verdict_kind, payload_json, evidence_json)
              VALUES ('project', 12, 2, 11, 2, 'merge', '{}', '[]');
         INSERT INTO keeper_daily_slots VALUES ('project', '2026-12-10', 11), ('project', '2026-12-10', 12);
         INSERT INTO keeper_daily_slots VALUES ('project', '2026-12-10', 11) ON CONFLICT DO NOTHING;
         INSERT INTO keeper_daily_lists VALUES ('project', '2026-12-10', 1, 'stored body', 'digest', 'published'),
                                              ('project', '2026-12-11', 1, 'other body', 'other-digest', 'pending');
         INSERT INTO keeper_list_items (item_id, project_id, pass_date, list_date, kind, payload_json)
              VALUES (1, 'project', '2026-12-08', '2026-12-10', 'change', '{}'),
                     (2, 'project', '2026-12-11', '2026-12-11', 'change', '{}'),
                     (3, 'project', '2026-12-11', NULL, 'undecided', '{}');
         INSERT INTO keeper_list_item_memories VALUES (1, 11), (1, 12), (2, 12), (3, 11);",
    )
    .unwrap();
}

fn constraint(conn: &Connection, sql: &str) {
    assert_eq!(
        conn.execute(sql, []).unwrap_err().sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
}

#[test]
fn keeper_migration_guards_receipts_proposals_and_slot_charges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(crate::context_db::ContextDb::create(&path).unwrap());
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    populate_115(&conn);
    populate_116(&conn);
    assert_eq!(
        read_rows(&conn, "SELECT project_folder FROM keeper_passes"),
        vec![vec![rusqlite::types::Value::Text("/checkout".into())]]
    );
    assert_eq!(
        read_rows(
            &conn,
            "SELECT memory_id FROM keeper_session_memories WHERE reserved = 1"
        ),
        vec![vec![rusqlite::types::Value::Integer(13)]]
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM keeper_receipts", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
    constraint(
        &conn,
        "INSERT INTO keeper_receipts VALUES ('run', 0, 11, 'refused')",
    );
    constraint(&conn, "UPDATE keeper_receipts SET status = 'not-a-receipt'");
    constraint(&conn, "INSERT INTO keeper_proposals (project_id, memory_id, memory_revision, verdict_kind,
                           payload_json, evidence_json) VALUES ('project', 12, 2, 'retire', '{}', '[]')");
    assert_eq!(
        conn.query_row(
            "SELECT charged_count FROM keeper_daily_slot_counts",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    conn.execute(
        "UPDATE keeper_daily_slot_counts SET charged_count = 240",
        [],
    )
    .unwrap();
    constraint(
        &conn,
        "INSERT OR IGNORE INTO keeper_daily_slots VALUES ('project', '2026-12-10', 13)",
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM keeper_daily_slots", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn keeper_migration_purges_memory_references_without_releasing_a_charged_slot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = store_at_115(&path);
    populate_115(&conn);
    upgrade_through(&mut conn, 115, 116).unwrap();
    populate_116(&conn);
    conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    let receipts_before = read_rows(&conn, "SELECT * FROM keeper_receipts ORDER BY memory_id");
    let delete = |conn: &Connection| {
        conn.execute("DELETE FROM memories WHERE id = 11", [])
            .unwrap()
    };
    {
        let tx = conn.transaction().unwrap();
        delete(&tx);
        assert!(read_rows(&tx, "SELECT * FROM keeper_memory_state").is_empty());
    }
    assert_eq!(
        read_rows(&conn, "SELECT * FROM keeper_receipts ORDER BY memory_id"),
        receipts_before
    );
    delete(&conn);
    for sql in [
        "SELECT * FROM keeper_memory_state",
        "SELECT * FROM keeper_proposals",
        "SELECT * FROM keeper_verdicts",
        "SELECT * FROM keeper_receipts WHERE memory_id = 11",
        "SELECT * FROM keeper_session_memories WHERE memory_id = 11",
        "SELECT * FROM keeper_daily_slots WHERE memory_id = 11",
        "SELECT * FROM keeper_list_items WHERE item_id IN (1, 3)",
        "SELECT * FROM keeper_list_item_memories WHERE item_id IN (1, 3)",
    ] {
        assert!(read_rows(&conn, sql).is_empty(), "{sql}");
    }
    assert_eq!(
        read_rows(&conn, "SELECT * FROM keeper_receipts ORDER BY memory_id"),
        receipts_before[1..]
    );
    assert_eq!(
        read_rows(&conn, "SELECT list_date, sealed, body, body_digest, publication_state FROM keeper_daily_lists ORDER BY list_date"),
        read_rows(&conn, "SELECT '2026-12-10', 1, NULL, NULL, 'removed'
                          UNION ALL SELECT '2026-12-11', 1, 'other body', 'other-digest', 'pending'")
    );
    assert_eq!(
        conn.query_row(
            "SELECT charged_count FROM keeper_daily_slot_counts",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
}

#[test]
fn keeper_rollback_with_data_is_guarded_and_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = store_at_115(&path);
    populate_115(&conn);
    let schema_115 = schema(&conn);
    upgrade_through(&mut conn, 115, 116).unwrap();
    populate_116(&conn);
    let memories = read_rows(&conn, "SELECT * FROM memories ORDER BY id");
    conn.execute_batch(
        "CREATE TRIGGER refuse_116_delete BEFORE DELETE ON schema_migrations
           WHEN OLD.version = 116 AND NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'keeper_passes')
           BEGIN SELECT RAISE(ABORT, 'injected after DROP'); END;",
    ).unwrap();
    let receipts = read_rows(&conn, "SELECT * FROM keeper_receipts ORDER BY memory_id");
    drop(conn);

    let serving = crate::serving_lock::try_acquire(&path).unwrap();
    assert!(rollback_context_116(&path, true)
        .unwrap_err()
        .contains("stop the ck-mc"));
    drop(serving);
    let refusal = rollback_context_116(&path, false).unwrap_err();
    assert!(refusal.contains("Pass --give-up-keeper"), "{refusal}");
    check_rollback_context_116(&path, true).unwrap();
    assert!(rollback_context_116(&path, true)
        .unwrap_err()
        .contains("injected after DROP"));
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 116);
    assert_eq!(
        read_rows(&conn, "SELECT * FROM keeper_receipts ORDER BY memory_id"),
        receipts
    );
    conn.execute_batch("DROP TRIGGER refuse_116_delete")
        .unwrap();
    let history = read_rows(&conn, "SELECT * FROM memory_history");
    drop(conn);

    rollback_context_116(&path, true).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    assert_eq!(schema(&conn), schema_115);
    assert_eq!(
        read_rows(&conn, "SELECT * FROM memories ORDER BY id"),
        memories
    );
    assert_eq!(read_rows(&conn, "SELECT * FROM memory_history"), history);
}
