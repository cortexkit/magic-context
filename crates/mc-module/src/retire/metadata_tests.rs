use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;

use crate::retire::delete::delete_session;
use crate::retire::tests::fixture_tests::{
    everything, pi_settled_at_rows, seed_pi_settled_at, store, HARNESS,
};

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
        "pi_rich_text_rows_settled_at:",
        "tag_revision:",
        "tag_identity_revision:",
        "legacy_ck_tag_import:",
        "pi_identity_fold_guards:",
        "hidden_child:",
        "ck_mc_search_gaps:",
    ]
    .into_iter()
    .map(|prefix| format!("{prefix}{chat}"))
    .collect::<Vec<_>>();
    keys.push(format!("tag_revision_owner:{}:old:harness", json!(chat)));
    keys.push(skip(chat));
    keys
}

#[test]
fn retire_removes_only_the_requested_pi_settled_at_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(store(dir.path()));
    let chat = "pi:chosen";
    // Seed through SQLite as an older plugin would, before the module opens the store.
    let mut expected = seed_pi_settled_at(&Connection::open(&path).unwrap(), chat);
    expected.remove(chat);

    let mut conn = crate::retire::metadata::test_guard::open(path).unwrap();
    delete_session(&mut conn, everything(HARNESS, chat)).unwrap();
    assert_eq!(pi_settled_at_rows(&conn), expected);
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
fn chunk_scope_cache_revisions_are_known_and_kept_when_a_chat_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let cache_keys = [
        "chunk_scope_repair_revision",
        "chunk_scope_repair_binding_revision",
        "chunk_scope_repair_row_revision",
    ];
    let revision = "5334366e1d7ec677f762c15f93e77fd4";
    for key in cache_keys {
        save(&conn, key, revision);
    }
    assert!(super::unknown(&conn).unwrap().is_empty());
    delete_session(&mut conn, everything(HARNESS, "retired-chat")).unwrap();
    for key in cache_keys {
        assert_eq!(read(&conn, key).as_deref(), Some(revision), "{key}");
    }
}

