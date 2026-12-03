use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::retire::delete::delete_session;
use crate::retire::tests::fixture_tests::{everything, store, HARNESS};

fn save(conn: &Connection, key: &str, value: &str) {
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1,?2)",
        params![key, value],
    )
    .unwrap();
}

fn read(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key=?1",
        [key],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

fn skip(chat: &str) -> String {
    format!("message_index_skip:{}", json!([chat, "mid"]))
}

fn session_keys(chat: &str) -> Vec<String> {
    let mut keys = [
        "retrospective_activity:",
        "tag_revision:",
        "tag_identity_revision:",
        "legacy_ck_tag_import:",
        "pi_identity_fold_guards:",
        "hidden_child:",
    ]
    .into_iter()
    .map(|prefix| format!("{prefix}{chat}"))
    .collect::<Vec<_>>();
    keys.push(format!("tag_revision_owner:{}:old:harness", json!(chat)));
    keys.push(skip(chat));
    keys
}

#[test]
fn retire_removes_only_the_metadata_of_the_exact_session_id_after_an_index_cut() {
    for chat in ["alfonso:tagged", "quote\"and\\slash"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        let mine = session_keys(chat);
        let others = session_keys(&format!("{chat}:longer"))
            .into_iter()
            .chain(session_keys(&format!("prefix:{chat}")))
            .collect::<Vec<_>>();
        for key in mine.iter().chain(&others) {
            save(&conn, key, &format!("payload for {key}"));
        }
        conn.execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES (?1,'mid',1,'user','message')", [chat]).unwrap();
        conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,1,?2)", params![chat, conn.last_insert_rowid()]).unwrap();
        crate::move_in::tests::exit_after_phase("retire/message_history_fts");
        let cut = delete_session(&mut conn, everything(HARNESS, chat)).unwrap_err();
        assert_eq!(cut, "simulated process exit after commit");
        let remaining: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_history_fts WHERE session_id=?1",
                [chat],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(read(&conn, &skip(chat)).is_some());
        drop(conn);

        let mut conn = Connection::open(dir.path().join("context.db")).unwrap();
        delete_session(&mut conn, everything(HARNESS, chat)).unwrap();
        for key in &mine {
            assert_eq!(read(&conn, key), None, "{key}");
        }
        for key in &others {
            assert_eq!(
                read(&conn, key),
                Some(format!("payload for {key}")),
                "{key}"
            );
        }
    }
}

#[test]
fn a_cut_after_a_compartment_delete_never_leaves_its_chunk_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    for (id, chat) in [
        (7, "chosen"),
        (17, "different:chosen"),
        (70, "chosen:longer"),
    ] {
        conn.execute("INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
            VALUES (?1,?2,?3,1,1,1,'Summary','Details',1)", params![id, chat, HARNESS]).unwrap();
        for family in ["chunk_embed_windows:", "chunk_embed_backoff:"] {
            save(&conn, &format!("{family}{id}"), chat);
        }
    }
    crate::move_in::tests::exit_after_phase("retire/compartments");
    assert_eq!(
        delete_session(&mut conn, everything(HARNESS, "chosen")).unwrap_err(),
        "simulated process exit after commit"
    );
    for family in ["chunk_embed_windows:", "chunk_embed_backoff:"] {
        assert_eq!(read(&conn, &format!("{family}7")), None);
        assert_eq!(
            read(&conn, &format!("{family}17")),
            Some("different:chosen".into())
        );
        assert_eq!(
            read(&conn, &format!("{family}70")),
            Some("chosen:longer".into())
        );
    }
    delete_session(&mut conn, everything(HARNESS, "chosen")).unwrap();
}

#[test]
fn retire_overwrites_the_text_of_owned_v2_fences_in_either_state() {
    const MARKER: &str = "retired-summary-in-only-the-old-move-record";
    for state in ["moved", "relocating"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        let path = dir.path().join("context.db");
        let mine = crate::move_in::fence_key("opencode", "old:id");
        let other = crate::move_in::fence_key("opencode", "other:old:id");
        let marker = |id, text| {
            json!({"version":2,"state":state,"harness":"opencode","session":id,
            "old_summary_part_data":text,"new_summary_part_data":text})
            .to_string()
        };
        save(&conn, &mine, &marker("old:id", MARKER));
        let kept = marker("other:old:id", "other-chat-summary");
        save(&conn, &other, &kept);
        let in_file = || {
            std::fs::read(&path)
                .unwrap()
                .windows(MARKER.len())
                .any(|piece| piece == MARKER.as_bytes())
        };
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        assert!(
            in_file(),
            "the fixture must hold the marker in the database file"
        );

        delete_session(&mut conn, everything(HARNESS, "old:id")).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        assert_eq!(read(&conn, &mine), None);
        assert_eq!(read(&conn, &other), Some(kept));
        assert!(
            !in_file(),
            "retire left a legacy summary marker in the database file"
        );
    }
}

