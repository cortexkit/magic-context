use std::time::Instant;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::fixture_tests::{everything, store, AGENT, HARNESS};
use crate::move_in::{fence_key, rekey_progress_key, runner_progress_key};
use crate::retire::delete::{delete_session, delete_with_move_records};
use crate::retire::move_records::MoveRecords;

fn put(conn: &Connection, key: &str, value: &Value) -> String {
    let value = value.to_string();
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
        params![key, value],
    )
    .unwrap();
    value
}

fn raw(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM schema_migrations_meta WHERE key = ?1",
        [key],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

fn runner_fence(from: &str, to: &str) -> Value {
    json!({
        "version": 3, "state": "moved", "source_runner_entries": true,
        "source_harness": "pi", "source_session": from,
        "harness": "opencode2", "session": to, "runner": "runner",
    })
}

fn progress(target: &str) -> Value {
    json!({"state":"done", "checksum":"list", "target":{"harness":"opencode2", "session":target, "runner":"runner"}})
}

#[test]
fn removing_finished_progress_releases_its_lingering_index_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let (source, target) = ("source", "destination");
    let plan = runner_progress_key("pi", source);
    put(
        &conn,
        &fence_key("pi", source),
        &runner_fence(source, target),
    );
    put(&conn, &plan, &progress(target));
    crate::retire::rows::name_plan(&conn, &[target.to_owned()], &plan).unwrap();
    delete_session(&mut conn, everything(HARNESS, source)).unwrap();
    assert!(raw(&conn, &plan).is_none());
    assert!(crate::retire::rows::unfinished_plans(&conn, target)
        .unwrap()
        .is_empty());
}

#[test]
fn a_runner_fence_at_another_chats_key_does_not_prove_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let wrong_key = fence_key("pi", "third-chat");
    let plan = runner_progress_key("pi", "source");
    let fence = put(&conn, &wrong_key, &runner_fence("source", "destination"));
    let saved_progress = put(&conn, &plan, &progress("destination"));
    let snapshot = MoveRecords::read(&conn).unwrap();
    assert_eq!(snapshot.unowned().map(|(_, n)| n).sum::<usize>(), 2);
    delete_with_move_records(&mut conn, everything(HARNESS, "source"), &snapshot).unwrap();
    assert_eq!(raw(&conn, &wrong_key), Some(fence));
    assert_eq!(raw(&conn, &plan), Some(saved_progress));
}

#[tokio::test(start_paused = true)]
async fn changed_move_progress_leaves_the_group_for_a_retry_with_a_fresh_snapshot() {
    use super::support_tests::{nothing_listed, TestHost};
    use crate::retire::{rows, Retire, REPEAT_AFTER};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let id = "source";
    let fence = fence_key("pi", id);
    let plan = runner_progress_key("pi", id);
    let original_fence = put(&conn, &fence, &runner_fence(id, "destination"));
    put(&conn, &plan, &progress("destination"));
    assert!(rows::begin_delete(&conn, id, AGENT, 1).unwrap());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let mut revised = progress("destination");
    revised["checksum"] = "revised-list".into();
    let revised = revised.to_string();
    let (key, value) = (plan.clone(), revised.clone());
    let mut updated = false;
    *host.on_stop.lock().unwrap() = Some(Box::new(move |conn| {
        if !std::mem::replace(&mut updated, true) {
            conn.execute(
                "UPDATE schema_migrations_meta SET value=?2 WHERE key=?1",
                params![key, value],
            )
            .unwrap();
        }
    }));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    retire.check().await;
    {
        let conn = host.conn.lock().unwrap();
        assert_eq!(rows::decided(&conn, id).unwrap().unwrap().0, "deleting");
        assert_eq!(raw(&conn, &fence), Some(original_fence));
        assert_eq!(raw(&conn, &plan), Some(revised));
    }
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    let conn = host.conn.lock().unwrap();
    assert_eq!(rows::decided(&conn, id).unwrap().unwrap().0, "deleted");
    assert_eq!((raw(&conn, &fence), raw(&conn, &plan)), (None, None));
}

