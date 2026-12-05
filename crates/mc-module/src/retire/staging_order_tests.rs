use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::fixture_tests::{everything, store, AGENT, HARNESS};
use crate::move_batches::{
    batch_bounds, discard_staging, record, Plan, AFTER_STAGE_CHECKSUM, BEFORE_DISCARD_TAKEOVER,
    BEFORE_MOVE_START,
};
use crate::move_in::{
    runner_progress_key,
    tests::{at_next_commit, exit_after_phase},
};
use crate::retire::{
    deciding::{mark, ToMark},
    delete::delete_session,
    rows, Done,
};

const CHAT: &str = "staging-chat";
const TEXT: &str = "only-in-staging-retired-chat-text";

fn chat() -> ToMark {
    ToMark {
        session: CHAT.to_owned(),
        agent: AGENT.to_owned(),
        named: [AGENT.to_owned()].into_iter().collect(),
        holders: vec![],
    }
}

fn plan(dest: &str, body: &str) -> Plan {
    let plan = Plan::default();
    plan.guard(&[CHAT, dest]);
    plan.phase("test/note");
    plan.execute(
        "INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,?3,1,1)",
        params![CHAT, HARNESS, body],
    )
    .unwrap();
    plan
}

fn progress(dest: &str) -> Value {
    json!({"target":{"runner":"runner", "harness":HARNESS,"session":dest}})
}

fn count_batches(conn: &Connection, key: &str) -> i64 {
    let (low, high) = batch_bounds(key);
    conn.query_row(
        "SELECT count(*) FROM schema_migrations_meta WHERE key>=?1 AND key<?2",
        params![low, high],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn discarded_same_name_stage_cannot_write_after_retire_closes_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let path = dir.path().join("context.db");
    conn.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,'existing',1,1)", params![CHAT,HARNESS]).unwrap();
    let key = runner_progress_key(HARNESS, CHAT);
    let mover_key = key.clone();
    let other_path = path.clone();
    at_next_commit("stage/start", move || {
        let mut other = Connection::open(other_path).unwrap();
        assert_eq!(
            rows::unfinished_plans(&other, CHAT).unwrap(),
            std::slice::from_ref(&mover_key)
        );
        assert_eq!(discard_staging(&mut other, &mover_key, None).unwrap(), 1);
        assert!(rows::unfinished_plans(&other, CHAT).unwrap().is_empty());
        assert_eq!(
            mark(&mut other, vec![chat()], &[], None, 1).unwrap()[0].1,
            Done::Deleted
        );
        at_next_commit("stage/batch", || {
            panic!("the discarded mover committed a scratch batch after the retire")
        });
    });
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert!(error.starts_with("session_retired:"), "{error}");
    delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
    assert!(record(&conn, &key).unwrap().is_none());
    assert_eq!(count_batches(&conn, &key), 0);
}

#[test]
fn stage_ready_declines_a_stage_owned_by_a_partial_discard() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let read = std::rc::Rc::new(std::cell::RefCell::new(None));
    let hold = read.clone();
    let other_key = key.clone();
    let path = dir.path().join("context.db");
    BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let mut other = Connection::open(path).unwrap();
            let staged = record(&other, &other_key).unwrap().unwrap();
            assert_eq!(count_batches(&other, &other_key), 1);
            exit_after_phase("stage/discard");
            assert_eq!(
                discard_staging(&mut other, &other_key, Some(&staged)).unwrap_err(),
                "simulated process exit after commit"
            );
            assert_eq!(count_batches(&other, &other_key), 0);
            let owned = record(&other, &other_key).unwrap().unwrap();
            assert_ne!(owned["stage_token"], staged["stage_token"]);
            *hold.borrow_mut() = Some(owned);
        }))
    });
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert!(error.starts_with("move_plan_changed:"), "{error}");
    assert_eq!(
        record(&conn, &key).unwrap().as_ref(),
        read.borrow().as_ref()
    );
    assert_eq!(
        rows::unfinished_plans(&conn, CHAT).unwrap(),
        std::slice::from_ref(&key)
    );
    assert_eq!(
        discard_staging(&mut conn, &key, read.borrow().as_ref()).unwrap(),
        1
    );
    plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap();
    assert_eq!(record(&conn, &key).unwrap().unwrap()["state"], "done");
}

