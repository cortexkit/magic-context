use super::*;

const FTS_PHASE: &str = "renumber/message_history_fts";
const OLD_REKEY: &str = "UPDATE message_history_fts SET session_id=?1, message_ordinal=?2, message_id=?3 WHERE rowid=?4";
const OLD_DELETE: &str = "DELETE FROM message_history_fts WHERE rowid = ?1";
const SIZE_NOTICE: &str = "this run replayed older search units without a text-size estimate";

fn fix_fixture_timestamps(fixture: &Fixture) {
    fixture
        .context()
        .execute_batch(
            "UPDATE schema_migrations SET applied_at=0;
        UPDATE message_history_index SET updated_at=0;
        UPDATE message_history_source SET updated_at=0;",
        )
        .unwrap();
}

fn finished_search_digest(fixture: &Fixture) -> String {
    use sha2::{Digest, Sha256};

    let conn = fixture.context();
    let image = [
        "message_history_fts",
        "message_fts_rowid_map",
        "message_history_source",
        "message_history_index",
    ]
    .map(|table| rows(&conn, &format!("SELECT rowid,* FROM {table}"), &[]));
    format!("{:x}", Sha256::digest(serde_json::to_vec(&image).unwrap()))
}

fn progress(conn: &Connection) -> (String, Value) {
    let key = crate::move_in::runner::progress_key("opencode2", SOURCE);
    let progress = crate::move_batches::record(conn, &key).unwrap().unwrap();
    (key, progress)
}

