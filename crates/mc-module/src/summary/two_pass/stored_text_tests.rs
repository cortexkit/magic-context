use serde_json::Value;

use super::*;
use crate::sql_work::SqlWork;

const NOW: i64 = 100 * 24 * 60 * 60 * 1000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Sent long enough ago for the walk.
const OLD: i64 = NOW - 20 * DAY_MS;

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
    (dir, db)
}

/// One send record of `session`'s publication of the same name.
struct Row<'a> {
    key: &'a str,
    stage: &'a str,
    state: &'a str,
    session: &'a str,
    sent_at: i64,
    request: &'a str,
}

impl Row<'_> {
    fn insert(&self, conn: &Connection) {
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
                 stage, session_id, harness, carrier, state, request_json, reply_json, started_at)
             VALUES (?1, 'project', ?2, (SELECT count(*) FROM memory_stage_attempts), ?3, ?2, 'pi',
                     'any', ?4, ?5, ?6, ?7)",
            params![
                self.key,
                self.session,
                self.stage,
                self.state,
                self.request,
                reply(),
                self.sent_at
            ],
        )
        .unwrap();
    }
}

fn reply() -> String {
    json!({"text": "secret", "assistantText": "secret", "messages": ["secret"],
           "lengthCapped": false, "usage": {"input": 7}})
    .to_string()
}

/// A first turn as the plugin stored it, with the chunk beside the prompt.
fn plugin_request() -> String {
    json!({"lane": "enabled", "chunkStart": 1, "chunkEnd": 9, "agentMemoryOwner": "agent",
           "items": [4], "prompt": "secret", "system": "secret", "formatInstruction": "secret",
           "chunk": {"text": "secret"}})
    .to_string()
}

fn texts(db: &ContextDb, key: &str) -> (Value, Value) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT request_json, reply_json FROM memory_stage_attempts WHERE stage_key = ?1",
            [key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map(|(request, reply)| {
            (
                serde_json::from_str(&request).unwrap(),
                serde_json::from_str(&reply).unwrap(),
            )
        })
        .unwrap()
    })
}

fn holds_text(db: &ContextDb, key: &str) -> bool {
    let (request, reply) = texts(db, key);
    let (request, reply) = (
        request.to_string().contains("secret"),
        reply.to_string().contains("secret"),
    );
    assert_eq!(request, reply, "{key}: one of the two was left");
    request
}

fn nobody_moved() -> Option<String> {
    Some("[]".to_owned())
}

#[test]
fn old_settled_rows_lose_their_texts_and_nothing_else() {
    let (_dir, db) = store();
    let request = plugin_request();
    let row = |key: &'static str, stage: &'static str, state: &'static str, sent_at: i64| Row {
        key,
        stage,
        state,
        session: "chat",
        sent_at,
        request: &request,
    };
    let settled = [
        "published",
        "superseded",
        "resolved",
        "revoked",
        "envelope_failed",
        "expired",
        "transport_failed",
        "released_at_restart",
        "released_on_pack_change",
    ];
    // A state of a later build is no reason to throw a prompt away.
    let open = ["dispatched", "reserved", "sending", "replied", "later"];
    db.with_connection(|conn| {
        for state in settled.into_iter().chain(open) {
            let stage = if state == "published" {
                "turn_one"
            } else {
                "turn_two"
            };
            row(state, stage, state, OLD).insert(conn);
        }
        Row {
            request: "not json",
            ..row("broken", "turn_two", "resolved", OLD)
        }
        .insert(conn);
        row(
            "recent failure",
            "turn_two",
            "envelope_failed",
            NOW - 13 * DAY_MS,
        )
        .insert(conn);
    });

    run(&db.path, &nobody_moved, NOW).unwrap();
    for state in settled {
        assert!(!holds_text(&db, state), "{state}");
    }
    assert_eq!(
        texts(&db, "published"),
        (
            json!({"lane": "enabled", "chunkStart": 1, "chunkEnd": 9,
                   "agentMemoryOwner": "agent", "items": [4]}),
            json!({"lengthCapped": false, "usage": {"input": 7}}),
        )
    );
    for state in open {
        assert!(holds_text(&db, state), "{state}");
    }
    assert!(holds_text(&db, "recent failure"));
    let broken: String = db.with_connection(|conn| {
        conn.query_row(
            "SELECT request_json FROM memory_stage_attempts WHERE stage_key = 'broken'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    assert_eq!(broken, "not json");

    // Two days later the failure has been readable long enough.
    run(&db.path, &nobody_moved, NOW + 2 * DAY_MS).unwrap();
    assert!(!holds_text(&db, "recent failure"));
}

#[test]
fn a_cleared_text_is_gone_from_the_file() {
    let (_dir, db) = store();
    // Longer than a page, so that clearing the row frees whole pages.
    let request = json!({"prompt": "only in this prompt ".repeat(1_000)}).to_string();
    let row = Row {
        key: "old",
        stage: "turn_two",
        state: "resolved",
        session: "chat",
        sent_at: OLD,
        request: &request,
    };
    db.with_connection(|conn| row.insert(conn));
    let in_file = || {
        db.with_connection(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            })
        })
        .unwrap();
        let file = std::fs::read(&db.path).unwrap();
        let text = b"only in this prompt";
        file.windows(text.len()).any(|bytes| bytes == text)
    };
    assert!(in_file());

    run(&db.path, &nobody_moved, NOW).unwrap();

    assert!(!holds_text(&db, "old"));
    assert!(!in_file());
}

