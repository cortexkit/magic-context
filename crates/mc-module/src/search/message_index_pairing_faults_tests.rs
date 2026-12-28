//! Regression sequences across message indexing, cleanup and chat ownership.

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::context_db::message_index::UNMAPPED_LIMIT;
use crate::search::messages::row_map::cleanup;
use crate::search::messages::row_map_tests::{assert_model, with_commit_noise};
use crate::search::messages::test_support::{
    delete_mapped, forget_with_generation, index_with_generation, set_watermark,
};
use crate::search::messages::*;
use std::path::PathBuf;
use std::time::Instant;

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    db: crate::context_db::ContextDb,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        Self {
            _dir: dir,
            path,
            db,
        }
    }

    fn conn(&self) -> Connection {
        crate::retire::metadata::test_guard::open(&self.path).unwrap()
    }

    fn cleanup(&self) -> bool {
        cleanup::run(&self.path, &self.db.message_index).unwrap()
    }
}

fn entry(number: u64, id: &str, body: &str) -> Entry {
    Entry::new(
        number,
        id,
        Role::User,
        number,
        vec![Part::new("p", PartBody::Text { text: body.into() })],
    )
}

fn text(conn: &Connection, session: &str, number: i64, mid: &str, body: &str) -> i64 {
    conn.execute(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
         VALUES (?1,?2,?3,'user',?4)",
        params![session, number, mid, body],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn bodies(conn: &Connection, session: &str) -> Vec<String> {
    conn.prepare("SELECT content FROM message_history_fts WHERE session_id=?1 ORDER BY rowid")
        .unwrap()
        .query_map([session], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What the module's search returns now, with the reach it computes itself.
fn found(conn: &Connection, session: &str, words: &str) -> usize {
    let reach = reach(
        conn,
        &mut Coverage::default(),
        &crate::storage_name::StorageName::own("mock", session),
        None,
    );
    app_page_with_reach(
        conn,
        &crate::storage_name::StorageId::own(session),
        words,
        None,
        0,
        10,
        &reach,
    )
    .unwrap()
    .len()
}

/// What the previous release's insert did when the number already had a map
/// entry: it pointed the entry at the new row and left the old row behind.
fn displace_like_the_previous_release(
    conn: &Connection,
    session: &str,
    number: i64,
    mid: &str,
    body: &str,
) {
    let rowid = text(conn, session, number, mid, body);
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,?2,?3)
         ON CONFLICT(session_id,message_ordinal) DO UPDATE SET fts_rowid=excluded.fts_rowid",
        params![session, number, rowid],
    )
    .unwrap();
}

/// Chat `other` keeps a dangling pointer to a rowid SQLite later reused for
/// `chat`. The row's own pointer then moves to a replacement.
fn row_named_only_by_another_chat(fixture: &Fixture) {
    let mut conn = fixture.conn();
    index(&mut conn, "mock", "chat", &[entry(1, "m1", "keep")]).unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('other',7,2)",
        [],
    )
    .unwrap();
    index(
        &mut conn,
        "mock",
        "chat",
        &[entry(1, "m1", "keep"), entry(2, "m2", "confidential")],
    )
    .unwrap();
    displace_like_the_previous_release(&conn, "chat", 2, "m2", "replacement");
    assert!(fixture.cleanup(), "the cleanup set its marker");
}

#[test]
fn fault_revert_leaves_a_row_that_only_another_chats_pointer_names() {
    let fixture = Fixture::new();
    row_named_only_by_another_chat(&fixture);
    let mut conn = fixture.conn();
    forget_with_generation(&mut conn, &fixture.db.message_index, "mock", "chat", 2).unwrap();
    // The other chat's stale pointer goes at any later time.
    forget_with_generation(&mut conn, &fixture.db.message_index, "mock", "other", 1).unwrap();
    assert_eq!(found(&conn, "chat", "confidential"), 0, "search");
    assert_eq!(bodies(&conn, "chat"), ["keep"]);
}

#[test]
fn fault_erase_leaves_a_row_that_only_another_chats_pointer_names() {
    let fixture = Fixture::new();
    row_named_only_by_another_chat(&fixture);
    let mut conn = fixture.conn();
    crate::retire::delete::erase_chat(&mut conn, "chat", "mock".to_owned(), None).unwrap();
    assert_eq!(bodies(&conn, "chat"), Vec::<String>::new());
}

#[test]
fn cleanup_restarts_from_the_beginning_when_the_upgrade_clears_its_marker() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    index(
        &mut conn,
        "mock",
        "chat",
        &[entry(1, "m1", "keep"), entry(2, "m2", "confidential")],
    )
    .unwrap();
    assert!(fixture.cleanup());
    displace_like_the_previous_release(&conn, "chat", 2, "m2", "replacement");
    assert_eq!(
        bodies(&conn, "chat"),
        ["keep", "confidential", "replacement"]
    );
    conn.execute(
        "DELETE FROM schema_migrations_meta WHERE key=?1",
        [row_map::CLEANUP_DONE],
    )
    .unwrap();
    assert!(fixture.cleanup());
    assert_eq!(found(&conn, "chat", "confidential"), 0, "search");
    assert_eq!(bodies(&conn, "chat"), ["keep", "replacement"]);
}

