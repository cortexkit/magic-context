use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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

#[test]
fn metadata_write_sites_and_their_families_are_classified() {
    use crate::embedded_text_tests::{production_source, relative_name, rust_sources, source_text};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    // Enumerate the SQL sites, then follow the key constructors and the
    // shared plan writer. TypeScript and historic writers are in the table
    // by inspection, not by this Rust source scan.
    let writes = regex::Regex::new(r"(?i)\b(?:INSERT(?:\s+OR\s+\w+)?\s+INTO\s+schema_migrations_meta|UPDATE\s+schema_migrations_meta\s+SET)\b").unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            rust_sources(&src, &mut files);
        }
    }
    let found = files
        .iter()
        .filter_map(|file| {
            let n = writes
                .find_iter(&production_source(&source_text(file)))
                .count();
            (n > 0).then(|| (relative_name(root, file), n))
        })
        .collect::<BTreeMap<_, _>>();
    let expected = [
        ("mc-module/src/move_in.rs", 1),
        ("mc-module/src/move_in/runner.rs", 2),
        ("mc-module/src/move_batches.rs", 2),
        ("mc-module/src/move_renumber.rs", 4),
        ("mc-module/src/retire/rows.rs", 3),
        ("mc-module/src/retire/scrub.rs", 1),
        ("mc-module/src/replica/apply.rs", 1),
        ("mc-module/src/replica/sharing.rs", 2),
        ("mc-module/src/upkeep/chunks.rs", 2),
    ]
    .into_iter()
    .map(|(name, n)| (name.to_owned(), n))
    .collect();
    assert_eq!(
        found, expected,
        "classify new metadata write sites and their keys"
    );
    let stage = regex::Regex::new(r"\bplan\.stage(?:_guarded)?\(").unwrap();
    let stages = files
        .iter()
        .filter_map(|file| {
            let n = stage
                .find_iter(&production_source(&source_text(file)))
                .count();
            (n > 0).then(|| (relative_name(root, file), n))
        })
        .collect::<BTreeMap<_, _>>();
    let expected_stages = [
        "mc-module/src/agent_data/install.rs",
        "mc-module/src/move_in.rs",
        "mc-module/src/move_in/runner.rs",
        "mc-module/src/move_renumber.rs",
    ]
    .into_iter()
    .map(|name| {
        (
            name.to_owned(),
            if name.ends_with("runner.rs") { 2 } else { 1 },
        )
    })
    .collect();
    assert_eq!(
        stages, expected_stages,
        "classify the progress family of every new plan writer"
    );

    let families = super::FAMILIES;
    assert_eq!(
        families.len(),
        families
            .iter()
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>()
            .len()
    );
    for key in [
        crate::move_in::fence_key("h", "s"),
        crate::move_in::runner_progress_key("h", "s"),
        crate::move_in::rekey_progress_key("s"),
        crate::move_renumber::record_key("h", "s"),
        format!("{}a:00000000", crate::move_batches::BATCH_PREFIX),
        "agent_data_install:[\"cut\",\"h\",\"s\"]".into(),
        skip("s"),
        "retire_plan:s".into(),
        "retire_scrub:[\"s\"]".into(),
        crate::retire::rows::PLAN_EPOCH_KEY.into(),
        crate::retire::rows::UNKNOWN_MEMBER_KEY.into(),
        "ck_mc_chunk_cursor:project".into(),
        "replica_routine_skips".into(),
        "replica_hub_not_set_up".into(),
        "replica_join_history_unreadable".into(),
    ] {
        assert!(super::class(&key).is_some(), "classify metadata key {key}");
    }
}