#[test]
fn an_old_check_loses_its_prompt_and_keeps_its_verdicts() {
    let (_dir, db) = store();
    let verdicts = json!([{"id": "[42,1,1]", "verdict": "yes"}]);
    db.with_connection(|conn| {
        for (key, state) in [("resolved", "resolved"), ("given up", "in_flight")] {
            conn.execute(
                "INSERT INTO memory_check_attempts(check_key, decision_key, session_id, kind,
                     operand_ids_json, input_hash, request_profile_hash, request_json, reply_json, state, started_at)
                 VALUES (?1, '[]', 'chat', 'disproof', '[]', 'hash', 'hash', ?2, ?3, ?4, ?5)",
                params![
                    key,
                    json!({"kind": "disproof", "prompt": "secret", "input": "secret"}).to_string(),
                    json!({"verdicts": verdicts, "text": "secret"}).to_string(),
                    state,
                    OLD
                ],
            )
            .unwrap();
        }
    });
    run(&db.path, &nobody_moved, NOW).unwrap();
    let rows: Vec<(String, String)> = db.with_connection(|conn| {
        conn.prepare("SELECT request_json, reply_json FROM memory_check_attempts")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    });
    let left = (
        json!({"kind": "disproof"}).to_string(),
        json!({"verdicts": verdicts}).to_string(),
    );
    assert_eq!(rows, [left.clone(), left]);
}

/// First turns an older build sent with their prompt were still open when the
/// walk passed them. Giving one up later removes its texts.
#[test]
fn a_first_turn_given_up_after_the_walk_loses_its_texts() {
    use super::super::turn_one::{
        allocate, commit, supersede, Publication, Send, SendInput, Shape,
    };

    let (_dir, db) = store();
    let request = plugin_request();
    db.with_connection(|conn| {
        for (key, session) in [
            ("given up", "one"),
            ("sent again", "two"),
            ("published", "three"),
            ("sent before it", "three"),
        ] {
            Row {
                key,
                stage: "turn_one",
                state: "dispatched",
                session,
                sent_at: OLD,
                request: &request,
            }
            .insert(conn);
        }
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
             VALUES ('three', 'project', 'three')",
            [],
        )
        .unwrap();
    });
    run(&db.path, &nobody_moved, NOW).unwrap();
    let given_up = ["given up", "sent again", "sent before it"];
    for key in given_up {
        assert!(holds_text(&db, key), "{key} is still open");
    }

    db.with_connection(|conn| {
        assert!(supersede(conn, "given up").unwrap());
        let input = SendInput {
            project: "project",
            session: "two",
            harness: "pi",
            carrier: "any",
            chunk: (1, 9),
            model: json!({}),
            child: "child",
            shape: &Shape::default(),
        };
        allocate(conn, &input, NOW).unwrap();
        let publication = Publication {
            send: Send {
                publication_id: "three".into(),
                run_attempt: 2,
                stage_key: "published".into(),
                chunk: (1, 9),
            },
            project: "project".into(),
            session: "three".into(),
            blocks: Vec::new(),
            candidates: Vec::new(),
        };
        let tx = conn.transaction().unwrap();
        commit(&tx, &publication, &[], &[], NOW).unwrap();
        tx.commit().unwrap();
    });
    run(&db.path, &nobody_moved, NOW).unwrap();
    for key in given_up {
        assert!(!holds_text(&db, key), "{key}");
        assert_eq!(texts(&db, key).0["agentMemoryOwner"], "agent", "{key}");
    }
}