#[test]
fn stage_ready_counts_batch_keys_after_the_content_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let path = dir.path().join("context.db");
    let first = batch_bounds(&key).0;
    AFTER_STAGE_CHECKSUM.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let conn = Connection::open(path).unwrap();
            assert_eq!(
                conn.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [first])
                    .unwrap(),
                1
            );
        }))
    });
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert_eq!(error, "move_plan_changed: the staged batch count is wrong");
    assert!(record(&conn, &key).unwrap().is_none());
    assert!(rows::unfinished_plans(&conn, CHAT).unwrap().is_empty());
}

#[test]
fn two_discards_that_observed_the_same_stage_cannot_both_take_it_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let before = stop_after_staging(&mut conn, &key, CHAT, TEXT);
    let opened = before.clone();
    let other_key = key.clone();
    let path = dir.path().join("context.db");
    let winner = std::rc::Rc::new(std::cell::RefCell::new(None));
    let owned = winner.clone();
    BEFORE_DISCARD_TAKEOVER.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let mut other = Connection::open(path).unwrap();
            exit_after_phase("stage/discard/takeover");
            let stop = discard_staging(&mut other, &other_key, Some(&opened)).unwrap_err();
            assert_eq!(stop, "simulated process exit after commit");
            *owned.borrow_mut() = record(&other, &other_key).unwrap();
        }))
    });
    assert_eq!(discard_staging(&mut conn, &key, Some(&before)).unwrap(), 0);
    assert_eq!(
        record(&conn, &key).unwrap().as_ref(),
        winner.borrow().as_ref()
    );
    assert_eq!(count_batches(&conn, &key), 1);
    assert_eq!(
        discard_staging(&mut conn, &key, winner.borrow().as_ref()).unwrap(),
        2
    );
}

fn after_commits(phase: &'static str, remaining: usize, hook: impl FnOnce() + 'static) {
    at_next_commit(phase, move || {
        if remaining == 1 {
            hook();
        } else {
            after_commits(phase, remaining - 1, hook);
        }
    });
}

fn many_batches(dest: &str, count: usize) -> Plan {
    let plan = Plan::default();
    plan.guard(&[CHAT, dest]);
    for batch in 0..count {
        plan.phase(&format!("test/note-{batch}"));
        plan.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,?3,1,1)", params![CHAT, HARNESS, TEXT]).unwrap();
    }
    plan
}

#[test]
fn live_staging_stops_at_every_boundary_of_a_competing_discard() {
    use crate::move_in::tests::writer::{fixed_clock, Clock};
    let _clock = fixed_clock(Clock::Stop, 1);
    for changes_name in [false, true] {
        let destination = if changes_name { "destination" } else { CHAT };
        // The batch step is the takeover witness: no batch count is read
        // there. At readiness the count would also catch missing batches.
        for before_ready in [false, true] {
            for boundary in 0..=4 {
                let dir = tempfile::tempdir().unwrap();
                let mut conn = store(dir.path());
                let path = dir.path().join("context.db");
                let key = runner_progress_key(HARNESS, CHAT);
                let discard_key = key.clone();
                let observed = std::rc::Rc::new(std::cell::RefCell::new(None));
                let seen = observed.clone();
                let race = move || {
                    let mut other = Connection::open(path).unwrap();
                    match boundary {
                        0 => exit_after_phase("stage/discard/takeover"),
                        1..=3 => after_commits("stage/discard", boundary, || {
                            exit_after_phase("stage/discard")
                        }),
                        4 => (),
                        _ => unreachable!(),
                    }
                    let result = discard_staging(&mut other, &discard_key, None);
                    if boundary < 4 {
                        assert_eq!(result.unwrap_err(), "simulated process exit after commit");
                    } else {
                        assert!(result.unwrap() > 0);
                    }
                    *seen.borrow_mut() = Some((
                        record(&other, &discard_key).unwrap(),
                        count_batches(&other, &discard_key),
                    ));
                };
                if before_ready {
                    AFTER_STAGE_CHECKSUM.with_borrow_mut(|hook| *hook = Some(Box::new(race)));
                } else {
                    after_commits("stage/batch", 65, race);
                }
                let plan = many_batches(destination, 66);
                let result = if changes_name {
                    plan.stage_guarded(&mut conn, &key, progress(destination), &|_| {
                        panic!("a discarded stage must not activate")
                    })
                } else {
                    plan.stage(&mut conn, &key, progress(destination))
                };
                let error = result.unwrap_err();
                assert!(error.starts_with("move_plan_changed:"), "name change={changes_name}, ready={before_ready}, discard commit={boundary}: {error}");
                let (saved, batches) = observed.borrow_mut().take().expect("forced discard ran");
                assert_eq!(record(&conn, &key).unwrap(), saved);
                assert_eq!(count_batches(&conn, &key), batches);
            }
        }
    }
}

