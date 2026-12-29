//! Clearing copies of a retired session's facts and excerpts from other
//! sessions' second-turn records.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::fixture_tests::everything;
use super::fixture_tests::{seed_session, store, GONE, HARNESS, OTHER, PROJECT};
use crate::retire::delete::{delete_session, interrupt};
use crate::retire::scrub::after_close;

const BACKLOG: &str = "Backlog marker: local change notes go under Planning.";

async fn payer_rest_with_backlog() -> (
    tempfile::TempDir,
    crate::context_db::ContextDb,
    crate::summary::two_pass::turn_two::Job,
) {
    use crate::summary::run::never_ran_tests::{active, Client};
    use crate::summary::two_pass::turn_two::{run, test_support::store_with_candidates, Outcome};
    use cortexkit_role_llm_runner::run::{RunError, RunResult};
    let (dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute_batch("UPDATE memory_publications SET commit_order = 2;
            INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
              VALUES ('earlier','project','ses_retired',1,1);
            INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
              VALUES ('first','project','earlier',1,'turn_one','ses_retired','pi','ck-mc:runner','published','{}',1);
            INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
              SELECT 'kept-first',project_path,publication_id,1,'turn_one',source_session_id,'pi','ck-mc:runner','published','{}',2
              FROM memory_publications WHERE publication_id <> 'earlier';").unwrap();
        conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
                      VALUES ('project','earlier',0,'CONSTRAINTS',?1)", [BACKLOG]).unwrap();
    });
    let ended = RunResult::new("run", "error").with_error(RunError::new(
        "permanent",
        "the parent scope ended",
        crate::summary::payer::ENDED,
    ));
    let client = Client::new(vec![active()], vec![ended]);
    assert_eq!(run(&client, &db, &job).await, Outcome::InFlight);
    db.with_connection(|conn| {
        let held: i64 = conn.query_row(
            "SELECT count(*) FROM memory_stage_attempts WHERE state='sending'
             AND json_extract(request_json, '$.payerRest')=1 AND instr(json_extract(request_json, '$.prompt'), ?1)>0",
             [BACKLOG], |r| r.get(0),
        ).unwrap();
        assert_eq!(held, 1);
    });
    (dir, db, job)
}