#[tokio::test(start_paused = true)]
async fn applying_runner_progress_without_fences_holds_both_chats_until_done() {
    use super::support_tests::{complete, opened, Listed, TestHost};
    use crate::retire::{deciding::MOVE_UNFINISHED, rows, Retire, REPEAT_AFTER};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let source = "old:source";
    let target = "new-target";
    let key = runner_progress_key("pi", source);
    let mut record = progress(target);
    record["state"] = "applying".into();
    put(&conn, &key, &record);
    let listed = complete(
        vec![
            opened(AGENT, AGENT, "pi", source),
            opened(AGENT, AGENT, "opencode2", target),
        ],
        true,
    );
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(Listed::with([listed]), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    {
        let conn = host.conn.lock().unwrap();
        let left = rows::left_stored(&conn).unwrap();
        for id in [source, target] {
            assert!(
                left.contains(&(id.to_owned(), MOVE_UNFINISHED.to_owned())),
                "{id}: {left:?}"
            );
            assert!(!rows::closed_chat(&conn, id).unwrap());
        }
        conn.execute(
            "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1",
            params![key, progress(target).to_string()],
        )
        .unwrap();
    }
    for _ in 0..2 {
        tokio::time::advance(REPEAT_AFTER).await;
        retire.check().await;
    }
    let conn = host.conn.lock().unwrap();
    for id in [source, target] {
        assert_eq!(rows::decided(&conn, id).unwrap().unwrap().0, "deleted");
    }
}

#[test]
fn only_the_owned_source_fence_and_corroborated_runner_progress_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let source = "alfonso:bg_chat";
    let similar = "prefix:alfonso:bg_chat";
    let old = fence_key("pi", source);
    let new = fence_key("opencode2", "dest");
    let plan = runner_progress_key("pi", source);
    let other_fence = fence_key("pi", similar);
    let other_plan = runner_progress_key("pi", similar);
    let mut fence = runner_fence(source, "dest");
    fence["previous_move"] = runner_fence("before", source);
    put(&conn, &old, &fence);
    let destination = put(&conn, &new, &fence);
    put(&conn, &plan, &progress("dest"));
    let other = put(&conn, &other_fence, &runner_fence(similar, "other-dest"));
    let other_progress = put(&conn, &other_plan, &progress("other-dest"));

    delete_session(&mut conn, everything(HARNESS, source)).unwrap();
    assert_eq!(raw(&conn, &old), None);
    assert_eq!(raw(&conn, &plan), None);
    assert_eq!(raw(&conn, &new), Some(destination));
    assert_eq!(raw(&conn, &other_fence), Some(other));
    assert_eq!(raw(&conn, &other_plan), Some(other_progress));
}

#[test]
fn earlier_names_are_those_whose_own_record_names_the_same_move() {
    use crate::retire::move_records::earlier_names;
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let first = runner_fence("one", "two");
    let mut second = runner_fence("two", "three");
    second["source_harness"] = "opencode2".into();
    second["harness"] = "codex".into();
    second["previous_move"] = first.clone();
    // The old name's record can also list rows that arrived late.
    let mut left = first;
    left["late_source"] = json!({"rows": {"notes": 1}});
    put(&conn, &fence_key("pi", "one"), &left);
    put(&conn, &fence_key("opencode2", "two"), &second);
    put(&conn, &fence_key("codex", "three"), &second);

    let names = |harness, chat| earlier_names(&conn, harness, chat).unwrap();
    let (one, two) = (
        ("pi".to_owned(), "one".to_owned()),
        ("opencode2".to_owned(), "two".to_owned()),
    );
    assert_eq!(names("codex", "three"), [two.clone(), one]);
    assert!(names("opencode2", "two").is_empty(), "a name it left");
    assert!(names("codex", "never-moved").is_empty());

    // The first name was erased, and another chat moved into it since.
    let key = fence_key("pi", "one");
    conn.execute("DELETE FROM schema_migrations_meta WHERE key = ?1", [&key])
        .unwrap();
    assert_eq!(names("codex", "three"), std::slice::from_ref(&two));
    let mut new_chat = runner_fence("elsewhere", "one");
    new_chat["harness"] = "pi".into();
    put(&conn, &key, &new_chat);
    assert_eq!(names("codex", "three"), [two]);
}

#[test]
fn a_runner_progress_target_that_disagrees_is_left_stored_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key("pi", "source");
    let old = fence_key("pi", "source");
    put(&conn, &old, &runner_fence("source", "actual"));
    let original = put(&conn, &key, &progress("wrong-target"));
    let records = MoveRecords::read(&conn).unwrap();
    assert_eq!(
        records.unowned().collect::<Vec<_>>(),
        [(crate::move_in::RUNNER_PROGRESS_PREFIX, 1)]
    );
    delete_with_move_records(&mut conn, everything(HARNESS, "source"), &records).unwrap();
    assert_eq!(raw(&conn, &old), None);
    assert_eq!(raw(&conn, &key), Some(original));
}