/// The next move of a chat compares these rows with what the last one left,
/// so a changed one would make the chat look changed on this computer.
#[test]
fn a_first_turn_a_move_still_compares_keeps_its_texts() {
    let (_dir, db) = store();
    let request = plugin_request();
    let reserved = format!("{MOVE_RESERVATION}cut");
    db.with_connection(|conn| {
        for (session, state, reserved) in [
            ("moved, waiting", "retryable", None),
            ("moved, decided", "applied", None),
            ("being moved", "in_flight", Some(&reserved)),
            ("at home", "retryable", None),
        ] {
            conn.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES (?1, 'project', ?1, (SELECT count(*) FROM memory_publications) + 1, 1)",
                [session],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
                 VALUES ('project', ?1, 0, 'NAMING', 'fact', ?2, ?3)",
                params![session, state, reserved],
            )
            .unwrap();
            Row {
                key: session,
                stage: "turn_one",
                state: "published",
                session,
                sent_at: OLD,
                request: &request,
            }
            .insert(conn);
        }
        Row {
            key: "its second turn",
            stage: "turn_two",
            state: "resolved",
            session: "moved, waiting",
            sent_at: OLD,
            request: &request,
        }
        .insert(conn);
    });

    let journal = Journal::in_memory();
    journal
        .change(|contents| {
            for session in ["moved, waiting", "moved, decided"] {
                contents.session_mut("runner", "pi", session).baseline = Some("digest".into());
            }
        })
        .unwrap();
    // The move under way began after the journal was read, so only its
    // reservation tells of it.
    run(&db.path, &|| moved_chats(&journal), NOW).unwrap();
    for (key, kept) in [
        ("moved, waiting", true),
        ("moved, decided", false),
        ("being moved", true),
        ("at home", false),
        ("its second turn", false),
    ] {
        assert_eq!(holds_text(&db, key), kept, "{key}");
    }
}

/// Nothing is cleared while the journal can't say which chats moved.
#[test]
fn an_unreadable_move_journal_stops_the_walk() {
    let (_dir, db) = store();
    let request = plugin_request();
    db.with_connection(|conn| {
        Row {
            key: "row",
            stage: "turn_one",
            state: "published",
            session: "chat",
            sent_at: OLD,
            request: &request,
        }
        .insert(conn)
    });
    run(&db.path, &|| None, NOW).unwrap();
    assert!(holds_text(&db, "row"));
}

fn many(conn: &Connection, count: usize, sent_at: i64, name: &str) {
    let request = json!({"items": [1], "prompt": "secret ".repeat(1_000)}).to_string();
    for at in 0..count {
        Row {
            key: &format!("{name} {at}"),
            stage: "turn_two",
            state: "resolved",
            session: "chat",
            sent_at,
            request: &request,
        }
        .insert(conn);
    }
}