fn assert_rest_closed(conn: &Connection) {
    let state: (String, Option<String>, String) = conn.query_row(
        "SELECT state, json_extract(request_json,'$.prompt'), json_extract(request_json,'$.transportSendId')
         FROM memory_stage_attempts WHERE stage='turn_two'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).unwrap();
    assert_eq!((state.0.as_str(), state.1), ("released_at_restart", None));
    assert!(!state.2.is_empty());
    let kept: String = conn
        .query_row(
            "SELECT state FROM memory_stage_attempts WHERE stage_key='kept-first'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "published");
    let survivors: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_pending_facts WHERE publication_id <> 'earlier'
         AND state='retryable' AND reserved_stage_key IS NULL AND fact_attempts=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(survivors, 2);
}

#[tokio::test]
async fn deleting_a_chat_closes_a_foreign_rest_and_can_resume_after_hand_back() {
    let (_dir, db, job) = payer_rest_with_backlog().await;
    let gone_fact = db.with_connection(|conn| {
        conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES (?1,'retired','deleting',1)", [GONE]).unwrap();
        // Force a failure at the pending-fact write, after the hand-back.
        conn.execute_batch("CREATE TEMP TRIGGER stop_delete BEFORE DELETE ON memory_pending_facts
                            BEGIN SELECT RAISE(ABORT, 'cut after hand-back'); END;").unwrap();
        let error = delete_session(conn, everything(HARNESS, GONE)).unwrap_err();
        assert!(error.contains("cut after hand-back"), "{error}");
        assert_rest_closed(conn);
        let fact: i64 = conn.query_row("SELECT id FROM memory_pending_facts WHERE content=?1", [BACKLOG], |r| r.get(0)).unwrap();
        conn.execute_batch("DROP TRIGGER stop_delete;").unwrap();
        fact
    });
    assert!(crate::summary::two_pass::turn_two::turn_facts(&db, &job)
        .unwrap()
        .iter()
        .all(|fact| fact.id != gone_fact));
    db.with_connection(|conn| {
        delete_session(conn, everything(HARNESS, GONE)).unwrap();
        assert_rest_closed(conn);
        let fact: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_pending_facts WHERE content=?1",
                [BACKLOG],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fact, 0);
    });
}

#[cfg(feature = "agent-data")]
#[tokio::test]
async fn moving_a_chat_releases_the_foreign_rest_and_takes_its_fact() {
    use crate::agent_data::{busy, source};
    use cortexkit_role_compaction::read::SessionRef;
    let (_dir, db, _) = payer_rest_with_backlog().await;
    db.with_connection(|conn| {
        assert_eq!(busy::held_fact_on(conn, HARNESS, GONE).unwrap(), None);
        let key = "agent-data:cut";
        let session = SessionRef::new("runner", HARNESS, GONE);
        assert_eq!(source::reserve(conn, &session, key).unwrap().unwrap(), 1);
        assert_rest_closed(conn);
        let fact: (String, i64, Option<String>) = conn.query_row(
            "SELECT state, fact_attempts, reserved_stage_key FROM memory_pending_facts WHERE content=?1", [BACKLOG],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).unwrap();
        assert_eq!(fact, ("in_flight".into(), 0, Some(key.into())));
    });
}

#[tokio::test]
async fn deleting_finds_a_rest_that_parked_after_the_hand_back() {
    let (_dir, db, _) = payer_rest_with_backlog().await;
    db.with_connection(|conn| {
        conn.execute("UPDATE memory_stage_attempts SET request_json=json_remove(request_json, '$.payerRest') WHERE stage='turn_two'", []).unwrap();
        conn.execute_batch("CREATE TEMP TRIGGER late_rest BEFORE DELETE ON memory_pending_facts
                            BEGIN UPDATE memory_stage_attempts SET request_json=json_set(request_json, '$.payerRest', json('true'))
                                  WHERE stage='turn_two'; END;").unwrap();
        delete_session(conn, everything(HARNESS, GONE)).unwrap();
        assert_rest_closed(conn);
    });
}

#[test]
fn deleting_closes_a_rest_that_only_carried_an_excerpt() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    stage(&conn, "excerpt", "sending", &[], &[item(&conn, GONE)]);
    conn.execute("UPDATE memory_stage_attempts SET carrier='ck-mc:runner',
                  request_json=json_set(request_json, '$.payerRest', json('true')) WHERE stage_key='excerpt'", []).unwrap();
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert!(raw(&conn, "excerpt").ends_with("released_at_restart"));
    assert_eq!(stage_row(&conn, "excerpt").0["prompt"], Value::Null);
}

fn fact(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT MIN(id) FROM memory_pending_facts WHERE publication_id = 'pub-' || ?1",
        [session],
        |row| row.get(0),
    )
    .unwrap()
}

fn item(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT enqueue_sequence FROM memory_classification_items WHERE source_session_id = ?1",
        [session],
        |row| row.get(0),
    )
    .unwrap()
}

/// A second-turn stage carried by the other session, holding `facts` and
/// `items`, in `state`.
fn stage(conn: &Connection, key: &str, state: &str, facts: &[i64], items: &[i64]) {
    let attempts: serde_json::Map<String, Value> = facts
        .iter()
        .map(|fact| (fact.to_string(), json!(0)))
        .collect();
    let request = json!({
        "model": {"id": "m"},
        "factAttempts": attempts,
        "items": items,
        "lexicalOnly": false,
        "prompt": "facts and excerpts as sent",
        "memoryPack": "swe",
    });
    conn.execute(
        "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt, stage,
             session_id, harness, carrier, state, request_json, reply_json, started_at)
         VALUES (?1, ?2, ?3,
                 (SELECT COALESCE(MAX(run_attempt), 0) + 1 FROM memory_stage_attempts WHERE publication_id = ?3),
                 'turn_two', ?4, ?5, 'ck-mc', ?6, ?7, ?8, 5)",
        params![
            key,
            PROJECT,
            format!("pub-{OTHER}"),
            OTHER,
            HARNESS,
            state,
            request.to_string(),
            json!({"text": "the model's reply", "lengthCapped": false}).to_string()
        ],
    )
    .unwrap();
}