#[test]
fn plugin_alias_and_renumber_need_a_finished_rekey_owned_by_the_same_id() {
    for (chat, rekey) in [
        ("ours", Some("ours")),
        ("another", Some("other")),
        ("missing", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        let alias = fence_key("opencode", chat);
        let dest = fence_key("opencode2", chat);
        let renumber = crate::move_renumber::record_key("opencode", chat);
        if let Some(owner) = rekey {
            put(
                &conn,
                &rekey_progress_key(owner),
                &json!({"state":"done","from":"opencode","to":"opencode2"}),
            );
        }
        let fence = json!({"version":3, "state":"moved", "harness":"opencode2", "session":chat,"runner":"runner"});
        let original = put(&conn, &alias, &fence);
        put(&conn, &dest, &fence);
        let record = put(&conn, &renumber, &json!({"checksum":"legacy-list"}));
        let snapshot = MoveRecords::read(&conn).unwrap();
        let reached = rekey == Some(chat);
        assert_eq!(snapshot.unowned().count(), if reached { 0 } else { 2 });
        delete_with_move_records(&mut conn, everything(HARNESS, chat), &snapshot).unwrap();
        assert_eq!(raw(&conn, &alias), (!reached).then_some(original));
        assert_eq!(raw(&conn, &renumber), (!reached).then_some(record));
        assert_eq!(raw(&conn, &dest), None);
        if let Some(owner) = rekey {
            assert_eq!(raw(&conn, &rekey_progress_key(owner)).is_none(), reached);
        }
    }
}

#[test]
fn a_restart_between_chat_rows_and_move_records_does_not_lose_the_ownership_proof() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let id = "old-chat";
    conn.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1, ?2, 'chat note',1,1)", params![id,HARNESS]).unwrap();
    let old = fence_key("pi", id);
    let plan = runner_progress_key("pi", id);
    put(&conn, &old, &runner_fence(id, "new-chat"));
    put(&conn, &plan, &progress("new-chat"));
    assert!(crate::retire::rows::begin_delete(&conn, id, AGENT, 1).unwrap());
    crate::move_in::tests::exit_after_phase("retire/notes");
    assert_eq!(
        delete_session(&mut conn, everything(HARNESS, id)).unwrap_err(),
        "simulated process exit after commit"
    );
    assert!(raw(&conn, &old).is_some());
    assert!(raw(&conn, &plan).is_some());
    let path: String = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name='main'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    let mut conn = Connection::open(path).unwrap();
    let notes: i64 = conn
        .query_row(
            "SELECT count(*) FROM notes WHERE session_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(notes, 0);
    delete_session(&mut conn, everything(HARNESS, id)).unwrap();
    assert_eq!(raw(&conn, &old), None);
    assert_eq!(raw(&conn, &plan), None);
}

#[test]
fn move_record_inventory_reads_ten_thousand_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let tx = conn.transaction().unwrap();
    for n in 0..2500 {
        let (old, new, separate) = (
            format!("old-{n}"),
            format!("new-{n}"),
            format!("separate-{n}"),
        );
        let fence = runner_fence(&old, &new);
        put(&tx, &fence_key("pi", &old), &fence);
        put(&tx, &fence_key("opencode2", &new), &fence);
        put(&tx, &runner_progress_key("pi", &old), &progress(&new));
        put(
            &tx,
            &fence_key("pi", &separate),
            &json!({"version":3,"state":"moved","harness":"pi","session":separate}),
        );
    }
    tx.commit().unwrap();
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    let start = Instant::now();
    let snapshot = MoveRecords::read(&conn).unwrap();
    eprintln!(
        "move record inventory: 10,000 rows in {:?}, context.db {} bytes",
        start.elapsed(),
        page_count * page_size,
    );
    assert_eq!(snapshot.unowned().count(), 0);
    assert_eq!(snapshot.keys("old-2499").count(), 2);
    assert_eq!(snapshot.keys("new-2499").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn retire_does_not_read_move_families_until_a_round_has_a_chat_to_delete() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    use super::support_tests::{complete, opened, Listed, TestHost};
    use crate::retire::{deciding::MOVE_UNFINISHED, rows, Retire, REPEAT_AFTER};

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let session = "held-chat".to_owned();
    let plan = runner_progress_key("pi", &session);
    rows::name_plan(&conn, std::slice::from_ref(&session), &plan).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&reads);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    host.conn.lock().unwrap().trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(move |event: TraceEvent<'_>| {
        if matches!(event, TraceEvent::Stmt(_, sql) if sql.contains("SELECT key, value, 0 FROM schema_migrations_meta")) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    })).unwrap();
    let retire = Retire::new(
        Listed::with([complete(vec![opened(AGENT, AGENT, "pi", &session)], true)]),
        Arc::clone(&host),
    );
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(
        rows::left_stored(&host.conn.lock().unwrap()).unwrap(),
        [(session.clone(), MOVE_UNFINISHED.to_owned())]
    );
    assert_eq!(reads.load(Ordering::Relaxed), 0);

    // The same trace does see the inventory when a later decision closes it.
    rows::unname_plan(&host.conn.lock().unwrap(), &[session], &plan).unwrap();
    for _ in 0..2 {
        tokio::time::advance(REPEAT_AFTER).await;
        retire.check().await;
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

const SCRATCH_TEXT: &str = "retired-scratch-only-phrase-not-in-a-chat-row";
const STAGER: &str = "staging-source";

fn staged_sql(conn: &mut Connection, key: &str, batches: usize) -> Result<(), String> {
    let plan = crate::move_batches::Plan::default();
    plan.guard(&[STAGER, "new-name"]);
    for batch in 0..batches {
        // Distinct phases ensure these are separate durable plan units.
        plan.phase(&format!("test/{batch}"));
        plan.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,?3,1,1)", params![STAGER,HARNESS,SCRATCH_TEXT]).unwrap();
    }
    let record = json!({"target":{"runner":"runner", "session":"new-name", "harness":"other"}});
    plan.stage_guarded(conn, key, record, &|_| Ok(()))
}