fn bytes(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT sum(length(request_json)) FROM memory_stage_attempts WHERE stage = 'turn_two'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The second turn parses the request of every earlier one of the project for
/// each memory that waits for a score, so what it costs is their bytes.
#[test]
fn a_batch_is_bounded_and_the_next_goes_on_behind_it_until_nothing_is_left() {
    let mut conn = ContextDb::fresh_in_memory();
    many(&conn, 2 * SCAN_ROWS + 50, OLD, "old");
    let before = NOW - KEEP_FAILED_MS;
    let mut step = |hold| batch(&mut conn, &WALKS[0], "[]", before, hold).unwrap();
    let progress = |read, cleared, done| Progress {
        done,
        read,
        cleared,
    };
    // Past its time a batch ends after one row.
    assert_eq!(step(Duration::ZERO), progress(1, 1, false));
    assert_eq!(step(Duration::MAX), progress(SCAN_ROWS, SCAN_ROWS, false));
    assert_eq!(step(Duration::MAX), progress(SCAN_ROWS, SCAN_ROWS, false));
    assert_eq!(step(Duration::MAX), progress(49, 49, true));
    let rows = (2 * SCAN_ROWS + 50) as i64;
    assert_eq!(
        bytes(&conn),
        rows * json!({"items": [1]}).to_string().len() as i64
    );

    // From then on a look costs one row and writes nothing.
    many(&conn, 300, NOW, "new");
    let work = SqlWork::watch(&mut conn);
    let look = batch(&mut conn, &WALKS[0], "[]", before, Duration::MAX).unwrap();
    assert_eq!(look, progress(0, 0, true));
    let work = work.take();
    assert!(work.rows <= 3, "{work:?}");
    for write in ["INSERT", "UPDATE", "BEGIN"] {
        assert_eq!(work.running(write), 0, "{write}");
    }
}

/// A retired chat's rows are deleted, and SQLite gives the ids of the newest
/// ones away again.
#[test]
fn rows_that_got_the_ids_of_deleted_ones_are_cleared_too() {
    let (_dir, db) = store();
    db.with_connection(|conn| many(conn, 3, OLD, "old"));
    run(&db.path, &nobody_moved, NOW).unwrap();
    db.with_connection(|conn| {
        conn.execute("DELETE FROM memory_stage_attempts WHERE rowid > 1", [])
            .unwrap()
    });
    run(&db.path, &nobody_moved, NOW).unwrap();
    db.with_connection(|conn| many(conn, 2, OLD, "new"));
    run(&db.path, &nobody_moved, NOW).unwrap();
    for key in ["new 0", "new 1"] {
        assert_eq!(texts(&db, key).0, json!({"items": [1]}), "{key}");
    }
}

/// A restored chat may be opened between the walk's look at a page and its
/// write. The walk then starts again instead of saving a position behind rows
/// that it must look at once more.
#[test]
fn a_position_taken_back_during_the_scan_is_not_moved_on() {
    thread_local! {
        static OPENING: std::cell::RefCell<Option<Connection>> = const { std::cell::RefCell::new(None) };
    }
    let (dir, db) = store();
    db.with_connection(|conn| many(conn, 3, OLD, "read"));
    let path = dir.path().join("mc.db");
    let open = || crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let (mut conn, opening) = (open(), open());
    let before = NOW - DAY_MS;
    let mut step = || batch(&mut conn, &WALKS[0], "[]", before, Duration::MAX).unwrap();
    assert!(step().done);
    db.with_connection(|conn| many(conn, 1, OLD, "later"));

    // The walk has read its page when it finds the store locked.
    opening.execute_batch("BEGIN IMMEDIATE").unwrap();
    revisit_restored_chats(&opening).unwrap();
    OPENING.set(Some(opening));
    conn.busy_handler(Some(|_| {
        let opening = OPENING.take().expect("the store is locked once");
        opening.execute_batch("COMMIT").is_ok()
    }))
    .unwrap();
    let mut step = || batch(&mut conn, &WALKS[0], "[]", before, Duration::MAX).unwrap();
    let interrupted = step();
    assert!(OPENING.take().is_none(), "the scan came before the write");
    assert_eq!((interrupted.read, interrupted.done), (0, false));
    assert_eq!(step().read, 4, "it starts at the first row again");
}