#[test]
fn retire_overwrites_the_scratch_that_survives_an_interrupted_discard() {
    use crate::move_in::tests::writer::{fixed_clock, Clock};
    let _clock = fixed_clock(Clock::Stop, 1);
    let early = "before-ordinary-discard-marker-1c5682";
    let late = "remaining-retire-scratch-marker-七708";
    for interrupted_at in ["stage/discard/takeover", "stage/discard"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        conn.pragma_update(None, "secure_delete", 0).unwrap();
        conn.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,'existing',1,1)", params![CHAT,HARNESS]).unwrap();
        let path = dir.path().join("context.db");
        let key = runner_progress_key(HARNESS, CHAT);
        let plan = Plan::default();
        plan.guard(&[CHAT, "new-chat"]);
        for batch in 0..34 {
            plan.phase(&format!("test/note-{batch}"));
            let body = match batch {
                0 => format!("{}{early}{}", "x".repeat(5000), "x".repeat(5000)),
                33 => format!("{}{late}{}", "y".repeat(5000), "y".repeat(5000)),
                _ => "scratch filler".into(),
            };
            plan.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,?2,?3,1,1)", params![CHAT,HARNESS,body]).unwrap();
        }
        after_commits("stage/batch", 34, || exit_after_phase("stage/batch"));
        assert_eq!(
            plan.stage_guarded(&mut conn, &key, progress("new-chat"), &|_| panic!(
                "the test parks before activation"
            ))
            .unwrap_err(),
            "simulated process exit after commit"
        );
        let mut staged = record(&conn, &key).unwrap().unwrap();
        let old_token = staged.as_object_mut().unwrap().remove("stage_token");
        exit_after_phase(interrupted_at);
        assert_eq!(
            discard_staging(&mut conn, &key, None).unwrap_err(),
            "simulated process exit after commit"
        );
        let mut taken = record(&conn, &key).unwrap().unwrap();
        assert_ne!(
            taken.as_object_mut().unwrap().remove("stage_token"),
            old_token
        );
        assert_eq!(taken, staged, "the takeover changes only its token");
        let survivors = if interrupted_at.ends_with("takeover") {
            34
        } else {
            2
        };
        assert_eq!(count_batches(&conn, &key), survivors);
        assert!(rows::unfinished_plans(&conn, CHAT).unwrap().is_empty());
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let occurrences = |marker: &str| {
            std::fs::read(&path)
                .unwrap()
                .windows(marker.len())
                .filter(|bytes| *bytes == marker.as_bytes())
                .count()
        };
        assert!(occurrences(late) > 0);
        assert_eq!(
            mark(&mut conn, vec![chat()], &[], None, 1).unwrap()[0].1,
            Done::Deleted
        );
        delete_session(&mut conn, everything(HARNESS, CHAT)).unwrap();
        assert_eq!(count_batches(&conn, &key), 0);
        assert!(record(&conn, &key).unwrap().is_none());
        assert!(rows::unfinished_plans(&conn, CHAT).unwrap().is_empty());
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        assert_eq!(occurrences(late), 0);
        // The mover's discard overwrote the first chunk if it reached it;
        // otherwise the retire overwrote it with the surviving batches.
        assert_eq!(occurrences(early), 0);
    }
}

fn stop_after_staging(conn: &mut Connection, key: &str, dest: &str, body: &str) -> Value {
    exit_after_phase("stage/batch");
    assert_eq!(
        plan(dest, body)
            .stage(conn, key, progress(dest))
            .unwrap_err(),
        "simulated process exit after commit"
    );
    let staging = record(conn, key).unwrap().unwrap();
    assert_eq!(staging["state"], "staging");
    staging
}

#[test]
fn replacing_a_stage_releases_only_the_previous_attempts_other_chat() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let prior = stop_after_staging(&mut conn, &key, "old-destination", TEXT);
    assert_eq!(
        rows::unfinished_plans(&conn, "old-destination").unwrap(),
        std::slice::from_ref(&key)
    );
    exit_after_phase("stage/start");
    assert_eq!(
        plan("new-destination", TEXT)
            .stage(&mut conn, &key, progress("new-destination"))
            .unwrap_err(),
        "simulated process exit after commit"
    );
    let replacement = record(&conn, &key).unwrap().unwrap();
    assert!(replacement["stage_token"].is_string());
    assert_ne!(replacement["stage_token"], prior["stage_token"]);
    assert!(rows::unfinished_plans(&conn, "old-destination")
        .unwrap()
        .is_empty());
    assert_eq!(
        rows::unfinished_plans(&conn, "new-destination").unwrap(),
        std::slice::from_ref(&key)
    );
    assert_eq!(rows::unfinished_plans(&conn, CHAT).unwrap(), [key]);
}