#[test]
fn a_running_plan_can_have_unmatched_rows_after_cleanup() {
    let fixture = Fixture::new();
    let conn = fixture.conn();
    assert!(fixture.cleanup());
    crate::retire::rows::name_plan(&conn, &["chat".into()], "offline-plan").unwrap();
    let rowid = text(&conn, "chat", 1, "m1", "text in a saved phase");
    assert_eq!(
        &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("chat"))
            .unwrap()
            .unwrap(),
        [rowid]
    );
}

#[test]
fn search_proof_only_opens_content_for_missing_rowids_but_erase_finds_hidden_text() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    let mapped = text(&conn, "chat", 1, "mapped", "ordinary");
    let hidden = text(&conn, "chat", 2, "hidden", "confidential");
    let missing = text(&conn, "chat", 3, "missing", "visible");
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES
        ('chat',1,?1),('other',7,?2)",
        params![mapped, hidden],
    )
    .unwrap();

    let content = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = content.clone();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(stmt, sql) = event {
                if stmt.sql().contains("message_history_fts_content") {
                    seen.lock()
                        .unwrap()
                        .push(stmt.expanded_sql().unwrap_or_else(|| sql.to_owned()));
                }
            }
        }),
    )
    .unwrap();
    assert!(
        matches!(screened_reach(&conn, &mut Coverage::default(), &crate::storage_name::StorageId::own("chat")),
        Reach::Partly(ids) if *ids == [missing])
    );
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    assert_eq!(
        *content.lock().unwrap(),
        [format!(
            "SELECT c0 FROM message_history_fts_content WHERE id={missing}"
        )]
    );

    assert_eq!(found(&conn, "chat", "confidential"), 0);
    assert_eq!(
        &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("chat"))
            .unwrap()
            .unwrap(),
        [hidden, missing]
    );
    crate::retire::delete::erase_chat(&mut conn, "chat", "mock".to_owned(), None).unwrap();
    assert!(bodies(&conn, "chat").is_empty());
}

#[test]
fn erase_finds_unpaired_import_text_below_the_cursor_without_a_deferred_key() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    conn.execute(
        "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,'100')",
        [cleanup::SCAN],
    )
    .unwrap();
    conn.execute("INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
        VALUES ('pi','old','mock','copy','in_progress')", []).unwrap();
    let rowid = text(&conn, "copy", 1, "m1", "imported before its map phase");
    assert!(rowid < 100);
    assert!(Coverage::default()
        .unmapped(&conn, &crate::storage_name::StorageId::own("copy"))
        .unwrap()
        .is_empty());
    assert_eq!(
        &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("copy"))
            .unwrap()
            .unwrap(),
        [rowid]
    );
    crate::retire::delete::erase_chat(&mut conn, "copy", "mock".to_owned(), None).unwrap();
    assert!(bodies(&conn, "copy").is_empty());
}

#[test]
fn deleting_a_mapped_number_checks_both_its_owner_and_number() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let other = text(&conn, "other", 1, "m1", "not ours");
    let wrong_number = text(&conn, "chat", 7, "m7", "keep ordinal seven");
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES
        ('chat',1,?1),('chat',2,?2),('chat',7,?2)",
        params![other, wrong_number],
    )
    .unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert!(delete_mapped(&tx, &crate::storage_name::StorageId::own("chat"), 1, 2).unwrap());
    tx.commit().unwrap();
    assert_eq!(bodies(&conn, "chat"), ["keep ordinal seven"]);
    assert_eq!(bodies(&conn, "other"), ["not ours"]);
}