fn stage_row(conn: &Connection, key: &str) -> (Value, Value) {
    let (request, reply): (String, String) = conn
        .query_row(
            "SELECT request_json, reply_json FROM memory_stage_attempts WHERE stage_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (
        serde_json::from_str(&request).unwrap(),
        serde_json::from_str(&reply).unwrap(),
    )
}

fn raw(conn: &Connection, key: &str) -> String {
    conn.query_row(
        "SELECT request_json || reply_json || state FROM memory_stage_attempts WHERE stage_key = ?1",
        [key],
        |row| row.get(0),
    )
    .unwrap()
}

fn seeded(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    assert!(seed_session(&conn, OTHER, HARNESS, 2).is_empty());
    conn
}

/// Close a stage the way the second turn's closing paths do: change its
/// state and clear it in the same transaction.
fn close(conn: &mut Connection, key: &str, state: &str) -> bool {
    let tx = conn.transaction().unwrap();
    tx.execute(
        "UPDATE memory_stage_attempts SET state = ?2 WHERE stage_key = ?1",
        params![key, state],
    )
    .unwrap();
    let scrubbed = after_close(&tx, key).unwrap();
    tx.commit().unwrap();
    scrubbed
}

#[test]
fn a_closed_stage_that_carried_the_sessions_fact_loses_only_its_texts() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let (gone_fact, other_fact) = (fact(&conn, GONE), fact(&conn, OTHER));
    stage(&conn, "mixed", "resolved", &[gone_fact, other_fact], &[]);
    stage(
        &conn,
        "items",
        "revoked",
        &[other_fact],
        &[item(&conn, GONE)],
    );
    stage(
        &conn,
        "clean",
        "resolved",
        &[other_fact],
        &[item(&conn, OTHER)],
    );
    let (request_before, _) = stage_row(&conn, "mixed");
    let clean_before = raw(&conn, "clean");

    let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(removed.scrubbed, 2);

    for key in ["mixed", "items"] {
        let (request, reply) = stage_row(&conn, key);
        assert_eq!(request["prompt"], Value::Null, "{key}");
        assert_eq!(reply["text"], Value::Null, "{key}");
        assert_eq!(reply["lengthCapped"], false, "{key}");
    }
    let (request, _) = stage_row(&conn, "mixed");
    for member in [
        "model",
        "factAttempts",
        "items",
        "lexicalOnly",
        "memoryPack",
    ] {
        assert_eq!(request[member], request_before[member], "{member}");
    }
    assert_eq!(raw(&conn, "clean"), clean_before);
    // The saved ids are gone with the copies.
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'retire_scrub:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);

    // Running again changes nothing.
    let mixed = raw(&conn, "mixed");
    let again = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!((again.rows, again.scrubbed), (0, 0));
    assert_eq!(raw(&conn, "mixed"), mixed);
}

#[test]
fn an_open_stage_is_left_at_delete_and_cleared_when_it_closes() {
    for state in ["reserved", "sending", "replied"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let gone_fact = fact(&conn, GONE);
        stage(&conn, "open", state, &[gone_fact], &[]);
        let before = raw(&conn, "open");
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        assert_eq!(raw(&conn, "open"), before, "{state}");
        assert!(close(&mut conn, "open", "revoked"), "{state}");
        let (request, reply) = stage_row(&conn, "open");
        assert_eq!(request["prompt"], Value::Null);
        assert_eq!(reply["text"], Value::Null);
    }
}

/// An open stage that held only the session's classification item is
/// cleared when it closes normally.
#[test]
fn an_open_stage_with_only_the_sessions_item_is_cleared_when_it_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let other_fact = fact(&conn, OTHER);
    stage(
        &conn,
        "open",
        "replied",
        &[other_fact],
        &[item(&conn, GONE)],
    );
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert!(close(&mut conn, "open", "resolved"));
    assert_eq!(stage_row(&conn, "open").0["prompt"], Value::Null);
}