fn rewrite_unit(fixture: &Fixture, nth: usize, old_sql: &str, limit: usize) -> (usize, usize) {
    let conn = fixture.context();
    let (key, progress) = progress(&conn);
    let (index, mut unit) = (0..progress["batches"].as_u64().unwrap() as usize)
        .map(|index| {
            (
                index,
                crate::move_batches::saved_unit_json(&conn, &key, index),
            )
        })
        .filter(|(_, unit)| unit["phase"] == FTS_PHASE)
        .nth(nth)
        .expect("a saved FTS unit");
    let (prefix, arguments) = match old_sql {
        OLD_REKEY => (
            "UPDATE message_history_fts SET session_id=?1, message_ordinal=?2, message_id=?3",
            4,
        ),
        OLD_DELETE => ("DELETE FROM message_history_fts", 1),
        _ => unreachable!(),
    };
    let mut rewritten = 0;
    for write in unit["writes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .filter(|write| write["sql"].as_str().unwrap().starts_with(prefix))
        .take(limit)
    {
        write["sql"] = old_sql.into();
        write["args"].as_array_mut().unwrap().truncate(arguments);
        rewritten += 1;
    }
    assert!(
        rewritten != 0,
        "the fixture must actually contain the legacy SQL"
    );
    crate::move_batches::replace_saved_unit_json(&conn, &key, index, &unit);
    (index, rewritten)
}

#[test]
fn cap_probe_resume_plan_with_older_statement_spelling() {
    let (fixture, req) = indexed_fixture(&[1_000; 6]);
    fix_fixture_timestamps(&fixture);
    staged_move(&fixture, &req);
    let reference = Fixture::from_bytes(&fixture.bytes());
    assert_eq!(rewrite_unit(&fixture, 0, OLD_REKEY, 6).1, 6);
    let (moved, logs) = crate::test_log::logged(|| fixture.run(&req));
    let moved = moved.unwrap();
    assert!(!moved.source_advanced);
    let count = logs
        .lines()
        .filter(|line| line.contains(SIZE_NOTICE))
        .collect::<Vec<_>>();
    assert_eq!(count.len(), 1, "{logs}");
    assert!(count[0].contains("unsized_unit_count=1"), "{logs}");
    assert!(
        !count[0].contains(OLD_REKEY),
        "the notice must not log the saved SQL"
    );
    let first = serde_json::to_value(&moved).unwrap();
    let (retried, logs) = crate::test_log::logged(|| fixture.run(&req));
    assert_eq!(serde_json::to_value(retried.unwrap()).unwrap(), first);
    assert!(!logs.contains(SIZE_NOTICE));
    let expected = reference.run(&req).unwrap();
    same_finished_move((&fixture, &moved), (&reference, &expected));
    assert_eq!(
        finished_search_digest(&fixture),
        "61d7b694b3ff94199032a732e14421d555bba97f39a0a462c15a448732c93b99",
        "the finished search rows must match replay before byte sizing"
    );
}

#[test]
fn move_resumes_with_the_older_fts_delete_spelling() {
    let (fixture, req) = indexed_fixture(&[1_000; 32]);
    fixture.context().execute(
        "INSERT INTO message_history_fts (rowid,session_id,message_id,message_ordinal,role,content)
         VALUES (100,?1,'unmapped-duplicate',32,'user','old duplicate text')", [SOURCE],
    ).unwrap();
    staged_move(&fixture, &req);
    let reference = Fixture::from_bytes(&fixture.bytes());
    assert_eq!(rewrite_unit(&fixture, 0, OLD_REKEY, 1).1, 1);
    assert_eq!(rewrite_unit(&fixture, 1, OLD_DELETE, 1).1, 1);
    let (moved, logs) = crate::test_log::logged(|| fixture.run(&req));
    let moved = moved.unwrap();
    assert!(!moved.source_advanced);
    let count = logs
        .lines()
        .filter(|line| line.contains(SIZE_NOTICE))
        .collect::<Vec<_>>();
    assert_eq!(count.len(), 1, "{logs}");
    assert!(count[0].contains("unsized_unit_count=2"), "{logs}");
    assert!(!count[0].contains(OLD_DELETE));
    let expected = reference.run(&req).unwrap();
    same_finished_move((&fixture, &moved), (&reference, &expected));
    assert_eq!(
        fixture
            .context()
            .query_row(
                "SELECT count(*) FROM message_history_fts WHERE rowid=100",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ReplayTransaction {
    old: usize,
    sized: usize,
    units: usize,
}

thread_local! {
    static TRANSACTIONS: RefCell<Vec<ReplayTransaction>> = const { RefCell::new(Vec::new()) };
}

fn trace_replay(event: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Stmt(stmt, sql) = event else {
        return;
    };
    if sql.starts_with("--") {
        return;
    }
    let sql = stmt.sql();
    TRANSACTIONS.with_borrow_mut(|transactions| {
        if sql.trim() == "BEGIN IMMEDIATE" {
            transactions.push(ReplayTransaction::default());
        } else if let Some(tx) = transactions.last_mut() {
            if matches!(sql.as_ref(), OLD_REKEY | OLD_DELETE) {
                tx.old += 1;
            } else if sql.starts_with("UPDATE message_history_fts SET") {
                tx.sized += 1;
            } else if sql == "DELETE FROM schema_migrations_meta WHERE key=?1" {
                tx.units += 1;
            }
        }
    });
}

#[test]
fn move_isolates_a_whole_older_unit_and_resumes_at_its_boundaries() {
    let _clock = writer::fixed_clock(writer::Clock::Continue, 64);
    let (fixture, req) = indexed_fixture(&[1_000; 160]);
    // Both neighbours are below the byte threshold even if this unit
    // takes up the whole budget. Only isolation can keep them out.
    fixture.context().execute(
        "UPDATE message_history_fts SET content='' WHERE session_id=?1 AND rowid NOT BETWEEN 65 AND 96",
        [SOURCE],
    ).unwrap();
    staged_move(&fixture, &req);
    let (older_unit, rewritten) = rewrite_unit(&fixture, 2, OLD_REKEY, 6);
    assert_eq!(rewritten, 6);
    let parked = fixture.bytes();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(trace_replay),
        )
        .unwrap()
    });
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    TRANSACTIONS.with_borrow_mut(Vec::clear);
    let expected = move_in(db, &store, &crate::pass::Settings::default().into(), &req).unwrap();
    assert!(!expected.source_advanced);
    let transactions = TRANSACTIONS.with_borrow_mut(std::mem::take);
    let fts_transactions = transactions
        .iter()
        .filter(|tx| tx.old + tx.sized != 0)
        .collect::<Vec<_>>();
    assert_eq!(
        fts_transactions,
        [
            &ReplayTransaction {
                old: 0,
                sized: 64,
                units: 2
            },
            &ReplayTransaction {
                old: 6,
                sized: 26,
                units: 1
            },
            &ReplayTransaction {
                old: 0,
                sized: 64,
                units: 2
            },
        ]
    );
    // CRASH_AFTER counts commits from zero. The trace comes from the same
    // connection and these commits occur before saving the destination view.
    let at = transactions.iter().position(|tx| tx.old != 0).unwrap();
    assert!(at > 0);
    for (after_commit, expected_next) in [(at - 1, older_unit), (at, older_unit + 1)] {
        let retry = Fixture::from_bytes(&parked);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(after_commit));
        let interrupted = retry.run(&req);
        assert_eq!(CRASH_AFTER.with_borrow_mut(Option::take), None);
        assert!(interrupted.unwrap_err().starts_with(MOVE_INCOMPLETE));
        assert_eq!(progress(&retry.context()).1["next"], expected_next);
        let moved = retry.run(&req).unwrap();
        assert!(!moved.source_advanced);
        same_finished_move((&retry, &moved), (&fixture, &expected));
    }
}