#[test]
fn an_empty_append_to_an_existing_number_removes_its_old_text() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    index(&mut conn, "mock", "chat", &[entry(1, "m1", "old body")]).unwrap();
    set_watermark(&conn, "mock", "chat", 0).unwrap();
    index(&mut conn, "mock", "chat", &[entry(1, "m1", "")]).unwrap();
    assert_model(&conn, "chat", &[]);
}

#[test]
fn append_preserves_its_new_text_when_a_stale_pointer_names_the_reused_rowid() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let rowid = text(&conn, "chat", 1, "m1", "deleted body");
    conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('chat',1,?1)", [rowid]).unwrap();
    conn.execute("DELETE FROM message_history_fts WHERE rowid=?1", [rowid])
        .unwrap();
    index(&mut conn, "mock", "chat", &[entry(1, "m1", "new body")]).unwrap();
    assert_model(&conn, "chat", &[("m1".into(), "new body".into())]);
}

/// Until the cleanup reaches them, replacing the newest message skips the
/// chat's unmatched rows whenever that message itself is mapped.
#[test]
fn cleanup_restores_normal_truncation_on_a_later_growing_reply() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    index(&mut conn, "mock", "chat", &[entry(1, "m1", "words")]).unwrap();
    text(&conn, "chat", 3, "m3", "confidential");
    index_with_generation(
        &mut conn,
        &fixture.db.message_index,
        "mock",
        "chat",
        &[entry(1, "m1", "words and more")],
    )
    .unwrap();
    assert_eq!(found(&conn, "chat", "confidential"), 1);
    assert!(fixture.cleanup());
    index_with_generation(
        &mut conn,
        &fixture.db.message_index,
        "mock",
        "chat",
        &[entry(1, "m1", "words grow again")],
    )
    .unwrap();
    assert_eq!(found(&conn, "chat", "confidential"), 0);
}

#[test]
fn fault_cleanup_deletes_unique_text_that_shares_only_a_message_id() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    index(
        &mut conn,
        "mock",
        "chat",
        &[
            entry(1, "m1", "first"),
            entry(2, "m2", ""),
            entry(3, "m3", "third"),
        ],
    )
    .unwrap();
    // An old indexer filed message 2's text under the id of the next one.
    text(&conn, "chat", 2, "m3", "secondwords");
    assert_eq!(found(&conn, "chat", "secondwords"), 1);
    assert!(fixture.cleanup());
    assert_eq!(found(&conn, "chat", "secondwords"), 1);
}

#[test]
fn fault_cleanup_deletes_all_but_one_row_with_an_empty_message_id() {
    let fixture = Fixture::new();
    let conn = fixture.conn();
    conn.execute(
        "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES ('chat','mock',2,0)",
        [],
    )
    .unwrap();
    text(&conn, "chat", 1, "", "firstwords");
    text(&conn, "chat", 2, "", "secondwords");
    assert!(fixture.cleanup());
    assert_eq!(bodies(&conn, "chat"), ["firstwords", "secondwords"]);
}

/// A plan names its chat only when staging starts, after it was computed.
#[test]
fn fault_cleanup_between_planning_and_staging_makes_the_move_fail_for_good() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    // The host numbered a marker row the runner does not number, so every
    // later message moves down by one.
    let stored = [
        ("m1", "one"),
        ("marker", ""),
        ("m2", "two"),
        ("m3", "three"),
    ];
    let all: Vec<_> = (1..)
        .zip(stored)
        .map(|(n, (mid, words))| entry(n, mid, words))
        .collect();
    index(&mut conn, "opencode", "chat", &all).unwrap();
    conn.execute(
        "DELETE FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=3",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
         VALUES ('chat','opencode',1,1,4,'m1','m3','fixture','fixture',0)",
        [],
    )
    .unwrap();
    let messages: Vec<crate::move_renumber::HostMessage> = serde_json::from_value(serde_json::json!([
        {"entry":1,"mid":"m1"},{"entry":null,"mid":"marker"},{"entry":2,"mid":"m2"},{"entry":3,"mid":"m3"}
    ]))
    .unwrap();
    let newest = cortexkit_role_compaction::read::Cursor::new(3, "m3", "digest");
    let numbering = crate::move_renumber::Numbering::opencode(&messages, &newest).unwrap();
    let plan = crate::move_batches::Plan::default();
    plan.guard(&["chat"]);
    let destination = Some(("mock", "chat"));
    let record = crate::move_renumber::plan_renumber(
        &conn,
        "opencode",
        "chat",
        &numbering,
        &plan,
        destination,
    )
    .unwrap();

    assert!(fixture.cleanup());

    let staged = plan.stage(
        &mut conn,
        &crate::move_renumber::record_key("opencode", "chat"),
        record,
    );
    let retried = crate::move_renumber::renumber_for_move(
        &mut conn,
        "opencode",
        "chat",
        &numbering,
        destination,
    );
    assert_eq!(staged, Err(crate::move_batches::CLEANUP_CHANGED.into()));
    assert_eq!(retried, Ok(()));
}