/// A stage that closes while the delete runs, before the session's facts
/// are deleted, finds nothing missing when it closes; the pass after the
/// facts are deleted still finds it by the saved ids.
#[test]
fn a_stage_that_closes_before_the_facts_go_is_cleared_by_the_pass_after() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let gone_fact = fact(&conn, GONE);
    stage(&conn, "late", "replied", &[gone_fact], &[]);
    // Cut the delete off after its first batch: the ids are saved and the
    // fact links are gone, but the facts themselves are still there.
    interrupt::after(1);
    assert_eq!(
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap_err(),
        "interrupted"
    );
    let facts_left: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_pending_facts WHERE id = ?1",
            [gone_fact],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(facts_left, 1);
    // The stage closes now and finds its fact still there.
    assert!(!close(&mut conn, "late", "resolved"));
    assert!(stage_row(&conn, "late").0["prompt"].is_string());
    // The delete runs again, from the top, and clears it.
    let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(removed.scrubbed, 1);
    assert_eq!(stage_row(&conn, "late").0["prompt"], Value::Null);
}

#[test]
fn a_closed_check_about_the_sessions_fact_loses_its_prompt_and_keeps_its_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let (gone_fact, other_fact) = (fact(&conn, GONE), fact(&conn, OTHER));
    for (key, fact, state) in [
        ("about-gone", gone_fact, "resolved"),
        ("about-other", other_fact, "resolved"),
        ("in-flight", gone_fact, "in_flight"),
    ] {
        conn.execute(
            "INSERT INTO memory_check_attempts (check_key, decision_key, session_id, harness, kind,
                 operand_ids_json, input_hash, request_profile_hash, request_json, reply_json, state, started_at)
             VALUES (?1, ?2, ?3, ?4, 'merge', '[]', 'h', 'p', ?5, '{\"verdict\":\"yes\"}', ?6, 1)",
            params![
                key,
                json!([PROJECT, fact, 0, 0, [], "stage"]).to_string(),
                OTHER,
                HARNESS,
                json!({"kind": "merge", "prompt": "the fact's text"}).to_string(),
                state
            ],
        )
        .unwrap();
    }
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let rows: Vec<(String, String, String)> = conn
        .prepare("SELECT check_key, request_json, reply_json FROM memory_check_attempts
          WHERE session_id = ?1 AND check_key IN ('about-gone', 'about-other', 'in-flight') ORDER BY 1")
        .unwrap()
        .query_map([OTHER], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let prompt = |row: &(String, String, String)| {
        serde_json::from_str::<Value>(&row.1).unwrap()["prompt"].clone()
    };
    assert_eq!(rows[0].0, "about-gone");
    assert_eq!(prompt(&rows[0]), Value::Null);
    assert_eq!(rows[0].2, "{\"verdict\":\"yes\"}");
    assert_eq!(rows[1].0, "about-other");
    assert_eq!(prompt(&rows[1]), "the fact's text");
    assert_eq!(rows[2].0, "in-flight");
    assert_eq!(prompt(&rows[2]), "the fact's text");
}

/// A reply an earlier module process saved, which nobody has taken up, does
/// not outlive a chat it belongs to or whose fact it holds: the other chat's
/// fact waits for a second turn again and no attempt is spent.
#[test]
fn a_delete_gives_up_the_saved_replies_nobody_took_up() {
    for owner in [GONE, OTHER] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let (gone_fact, other_fact) = (fact(&conn, GONE), fact(&conn, OTHER));
        // The deleted chat's own reply holds only the other chat's fact.
        let held = if owner == GONE {
            vec![other_fact]
        } else {
            vec![gone_fact, other_fact]
        };
        stage(&conn, "saved", "replied", &held, &[]);
        conn.execute(
            "UPDATE memory_stage_attempts SET session_id = ?1, carrier = 'ck-mc:runner' WHERE stage_key = 'saved'",
            [owner],
        )
        .unwrap();
        for fact in held {
            conn.execute(
                "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = 'saved' WHERE id = ?1",
                [fact],
            )
            .unwrap();
        }
        let of_other = |conn: &Connection| -> (String, i64, Option<String>) {
            conn.query_row(
                "SELECT state, fact_attempts, reserved_stage_key FROM memory_pending_facts WHERE id = ?1",
                [other_fact],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        let attempts = of_other(&conn).1;

        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();

        assert_eq!(
            of_other(&conn),
            ("retryable".into(), attempts, None),
            "{owner}"
        );
        let stages: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_stage_attempts WHERE stage_key = 'saved'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stages, i64::from(owner == OTHER), "{owner}");
        if owner == OTHER {
            assert!(raw(&conn, "saved").ends_with("released_at_restart"));
            let (request, reply) = stage_row(&conn, "saved");
            assert_eq!(request["prompt"], Value::Null, "the chat's text stays");
            assert_eq!(reply["text"], Value::Null, "the chat's text stays");
        }
    }
}

/// Another chat's fact held by a second turn of the deleted chat that this
/// process still works on: the stage goes with the chat, the fact is free.
#[test]
fn a_delete_hands_back_the_facts_its_open_second_turns_held() {
    for state in ["reserved", "sending", "replied"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let other_fact = fact(&conn, OTHER);
        stage(&conn, "open", state, &[other_fact], &[]);
        conn.execute(
            "UPDATE memory_stage_attempts SET session_id = ?1 WHERE stage_key = 'open'",
            [GONE],
        )
        .unwrap();
        conn.execute(
            "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = 'open' WHERE id = ?1",
            [other_fact],
        )
        .unwrap();
        let of_other = |conn: &Connection| -> (String, i64, Option<String>) {
            conn.query_row(
                "SELECT state, fact_attempts, reserved_stage_key FROM memory_pending_facts WHERE id = ?1",
                [other_fact],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        let attempts = of_other(&conn).1;
        // The other chat's own running turn keeps the fact it works on.
        conn.execute(
            "INSERT INTO memory_pending_facts (project_path, publication_id, fact_index, category,
                 content, state, reserved_stage_key)
             SELECT project_path, publication_id, 99, category, content, 'in_flight', 'own'
             FROM memory_pending_facts WHERE id = ?1",
            [other_fact],
        )
        .unwrap();
        let own_fact = conn.last_insert_rowid();
        stage(&conn, "own", state, &[own_fact], &[]);

        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();

        let own: (String, Option<String>) = conn
            .query_row(
                "SELECT state, reserved_stage_key FROM memory_pending_facts WHERE id = ?1",
                [own_fact],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(own, ("in_flight".into(), Some("own".into())), "{state}");

        assert_eq!(
            of_other(&conn),
            ("retryable".into(), attempts, None),
            "{state}"
        );
        let stages: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_stage_attempts WHERE stage_key = 'open'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stages, 0, "{state}");
    }
}

/// Another chat's saved reply can carry the deleted chat's text and hold none
/// of its facts: an excerpt to classify, or a fact that was settled long ago.
#[test]
fn a_delete_gives_up_a_saved_reply_that_only_carried_the_chats_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let (gone_fact, gone_item) = (fact(&conn, GONE), item(&conn, GONE));
    let (other_fact, other_item) = (fact(&conn, OTHER), item(&conn, OTHER));
    stage(&conn, "excerpt", "replied", &[], &[gone_item, other_item]);
    stage(&conn, "settled", "replied", &[gone_fact, other_fact], &[]);
    stage(&conn, "unrelated", "replied", &[other_fact], &[other_item]);
    conn.execute(
        "UPDATE memory_stage_attempts SET carrier = 'ck-mc:runner'",
        [],
    )
    .unwrap();

    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();

    for (key, kept) in [("excerpt", false), ("settled", false), ("unrelated", true)] {
        let (request, reply) = stage_row(&conn, key);
        assert_eq!(request["prompt"] != Value::Null, kept, "{key}");
        assert_eq!(reply["text"] != Value::Null, kept, "{key}");
        assert_eq!(raw(&conn, key).ends_with("replied"), kept, "{key}");
    }
}

/// A stage of another session that holds a fact of the retired session and
/// one of its own, open when the delete runs: the delete completes, and when
/// the stage's reply is checked before being consumed it is revoked without
/// charging an attempt, its own fact is retryable again, nothing of the
/// retired session comes back, and its texts are cleared.
#[test]
fn the_seconds_turns_revoke_after_a_retire_is_uncharged_and_recreates_nothing() {
    for state in ["reserved", "sending", "replied"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let (gone_fact, other_fact) = (fact(&conn, GONE), fact(&conn, OTHER));
        stage(&conn, "open", state, &[gone_fact, other_fact], &[]);
        for fact in [gone_fact, other_fact] {
            conn.execute(
                "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = 'open' WHERE id = ?1",
                [fact],
            )
            .unwrap();
        }
        let attempts_before: i64 = conn
            .query_row(
                "SELECT fact_attempts FROM memory_pending_facts WHERE id = ?1",
                [other_fact],
                |row| row.get(0),
            )
            .unwrap();
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();

        assert!(
            crate::summary::two_pass::turn_two::consume_check_for_tests(&mut conn, "open").unwrap(),
            "{state}"
        );
        let (fact_state, attempts): (String, i64) = conn
            .query_row(
                "SELECT state, fact_attempts FROM memory_pending_facts WHERE id = ?1",
                [other_fact],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (fact_state.as_str(), attempts),
            ("retryable", attempts_before),
            "{state}"
        );
        for (table, column) in [
            ("memory_publications", "source_session_id"),
            ("memory_fact_blocks", "source_session_id"),
        ] {
            let left: i64 = conn
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE {column} = ?1"),
                    [GONE],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(left, 0, "{state}: {table}");
        }
        let gone_facts: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_pending_facts WHERE publication_id = 'pub-' || ?1",
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gone_facts, 0, "{state}");
        let (request, reply) = stage_row(&conn, "open");
        assert_eq!(request["prompt"], Value::Null, "{state}");
        assert_eq!(reply["text"], Value::Null, "{state}");
    }
}