#[test]
fn finished_progress_and_its_batches_go_without_a_prefix_chat_batch() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let progress = crate::move_in::runner_progress_key("pi", "old");
    let fence = crate::move_in::fence_key("pi", "old");
    save(&conn, &fence, &json!({"version":3,"state":"moved","source_runner_entries":true,
        "source_harness":"pi","source_session":"old","harness":"new","session":"new-id","runner":"same"}).to_string());
    save(
        &conn,
        &progress,
        &json!({"state":"done","target":{"harness":"new","session":"new-id","runner":"same"}})
            .to_string(),
    );
    let prefix = crate::move_batches::BATCH_PREFIX;
    let mine = format!("{prefix}{progress}:00000000");
    let other = format!("{prefix}{progress}:00000000:00000000");
    save(&conn, &mine, "orphaned text for the deleted chat");
    save(&conn, &other, "text for another chat");
    delete_session(&mut conn, everything(HARNESS, "old")).unwrap();
    assert_eq!(read(&conn, &progress), None);
    assert_eq!(read(&conn, &mine), None);
    assert_eq!(read(&conn, &other), Some("text for another chat".into()));
}

fn assert_rejects_unclassified_key(label: &str, conn: &Connection) {
    let insert = conn.execute(
        "INSERT INTO schema_migrations_meta VALUES ('unclassified:probe', 'value')",
        [],
    );
    assert!(
        matches!(insert, Err(ref e) if e.to_string().contains("unclassified schema_migrations_meta key")),
        "{label}: {insert:?}"
    );
    let known = "ck_mc_chunk_cursor:guard-probe";
    save(conn, known, "1");
    let update = conn.execute(
        "UPDATE schema_migrations_meta SET key = 'unclassified:probe' WHERE key = ?1",
        [known],
    );
    assert!(
        matches!(update, Err(ref e) if e.to_string().contains("unclassified schema_migrations_meta key")),
        "{label}: {update:?}"
    );
    assert_eq!(read(conn, known).as_deref(), Some("1"));
    assert!(read(conn, "unclassified:probe").is_none());
    conn.execute("DELETE FROM schema_migrations_meta WHERE key = ?1", [known])
        .unwrap();
}

#[test]
fn shared_context_openers_reject_an_unclassified_key_at_the_write() {
    use crate::context_db::ContextDb;

    assert_rejects_unclassified_key("in memory", &ContextDb::fresh_in_memory());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| assert_rejects_unclassified_key("fresh fixture", conn));
    for (name, db) in [
        ("foreground", ContextDb::open(&path)),
        ("background", ContextDb::open_background(&path)),
        ("mover", ContextDb::open_for_move(&path)),
    ] {
        db.unwrap()
            .with_connection(|conn| assert_rejects_unclassified_key(name, conn));
    }
    assert_rejects_unclassified_key("fixture reopen", &super::test_guard::open(&path).unwrap());
    assert_rejects_unclassified_key(
        "receiver",
        &crate::agent_data::source::connect(&path).unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    assert_rejects_unclassified_key("retire fixture", &store(dir.path()));
}

#[test]
fn shared_raw_context_fixtures_use_the_guarded_opener() {
    use crate::embedded_text_tests::source_text;
    use std::path::Path;

    // Product opens go through the connection builders exercised above.
    // Fixture accessors returning a context connection use the guarded
    // opener as well. One-off connections inside tests are not accessors.
    let accessor = regex::Regex::new(
        r"(?s)\bfn \w+\s*\(&self\)\s*->\s*(?:rusqlite::)?Connection\s*\{([^}]*)\}",
    )
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut pending = vec![root];
    let mut checked = 0;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                for found in accessor.captures_iter(&source_text(&path)) {
                    if found[1].contains("OpenFlags::SQLITE_OPEN_READ_ONLY") {
                        continue;
                    }
                    assert!(
                        found[1].contains("test_guard::open("),
                        "{}: {}",
                        path.display(),
                        &found[0]
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(
        checked >= 10,
        "expected the shared fixture accessors to be found"
    );
}