/// Reading a long chat's mapped rows for each unmatched row takes longer
/// than the gap between two commits of any other writer.
#[test]
fn fault_cleanup_never_passes_a_page_of_a_long_chat_while_others_commit() {
    let fixture = Fixture::new();
    let conn = fixture.conn();
    conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<20000)
         INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
             SELECT n,'chat',n,'m'||n,'user','words' FROM seq;
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
             SELECT 'chat',id,id FROM message_history_fts_docsize;
         WITH RECURSIVE seq(n) AS (SELECT 20001 UNION ALL SELECT n+1 FROM seq WHERE n<20032)
         INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
             SELECT n,'chat',n,'m'||n,'user','words' FROM seq;",
    )
    .unwrap();
    with_commit_noise(&fixture.path, |_| {
        for round in 0..3 {
            let started = Instant::now();
            let done = cleanup::run(&fixture.path, &fixture.db.message_index);
            let scan: Option<String> = conn
                .query_row(
                    "SELECT value FROM schema_migrations_meta WHERE key=?1",
                    [cleanup::SCAN],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            eprintln!(
                "round {round}: done={done:?} cursor={scan:?} in {:?}",
                started.elapsed()
            );
        }
    });
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts_docsize d WHERE NOT EXISTS
             (SELECT 1 FROM message_fts_rowid_map WHERE fts_rowid=d.id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "three upkeep rounds, 45 minutes apart in service");
}

/// Erasing or retiring marks the import record finished before it looks for
/// the chat's text, so the lookup no longer sees that an import was running.
#[test]
fn fault_erase_and_retire_miss_text_of_an_interrupted_import() {
    for retire in [false, true] {
        let fixture = Fixture::new();
        let mut conn = fixture.conn();
        assert!(fixture.cleanup());
        // The import wrote its text and stopped before writing the map.
        conn.execute(
            "INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
             VALUES ('pi','old','mock','copy','in_progress')",
            [],
        )
        .unwrap();
        text(&conn, "copy", 1, "m1", "confidential");
        if retire {
            crate::retire::delete::delete_session(
                &mut conn,
                crate::retire::delete::Target {
                    session: "copy",
                    agent: "fixture-agent",
                },
            )
            .unwrap();
        } else {
            crate::retire::delete::erase_chat(&mut conn, "copy", "mock".to_owned(), None).unwrap();
        }
        assert_eq!(
            bodies(&conn, "copy"),
            Vec::<String>::new(),
            "retire={retire}"
        );
    }
}

/// Only a bounded number of unpaired rows is looked through. When there are
/// more, the answer is "unknown" and an erase reads the whole index, so text
/// behind the bound goes, too.
#[test]
fn erase_finds_unpaired_text_behind_more_rows_than_are_looked_through() {
    let fixture = Fixture::new();
    let mut conn = fixture.conn();
    let fill = |conn: &Connection, rows: usize| {
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             SELECT 'other',i,'m'||i,'user','filler' FROM n",
            [i64::try_from(rows).unwrap()],
        )
        .unwrap();
    };
    fill(&conn, UNMAPPED_LIMIT - 1);
    let last_looked_at = text(&conn, "near", 1, "m1", "text at the bound");
    assert_eq!(
        &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("near"))
            .unwrap()
            .unwrap(),
        [last_looked_at]
    );
    text(&conn, "far", 1, "m1", "confidential");
    assert!(
        row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("far"))
            .unwrap()
            .is_none()
    );
    crate::retire::delete::erase_chat(&mut conn, "far", "mock".to_owned(), None).unwrap();
    assert!(bodies(&conn, "far").is_empty());
}
