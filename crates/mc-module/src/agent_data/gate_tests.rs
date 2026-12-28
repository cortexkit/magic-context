use super::*;
use crate::agent_data::journal::Released;
use rusqlite::{params, Connection};

fn chat(n: u8) -> SessionRef {
    SessionRef::new("runner", "mock", format!("chat:{n}"))
}

fn key(chat: &SessionRef) -> String {
    fence_key(&chat.harness, &chat.session)
}

fn fence(from: &SessionRef, to: &SessionRef) -> Value {
    json!({
        "state": "moved", "runner": to.runner, "harness": to.harness, "session": to.session,
        "source_harness": from.harness, "source_session": from.session,
    })
}

fn fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .unwrap();
    crate::retire::metadata::test_guard::install(&conn);
    conn
}

fn saved(conn: &Connection, at: &SessionRef, from: &SessionRef, to: &SessionRef) {
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
        params![key(at), fence(from, to).to_string()],
    )
    .unwrap();
}

#[test]
fn local_move_chain_answers_with_the_last_chat() {
    let db = fixture();
    let (a, b, mut c) = (chat(0), chat(1), chat(2));
    c.runner = "other-runner".into();
    c.harness = "claude-code".into();
    saved(&db, &a, &a, &b);
    saved(&db, &b, &b, &c);
    saved(&db, &c, &b, &c);
    let gate = Gate::default();
    gate.load_local_moves(&db).unwrap();

    for mut source in [a, b] {
        source.runner = "not-in-the-record".into();
        let refusal = gate.check(&source).unwrap_err();
        assert_eq!(refusal.code, SESSION_MOVED);
        assert_eq!(refusal.detail, Some(json!({"moved_to": c})));
        assert_eq!(
            refusal,
            gate.check_any_runner(&source.harness, &source.session)
                .unwrap_err()
        );
    }
    assert!(gate.check(&c).is_ok());
    assert_eq!(gate.held_sessions().unwrap().len(), 2);
}

#[test]
fn a_retired_local_destination_is_not_reported_as_a_broken_chain() {
    let db = fixture();
    let (source, destination) = (chat(0), chat(1));
    // The destination's fence is gone after the retire, but the outgoing
    // fence at the old name is still present on restart.
    saved(&db, &source, &source, &destination);
    let gate = Gate::default();
    gate.load_local_moves(&db).unwrap();
    gate.hold_retired(&destination.session, Retired::Deleted);
    let (_, logs) = crate::test_log::logged(|| {
        for _ in 0..2 {
            let refusal = gate.check(&source).unwrap_err();
            assert_eq!(refusal.code, SESSION_MOVED);
            assert_eq!(refusal.detail, Some(json!({})));
        }
    });
    assert_eq!(
        logs.matches("the chat this name moved to has been deleted")
            .count(),
        1,
        "{logs}"
    );
    assert!(!logs.contains("local move chain is broken"), "{logs}");
}

#[test]
fn local_move_chain_limit_and_broken_pair_still_refuse() {
    for (hops, terminal) in [(16, true), (17, true), (1, false)] {
        let mut db = fixture();
        for n in 0..hops {
            saved(&db, &chat(n), &chat(n), &chat(n + 1));
        }
        if terminal {
            saved(&db, &chat(hops), &chat(hops - 1), &chat(hops));
        } else {
            db.execute(
                "INSERT INTO schema_migrations_meta VALUES (?1, '[not json')",
                [key(&chat(hops))],
            )
            .unwrap();
        }
        // A corrupt destination does not erase the valid outgoing record,
        // whether it was seen at startup or with one snapshot at Setup.
        for startup in [true, false] {
            let gate = Gate::default();
            if startup {
                gate.load_local_moves(&db).unwrap();
            } else {
                gate.learn_setup_moves(SetupMoves::read(&mut db, &chat(0)).unwrap());
            }
            let expected = if hops == 16 {
                json!({"moved_to": chat(hops)})
            } else {
                json!({})
            };
            let (_, logs) = crate::test_log::logged(|| {
                for _ in 0..2 {
                    let refusal = gate.check(&chat(0)).unwrap_err();
                    assert_eq!(refusal.code, SESSION_MOVED);
                    assert_eq!(refusal.detail, Some(expected.clone()));
                }
            });
            assert_eq!(
                logs.matches("local move chain is broken").count(),
                usize::from(hops != 16)
            );
        }
    }
}