fn staging_fixture(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    conn.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,'existing note',1,1)", params![STAGER,HARNESS]).unwrap();
    conn
}

fn mark_stager(conn: &mut Connection) {
    use crate::retire::deciding::{mark, ToMark};
    let decided = mark(
        conn,
        vec![ToMark {
            session: STAGER.to_owned(),
            agent: AGENT.to_owned(),
            named: [AGENT.to_owned()].into_iter().collect(),
            holders: vec![],
        }],
        &[],
        None,
        1,
    )
    .unwrap();
    assert_eq!(decided, [(STAGER.to_owned(), crate::retire::Done::Deleted)]);
}

fn has_scratch(conn: &Connection) -> bool {
    let (low, high) = crate::move_batches::batch_bounds(&runner_progress_key(HARNESS, STAGER));
    conn.query_row("SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key >= ?1 AND key < ?2 AND instr(value, ?3)>0)", params![low, high, SCRATCH_TEXT], |row| row.get(0)).unwrap()
}

fn assert_scratch_removed(conn: Connection, key: &str, db: &std::path::Path) {
    assert_eq!(raw(&conn, key), None);
    assert!(!has_scratch(&conn));
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(conn);
    let image = std::fs::read(db).unwrap();
    assert!(!image
        .windows(SCRATCH_TEXT.len())
        .any(|piece| piece == SCRATCH_TEXT.as_bytes()));
}

#[test]
fn a_retire_closing_mid_stage_refuses_the_next_scratch_write_and_overwrites_the_batches() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = staging_fixture(dir.path());
    let db = dir.path().join("context.db");
    let key = runner_progress_key(HARNESS, STAGER);
    let other = db.clone();
    let reached_start = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = reached_start.clone();
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || observed.set(true)));
    });
    crate::move_in::tests::at_next_commit("stage/batch", move || {
        let mut reader = Connection::open(other).unwrap();
        assert!(has_scratch(&reader));
        assert_eq!(crate::retire::rows::plan_epoch(&reader).unwrap(), 0);
        mark_stager(&mut reader);
    });
    let refused = staged_sql(&mut conn, &key, 3).unwrap_err();
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| *hook = None);
    assert!(
        !reached_start.get(),
        "the staging writer kept committing after the retire closed its source"
    );
    assert!(refused.starts_with("session_retired:"), "{refused}");
    assert_scratch_removed(conn, &key, &db);
}

#[test]
fn an_abandoned_stage_does_not_hold_a_retire_and_is_overwritten_with_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = staging_fixture(dir.path());
    let db = dir.path().join("context.db");
    let key = runner_progress_key(HARNESS, STAGER);
    crate::move_in::tests::exit_after_phase("stage/batch");
    let stop = staged_sql(&mut conn, &key, 1).unwrap_err();
    assert_eq!(stop, "simulated process exit after commit");
    assert!(has_scratch(&conn));
    mark_stager(&mut conn);
    delete_session(&mut conn, everything(HARNESS, STAGER)).unwrap();
    let notes: i64 = conn
        .query_row(
            "SELECT count(*) FROM notes WHERE session_id=?1",
            [STAGER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notes, 0);
    assert_scratch_removed(conn, &key, &db);
}