fn check_row(conn: &Connection, key: &str, fact: i64, state: &str, reply: &str) {
    conn.execute(
        "INSERT INTO memory_check_attempts (check_key, decision_key, session_id, harness, kind,
             operand_ids_json, input_hash, request_profile_hash, request_json, reply_json, state, started_at)
         VALUES (?1, ?2, ?3, ?4, 'merge', '[]', 'h', 'p', ?5, ?6, ?7, 1)",
        params![
            key,
            json!([PROJECT, fact, 0, 0, [], "stage"]).to_string(),
            OTHER,
            HARNESS,
            json!({"kind": "merge", "prompt": "secret retired chat text"}).to_string(),
            reply,
            state
        ],
    )
    .unwrap();
}

/// The reviewer's closed-check reply: a verdict's free-text reason quoted
/// the retired chat. A closed check keeps only what the decision reads.
#[test]
fn a_closed_check_loses_its_prompt_and_every_free_text_member_of_its_verdicts() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let gone_fact = fact(&conn, GONE);
    let reply = json!({"verdicts": [{"id": "m1", "verdict": "same", "reason": "secret retired chat text", "quote": "secret"}],
                       "lengthCapped": false})
    .to_string();
    check_row(&conn, "closed", gone_fact, "resolved", &reply);
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let (request, reply): (String, String) = conn
        .query_row(
            "SELECT request_json, reply_json FROM memory_check_attempts WHERE check_key = 'closed'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        !request.contains("secret") && !reply.contains("secret"),
        "{request} {reply}"
    );
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["verdicts"], json!([{"id": "m1", "verdict": "same"}]));
    assert_eq!(reply["lengthCapped"], false);
    assert_eq!(
        serde_json::from_str::<Value>(&request).unwrap()["kind"],
        "merge"
    );
}

/// The reviewer's open check: another chat's check is in flight when the
/// fact it decides is deleted; its copies are cleared when it closes.
#[test]
fn an_open_check_is_left_at_delete_and_cleared_when_it_closes() {
    for closed_as in ["resolved", "transport_failed"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let gone_fact = fact(&conn, GONE);
        check_row(&conn, "open", gone_fact, "in_flight", "null");
        crate::retire::rows::begin_delete(&conn, GONE, "agent-1", 1).unwrap();
        crate::retire::rows::finish_delete(&conn, GONE, 2).unwrap();
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        let prompt = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT request_json FROM memory_check_attempts WHERE check_key = 'open'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            prompt(&conn).contains("secret"),
            "an open check was touched"
        );
        // It closes the way the second turn closes it.
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE memory_check_attempts SET state = ?1, reply_json = ?2 WHERE check_key = 'open'",
            params![
                closed_as,
                json!({"verdicts": [{"id": "m1", "verdict": "same", "reason": "secret"}]})
                    .to_string()
            ],
        )
        .unwrap();
        assert!(crate::retire::scrub::check_closed(&tx, "open").unwrap());
        tx.commit().unwrap();
        assert!(!prompt(&conn).contains("secret"), "{closed_as}");
    }
}