#[test]
fn local_move_setup_unmoved_and_incoming_use_one_keyed_lookup() {
    let at = chat(0);
    let mut other_runner = at.clone();
    other_runner.runner = "new-runner".into();
    for record in [
        None,
        Some(fence(&chat(1), &at)),
        Some(fence(&at, &other_runner)),
    ] {
        let mut reads = Vec::new();
        let moves = SetupMoves::lookup_for_test(&at, |key| {
            reads.push(key.to_owned());
            Ok(record.clone())
        })
        .unwrap();
        assert_eq!(reads, [key(&at)]);
        let gate = Gate::default();
        gate.learn_setup_moves(moves);
        assert!(gate.check(&at).is_ok());
        assert_eq!(
            gate.any.load(Ordering::Acquire),
            record == Some(fence(&chat(1), &at))
        );
    }
}

#[test]
fn moving_records_hold_both_names_at_startup_and_setup() {
    let mut db = fixture();
    let (a, b) = (chat(0), chat(1));
    let mut moving = fence(&a, &b);
    moving["state"] = "moving".into();
    for session in [&a, &b] {
        db.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1,?2)",
            params![key(session), moving.to_string()],
        )
        .unwrap();
    }
    let gate = Gate::default();
    gate.load_local_moves(&db).unwrap();
    let at_setup = Gate::default();
    at_setup.learn_setup_moves(SetupMoves::read(&mut db, &b).unwrap());
    for gate in [&gate, &at_setup] {
        for session in [&a, &b] {
            let hold = gate.check(session).unwrap_err();
            assert_eq!(hold.code, SESSION_MOVING);
        }
    }
    for session in [&a, &b] {
        db.execute(
            "UPDATE schema_migrations_meta SET value=?2 WHERE key=?1",
            params![key(session), fence(&a, &b).to_string()],
        )
        .unwrap();
    }
    at_setup.learn_setup_moves(SetupMoves::read(&mut db, &b).unwrap());
    assert!(at_setup.check(&b).is_ok());
    assert_eq!(at_setup.check(&a).unwrap_err().code, SESSION_MOVED);
}

#[test]
fn skipped_earlier_name_is_held_by_the_destinations_setup() {
    let mut db = fixture();
    let (a, b, c) = (chat(0), chat(1), chat(2));
    let gate = Gate::default();
    assert!(gate.check(&a).is_ok());
    let mut current = fence(&b, &c);
    current["previous_move"] = fence(&a, &b);
    db.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1,?2)",
        params![key(&c), current.to_string()],
    )
    .unwrap();
    gate.learn_setup_moves(SetupMoves::read(&mut db, &c).unwrap());
    assert!(gate.check(&c).is_ok());
    for previous in [a, b] {
        assert_eq!(
            gate.check(&previous).unwrap_err().detail,
            Some(json!({"moved_to":c}))
        );
    }
}