#[test]
fn releasing_a_stage_invalidates_a_retire_decision_based_on_the_old_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    stop_after_staging(&mut conn, &key, CHAT, TEXT);
    let seen_epoch = rows::plan_epoch(&conn).unwrap();
    assert_eq!(
        rows::unfinished_plans(&conn, CHAT).unwrap(),
        std::slice::from_ref(&key)
    );
    assert_eq!(discard_staging(&mut conn, &key, None).unwrap(), 2);
    let stale = mark(&mut conn, vec![chat()], &[], Some(seen_epoch), 1).unwrap();
    assert_eq!(stale, [(CHAT.to_owned(), Done::Later)]);
    let current_epoch = rows::plan_epoch(&conn).unwrap();
    assert_eq!(current_epoch, seen_epoch + 1);
    assert_eq!(
        mark(&mut conn, vec![chat()], &[], Some(current_epoch), 2).unwrap()[0].1,
        Done::Deleted
    );
}

#[test]
fn a_discard_cannot_erase_a_stage_that_replaces_it_between_batches() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let stage = stop_after_staging(&mut conn, &key, CHAT, TEXT);
    let replacement = std::rc::Rc::new(std::cell::RefCell::new(None));
    let captured = replacement.clone();
    let other_key = key.clone();
    let path = dir.path().join("context.db");
    at_next_commit("stage/discard", move || {
        let mut other = Connection::open(path).unwrap();
        assert_eq!(count_batches(&other, &other_key), 0);
        *captured.borrow_mut() = Some(stop_after_staging(
            &mut other,
            &other_key,
            CHAT,
            "other attempt's scratch",
        ));
    });
    assert_eq!(discard_staging(&mut conn, &key, Some(&stage)).unwrap(), 1);
    assert_eq!(
        record(&conn, &key).unwrap().as_ref(),
        replacement.borrow().as_ref()
    );
    assert_eq!(count_batches(&conn, &key), 1);
    assert_eq!(rows::unfinished_plans(&conn, CHAT).unwrap(), [key]);
}

#[test]
fn stage_ready_cannot_take_over_an_identical_request_with_a_new_stage_token() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let replacement = std::rc::Rc::new(std::cell::RefCell::new(None));
    let capture = replacement.clone();
    let other_key = key.clone();
    let path = dir.path().join("context.db");
    AFTER_STAGE_CHECKSUM.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let mut other = Connection::open(path).unwrap();
            let before = record(&other, &other_key).unwrap().unwrap();
            exit_after_phase("stage/start");
            assert_eq!(
                plan(CHAT, TEXT)
                    .stage(&mut other, &other_key, progress(CHAT))
                    .unwrap_err(),
                "simulated process exit after commit"
            );
            let after = record(&other, &other_key).unwrap().unwrap();
            assert_eq!(count_batches(&other, &other_key), 1);
            assert_ne!(before["stage_token"], after["stage_token"]);
            *capture.borrow_mut() = Some(after);
        }))
    });
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert!(error.starts_with("move_plan_changed:"), "{error}");
    assert_eq!(
        record(&conn, &key).unwrap().as_ref(),
        replacement.borrow().as_ref()
    );
    assert_eq!(count_batches(&conn, &key), 1);
    let notes: i64 = conn
        .query_row(
            "SELECT count(*) FROM notes WHERE session_id=?1",
            [CHAT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notes, 0);
}

fn start_refuses_closed_chat(changes_name: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(rows::begin_delete(&conn, CHAT, AGENT, 1).unwrap());
    let key = runner_progress_key(HARNESS, CHAT);
    let start_committed = std::rc::Rc::new(std::cell::Cell::new(false));
    let committed = start_committed.clone();
    at_next_commit("stage/start", move || committed.set(true));
    let dest = if changes_name {
        "new-destination"
    } else {
        CHAT
    };
    let result = if changes_name {
        plan(dest, TEXT).stage_guarded(&mut conn, &key, progress(dest), &|_| {
            panic!("started a closed chat")
        })
    } else {
        plan(dest, TEXT).stage(&mut conn, &key, progress(dest))
    };
    let error = result.unwrap_err();
    assert!(error.starts_with("session_retired:"), "{error}");
    assert!(
        !start_committed.get(),
        "stage/start wrote a record before the later refusal"
    );
    assert!(record(&conn, &key).unwrap().is_none());
    assert_eq!(count_batches(&conn, &key), 0);
}