/// The same three store-wide rows of the 0.49 plugin on a store that also
/// holds a retired agent's chat: `ck doctor`'s count of unknown metadata
/// key families ([`super::unknown`]) names none of them, a whole retire
/// round (two list reads a minute apart, the decision, the delete) leaves
/// each byte for byte, and nothing of the deleted chat is left in any table
/// whose rows of a chat all go.
#[tokio::test(start_paused = true)]
async fn chunk_scope_cache_revisions_stay_byte_identical_through_a_retire_round() {
    use crate::retire::tests::fixture_tests::{seed_session, session_tables, AGENT, GONE};
    use crate::retire::tests::support_tests::{complete, opened, Listed, TestHost};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    // Random hex as the plugin writes it, one value stored as a blob.
    let rows = [
        (
            "chunk_scope_repair_revision",
            "5334366e1d7ec677f762c15f93e77fd4",
        ),
        (
            "chunk_scope_repair_binding_revision",
            "9f0c2b71aa04e3d8c6b5",
        ),
        ("chunk_scope_repair_row_revision", "e2a81d0c"),
    ];
    for (key, value) in &rows[..2] {
        save(&conn, key, value);
    }
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
        params![rows[2].0, rows[2].1.as_bytes()],
    )
    .unwrap();
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    let stored = |conn: &Connection| -> Vec<(String, Vec<u8>, String)> {
        conn.prepare(
            "SELECT key, CAST(value AS BLOB), typeof(value) FROM schema_migrations_meta
              WHERE key IN (?1, ?2, ?3) ORDER BY key",
        )
        .unwrap()
        .query_map(params![rows[0].0, rows[1].0, rows[2].0], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let before = stored(&conn);
    assert_eq!(before.len(), 3);
    let pause = crate::metadata_keys::went_back::key("pi");
    save(&conn, &pause, "1760000000000");
    assert!(super::unknown(&conn).unwrap().is_empty());

    let host = Arc::new(TestHost::new(conn, dir.path()));
    let listing = || complete(vec![opened(AGENT, AGENT, HARNESS, GONE)], true);
    let retire =
        crate::retire::Retire::new(Listed::with([listing(), listing()]), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        crate::retire::rows::decided(&conn, GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    assert_eq!(stored(&conn), before);
    assert_eq!(read(&conn, &pause).as_deref(), Some("1760000000000"));
    assert!(super::unknown(&conn).unwrap().is_empty());
    for (table, _) in session_tables(&conn) {
        // Tables where a deleted chat's rows may stay by design (smart
        // notes, for one) are not part of this check.
        if !crate::retire::tables::all_rows_go("context", &table) {
            continue;
        }
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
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
fn shared_context_openers_preserve_their_errors_before_installing_the_guard() {
    use crate::context_db::ContextDb;
    use std::{fs, path::Path};

    fn open_errors(path: &Path) -> [Option<String>; 6] {
        [
            ContextDb::open(path).err(),
            ContextDb::open_background(path).err(),
            ContextDb::open_for_move(path).err(),
            crate::agent_data::source::connect(path).err(),
            super::test_guard::open(path)
                .err()
                .map(|error| error.to_string()),
            ContextDb::create_for_tests(path).err(),
        ]
    }

    let dir = tempfile::tempdir().unwrap();
    let corrupt = dir.path().join("context.db");
    fs::write(&corrupt, b"not a database").unwrap();
    // The raw fixture connection opens lazily. Its caller, not the guard,
    // gets SQLite's error when it first tries to read the database.
    let native = "file is not a database";
    let corrupt_error = format!("mc.db {}: {native}", corrupt.display());
    assert_eq!(
        open_errors(&corrupt),
        [
            Some(corrupt_error.clone()),
            Some(corrupt_error.clone()),
            Some(corrupt_error),
            Some(native.into()),
            None,
            Some(format!("{} already exists", corrupt.display())),
        ]
    );
    let raw = super::test_guard::open(&corrupt).unwrap();
    assert_eq!(
        raw.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row
            .get::<_, i64>(0))
            .unwrap_err()
            .to_string(),
        native
    );

    let old = dir.path().join("old-context.db");
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "CREATE TABLE schema_migrations(version INTEGER NOT NULL);
         INSERT INTO schema_migrations VALUES (1);
         CREATE TABLE schema_migrations_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
    assert_eq!(open_errors(&old), [
        Some(format!("mc.db {}: schema version 1 is older than the base schema ({}) of mc.db", old.display(), crate::context_db::PLUGIN_SCHEMA_VERSION)),
        Some(format!("mc.db {} is at schema version 1; this ck-mc reads version {}", old.display(), crate::context_db::SCHEMA_VERSION)),
        Some(format!("move_store_version_mismatch: mc.db {} is at schema version 1; required {}; start the module once on this build before moving", old.display(), crate::context_db::SCHEMA_VERSION)),
        None, None, Some(format!("{} already exists", old.display())),
    ]);

    let read_only = dir.path().join("read-only-context.db");
    drop(ContextDb::create_for_tests(&read_only).unwrap());
    // SQLite's URI enforces read-only even for a test process that can
    // write through file permissions. A fixture create still needs to write.
    let mut uri = reqwest::Url::from_file_path(&read_only).unwrap();
    uri.set_query(Some("mode=ro"));
    let read_only = Path::new(uri.as_str());
    assert_eq!(
        open_errors(read_only),
        [
            None,
            None,
            None,
            None,
            None,
            Some("fresh schema: attempt to write a readonly database".into())
        ]
    );
    for conn in [
        super::test_guard::open(read_only).unwrap(),
        crate::agent_data::source::connect(read_only).unwrap(),
    ] {
        assert!(conn.is_readonly("main").unwrap());
        let error = conn
            .execute(
                "INSERT INTO schema_migrations_meta VALUES ('not-writable:probe', '1')",
                [],
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "attempt to write a readonly database");
    }
}

#[test]
fn shared_raw_context_fixtures_use_the_guarded_opener() {
    use crate::embedded_text_tests::source_text;

    // Product opens go through the connection builders exercised above.
    // Fixture accessors returning a context connection use the guarded
    // opener as well. One-off connections inside tests are not accessors.
    let header =
        regex::Regex::new(r"\bfn (\w+)\s*\(&self\)\s*->\s*(?:rusqlite::)?Connection\s*\{").unwrap();
    let text = regex::Regex::new(r####"(?s)r###".*?"###|r##".*?"##|r#".*?"#|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])'|//[^\n]*|/\*.*?\*/"####).unwrap();
    let scan = |source: &str| {
        let masked = text.replace_all(source, " ");
        let mut checked = 0;
        let mut unguarded = Vec::new();
        for matched in header.captures_iter(&masked) {
            let rest = &masked[matched.get(0).unwrap().end()..];
            let mut depth = 1;
            let end = rest
                .bytes()
                .position(|byte| {
                    match byte {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => (),
                    }
                    depth == 0
                })
                .expect("balanced fixture accessor body");
            let body = &rest[..end];
            if !body.contains("OpenFlags::SQLITE_OPEN_READ_ONLY") {
                checked += 1;
                if !body.contains("test_guard::open(") {
                    unguarded.push(matched[1].to_owned());
                }
            }
        }
        (checked, unguarded)
    };
    let nested = scan("impl Fixture {
        fn guarded(&self) -> Connection { let path = { self.path() }; test_guard::open(path).unwrap() }
        fn unguarded(&self) -> Connection { let path = { self.path() }; Connection::open(path).unwrap() }
    }");
    assert_eq!(nested, (2, vec!["unguarded".to_owned()]));

    let mut pending = crate::embedded_text_tests::shipped_source_roots().to_vec();
    let mut checked = 0;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = source_text(&path);
                if source.contains("Connection") {
                    let (count, unguarded) = scan(&source);
                    assert!(unguarded.is_empty(), "{}: {unguarded:?}", path.display());
                    checked += count;
                }
            }
        }
    }
    assert!(
        checked >= 10,
        "expected the shared fixture accessors to be found"
    );
}