#[test]
fn local_move_reads_use_the_metadata_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let (a, b) = (chat(0), chat(1));
    db.with_connection(|conn| {
        saved(conn, &a, &a, &b);
        saved(conn, &b, &a, &b);
        let plan = |sql: &str, values: &[&str]| {
            let plan: String = conn
                .query_row(
                    &format!("EXPLAIN QUERY PLAN {sql}"),
                    rusqlite::params_from_iter(values),
                    |row| row.get(3),
                )
                .unwrap();
            assert!(
                plan.contains("SEARCH schema_migrations_meta USING INDEX"),
                "{plan}"
            );
            plan
        };
        eprintln!(
            "startup fence plan: {}",
            plan(LOCAL_FENCE_RANGE, &[FENCE_PREFIX, &end_of_fence_range()])
        );
        eprintln!(
            "Setup fence plan: {}",
            plan(
                "SELECT value FROM schema_migrations_meta WHERE key=?1",
                &[&key(&b)]
            )
        );
    });
    let gate = Gate::default();
    let started = std::time::Instant::now();
    db.with_connection(|conn| gate.load_local_moves(conn))
        .unwrap();
    eprintln!(
        "Startup fence scan (2 rows, including connection lock): {:?}",
        started.elapsed()
    );
    for (label, at) in [("unmoved", chat(2)), ("incoming", b), ("outgoing", a)] {
        let started = std::time::Instant::now();
        let moves = db
            .with_connection(|conn| SetupMoves::read(conn, &at))
            .unwrap();
        eprintln!(
            "{label} Setup fence read (including connection lock): {:?}",
            started.elapsed()
        );
        assert_eq!(
            moves.into_records().len(),
            match label {
                "unmoved" => 0,
                "incoming" => 1,
                _ => 2,
            }
        );
    }
}

#[test]
fn local_move_fast_path_does_not_read_the_index_without_holds() {
    let gate = Gate::default();
    gate.load_local_moves(&fixture()).unwrap();
    // Poison the lock so a single accidental access fails the test instead
    // of deadlocking on an intentionally held write guard.
    assert!(std::panic::catch_unwind(|| {
        let _index = gate.index.write().unwrap();
        panic!("poison the unused index");
    })
    .is_err());
    let at = chat(0);
    assert_eq!(gate.check(&at), Ok(()));
    assert_eq!(gate.check_any_runner(&at.harness, &at.session), Ok(()));
    assert_eq!(gate.held_sessions(), Some(Vec::new()));
}

#[test]
fn journal_release_wins_over_local_move_in_both_checks() {
    let (a, b) = (chat(0), chat(1));
    let gate = Gate::default();
    let mut journal = Contents::default();
    journal
        .session_mut(&a.runner, &a.harness, &a.session)
        .released = Some(Released {
        cut: "cut-1".into(),
        holder: "author".into(),
        holder_box: Some("other-box".into()),
        archive: None,
    });
    gate.tell(gate.rebuild(&journal));
    let before = gate.check(&a).unwrap_err();
    let db = fixture();
    saved(&db, &a, &a, &b);
    saved(&db, &b, &a, &b);
    gate.load_local_moves(&db).unwrap();
    // Rebuilding and recovering the journal must preserve local holds.
    gate.refuse_all("temporarily unreadable".into());
    assert_eq!(gate.check(&a).unwrap_err().code, SESSION_MOVING);
    gate.tell(gate.rebuild(&journal));
    assert_eq!(before.detail, Some(json!({"holder": "other-box"})));
    assert_eq!(gate.check(&a).unwrap_err(), before);
    assert_eq!(
        gate.check_any_runner(&a.harness, &a.session).unwrap_err(),
        before
    );
    gate.tell(gate.rebuild(&Contents::default()));
    assert_eq!(
        gate.check(&a).unwrap_err().detail,
        Some(json!({"moved_to": b}))
    );
}

/// No live follower receives `GateChange::All` today (see
/// `GateChange::concerns`). These pin the two places it matters the day one
/// does: a rebuild after an unreadable journal tells `All`, and `All`
/// concerns every chat, so the follower reads its chat again.
#[test]
fn a_rebuild_after_an_unreadable_journal_tells_every_chat_changed() {
    let gate = Gate::default();
    let mut changes = gate.subscribe_changes();
    gate.refuse_all("unreadable".into());
    assert_eq!(changes.try_recv().unwrap(), GateChange::All);
    gate.tell(gate.rebuild(&Contents::default()));
    let change = changes.try_recv().unwrap();
    assert_eq!(change, GateChange::All);
    assert!(change.concerns("any-harness", "any-chat"));
}