#[test]
fn stage_start_refuses_a_closed_same_name_move_without_recording_it() {
    start_refuses_closed_chat(false);
}

#[test]
fn stage_start_refuses_a_closed_name_changing_move_without_recording_it() {
    start_refuses_closed_chat(true);
}

#[test]
fn a_replaced_attempts_trim_cannot_delete_its_successors_batch() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    stop_after_staging(&mut conn, &key, CHAT, TEXT);
    let path = dir.path().join("context.db");
    let third_key = key.clone();
    let kept = std::rc::Rc::new(std::cell::RefCell::new(None));
    let save = kept.clone();
    at_next_commit("stage/start", move || {
        let mut third = Connection::open(path).unwrap();
        let staged = stop_after_staging(&mut third, &third_key, CHAT, "successor's batch");
        let body: String = third
            .query_row(
                "SELECT value FROM schema_migrations_meta WHERE key=?1",
                [batch_bounds(&third_key).0],
                |row| row.get(0),
            )
            .unwrap();
        *save.borrow_mut() = Some((staged, body));
    });
    // This attempt needs zero batches and would trim the successor's key
    // if it only used the obsolete suffix rather than checking ownership.
    let second = Plan::default();
    second.guard(&[CHAT]);
    let error = second.stage(&mut conn, &key, progress(CHAT)).unwrap_err();
    assert!(error.starts_with("move_plan_changed:"), "{error}");
    let (staged, body) = kept.borrow_mut().take().unwrap();
    assert_eq!(record(&conn, &key).unwrap(), Some(staged));
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key=?1",
            [batch_bounds(&key).0],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(
        stored,
        Some(body),
        "the obsolete trim deleted the replacing attempt's batch"
    );
}

#[test]
fn trimming_a_replaced_stage_overwrites_its_obsolete_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store(dir.path());
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    let key = runner_progress_key(HARNESS, CHAT);
    stop_after_staging(&mut conn, &key, CHAT, TEXT);
    let occurs = || {
        std::fs::read(&path)
            .unwrap()
            .windows(TEXT.len())
            .any(|bytes| bytes == TEXT.as_bytes())
    };
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert!(occurs());

    let replacement = Plan::default();
    replacement.guard(&[CHAT]);
    replacement.stage(&mut conn, &key, progress(CHAT)).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert!(
        !occurs(),
        "the trim freed staged text without overwriting it"
    );
    assert_eq!(
        conn.pragma_query_one::<i64>(None, "secure_delete").unwrap(),
        0
    );
}

#[test]
fn a_replaced_stage_skips_the_batch_content_scan() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let path = dir.path().join("context.db");
    let other_key = key.clone();
    BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
                // Replace the token while keeping the batches readable. The
                // final staging check would reject this too, after hashing.
            let other = Connection::open(path).unwrap();
            assert_eq!(other.execute("UPDATE schema_migrations_meta SET value=json_set(value,'$.stage_token','replacement-token') WHERE key=?1", [&other_key]).unwrap(), 1);
        }));
    });
    let scanned = Arc::new(AtomicBool::new(false));
    let observed = scanned.clone();
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(move |event: TraceEvent<'_>| {
        if matches!(event, TraceEvent::Stmt(_, sql) if sql.starts_with("SELECT key,value FROM schema_migrations_meta")) {
            observed.store(true, Ordering::Relaxed);
        }
    })).unwrap();
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert!(error.starts_with("move_plan_changed:"), "{error}");
    assert!(
        !scanned.load(Ordering::Relaxed),
        "the content check read another attempt's batch bodies"
    );
    assert_eq!(count_batches(&conn, &key), 1);
}

#[test]
fn same_name_ready_refuses_a_changed_batch_body() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let key = runner_progress_key(HARNESS, CHAT);
    let path = dir.path().join("context.db");
    let batch = batch_bounds(&key).0;
    BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            assert_eq!(Connection::open(path).unwrap().execute(
                "UPDATE schema_migrations_meta SET value=json_set(value,'$.phase','changed') WHERE key=?1", [batch],
            ).unwrap(), 1);
        }));
    });
    let error = plan(CHAT, TEXT)
        .stage(&mut conn, &key, progress(CHAT))
        .unwrap_err();
    assert_eq!(
        error,
        "move_plan_changed: the staged batches do not match this request"
    );
    assert!(record(&conn, &key).unwrap().is_none());
    assert_eq!(count_batches(&conn, &key), 0);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM notes WHERE session_id=?1",
            [CHAT],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}
