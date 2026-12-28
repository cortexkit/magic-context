use crate::stop_session::Sessions;
use crate::summary::run::{
    self,
    never_ran_tests::{active, Client},
};
use crate::summary::two_pass::turn_two::{self, stop_fixture::*, test_support::*, *};
use rusqlite::params;
use serde_json::json;
use std::sync::Arc;

#[tokio::test(start_paused = true)]
async fn stop_session_stops_b_without_settling_a_saved_reply() {
    let (_dir, db, a) = store_with_candidates();
    let staged = reserve_for_recovery(&db, &a, 1).await;
    let reply = run::Reply {
        text: json!({"result":{"step":"turn_two","decisions":[
            {"fact_id":1,"action":"new","check":"new fact"},
            {"fact_id":2,"action":"new","check":"new fact"}
        ]}})
        .to_string(),
        length_capped: false,
        steps: None,
    };
    db.with_connection(|conn| record_reply(conn, &staged, &Carrier::of(&a), &reply))
        .unwrap();
    let mut b = other_publication(&db, &a);
    let b_fact = candidate(
        &db,
        &b,
        "The other chat's candidate waits for its own turn.",
    );
    // Stop B during preparation, before it dispatches a fresh send.
    b.authority = Some(turn_two::workspace_tests::authority(Some("stop-b")));
    let mut runner = Client::new(vec![active()], vec![new_reply(&[b_fact])]);
    runner.hold_workspace = true;
    let (db, runner, sessions) = (
        Arc::new(db),
        Arc::new(runner),
        Arc::new(Sessions::default()),
    );
    let mut work = tokio::spawn({
        let (db, runner, sessions, b) = (db.clone(), runner.clone(), sessions.clone(), b.clone());
        async move { run_tracked(runner.as_ref(), &db, &b, sessions).await }
    });
    tokio::select! {
        () = runner.workspace_started.notified() => {},
        result = &mut work => panic!("expected preparation, got {result:?}"),
    }
    assert_eq!(
        sessions
            .stop(b.owner.clone(), "stop-b".into())
            .await
            .items
            .len(),
        1
    );
    runner.workspace_release.notify_one();
    assert_eq!(work.await.unwrap(), Outcome::Stopped);
    assert!(runner.sends.lock().unwrap().is_empty());
    assert!(runner.cancels.lock().unwrap().is_empty());
    assert_eq!(
        ledger(&db).0[0],
        ("in_flight".into(), 0, Some(staged.clone()))
    );
    // The reply is more than a day old, so a restart hands A's facts back to
    // the backlog without applying it.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process') WHERE stage_key = ?1",
            params![staged],
        )
    })
    .unwrap();
    let restarted = super::restart_tests::restart(&db);
    assert!(restarted.runner_client().sends.lock().unwrap().is_empty());
    assert_eq!(
        ledger(&db).0,
        [
            ("retryable".into(), 0, None),
            ("retryable".into(), 0, None),
            ("retryable".into(), 0, None)
        ]
    );
}

/// A saved reply's decisions and classification scores are not applied at
/// startup, even when they require no further runner call. Its live chat
/// applies them, and checks again what they were decided on.
#[tokio::test]
async fn a_mixed_reply_saved_before_a_restart_is_applied_by_its_live_chat() {
    for source_moved in [false, true] {
        mixed_reply_saved_before_a_restart(source_moved).await;
    }
}

async fn mixed_reply_saved_before_a_restart(source_moved: bool) {
    let (_dir, db, job) = check_fixture();
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_fact_block_links SET fact_id = 1;
             UPDATE memory_pending_facts SET anchor_known = (id = 1);
             INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                 importance, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (43, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', 'Score this memory.', 'score', 25, 1, 1, 1, 1);
             INSERT INTO memory_classification_items(enqueue_sequence, project_path, memory_id, saved_revision,
                 source_session_id, tool_call_part_id, save_ordinal, excerpt)
             VALUES (1, 'project', 43, 1, 'head', 'part', 1, 'Score this memory.');",
        )
    })
    .unwrap();
    let carrier = Carrier::of(&job);
    let saved = prepare(
        &db,
        &job,
        &carrier,
        &turn_facts(&db, &job).unwrap(),
        None,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let reply = run::Reply {
        text: json!({"result":{"step":"turn_two","decisions":[
            {"fact_id": 1, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
                "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": EVIDENCE}],
                "kept": [{"memory_id": 42, "clause": 2}], "final_text": KEPT},
            {"fact_id": 2, "action": "new", "check": "new fact"},
         ], "scores":[{"item":1,"importance":71,"class":"durable"}]}}).to_string(),
        length_capped: false,
        steps: None,
    };
    db.with_connection(|conn| record_reply(conn, &saved.stage, &carrier, &reply))
        .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process') WHERE stage_key = ?1",
            params![saved.stage],
        )
    })
    .unwrap();
    let scores = || {
        db.with_connection(|conn| {
        conn.query_row("SELECT i.state, i.importance, m.importance FROM memory_classification_items i JOIN memories m ON m.id=i.memory_id",
            [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, i64>(2)?)))
    }).unwrap()
    };
    assert_eq!(scores(), ("pending".into(), None, 25));
    let restarted = super::restart_tests::restart(&db);
    let held = Some(saved.stage.clone());
    assert_eq!(
        ledger(&db),
        (
            vec![("in_flight".into(), 0, held); 2],
            vec!["replied".into()],
        )
    );
    assert_eq!(scores(), ("pending".into(), None, 25));
    assert!(restarted.runner_client().sends.lock().unwrap().is_empty());
    assert!(restarted.runner_client().reads.lock().unwrap().is_empty());

    if source_moved {
        db.with_connection(|conn| {
            conn.execute("UPDATE memories SET revision = 2 WHERE id = 42", [])
        })
        .unwrap();
    }
    // The edit is checked by a model before it is applied, unless the memory
    // changed since the reply was made: then the decision is stale.
    let client = Client::new(vec![active()], check_verdicts());
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    assert_eq!(
        client.sends.lock().unwrap().len(),
        if source_moved { 0 } else { 2 }
    );
    let edited = if source_moved {
        ("retryable".into(), 1, None)
    } else {
        ("applied".into(), 0, None)
    };
    assert_eq!(
        ledger(&db),
        (
            vec![edited, ("applied".into(), 0, None)],
            vec!["resolved".into()],
        )
    );
    if source_moved {
        assert_eq!(fact_reason(&db, 1).as_deref(), Some("cas_loss"));
    }
    assert_eq!(scores(), ("scored".into(), Some(71), 71));
}

/// A restart while a fact waits for the model of its check is no doing of the
/// fact: it costs nothing, and the live chat finds the same check again
/// instead of paying for another one.
#[tokio::test(start_paused = true)]
async fn a_restart_during_a_check_is_free_and_the_check_is_found_again() {
    let (_dir, db, job) = check_fixture();
    let mut before = Client::new(vec![active()], vec![check_stage_reply(true)]);
    before.lose_ack_at = Some(2);
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE at_check(facts TEXT);
             CREATE TEMP TRIGGER see_wait AFTER UPDATE OF request_json ON memory_stage_attempts
             WHEN EXISTS (SELECT 1 FROM memory_check_attempts WHERE state = 'in_flight')
             BEGIN INSERT INTO at_check VALUES (json_extract(NEW.request_json, '$.factsInWork')); END;",
        )
    })
    .unwrap();
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    let first: Option<String> = db
        .with_connection(|conn| {
            conn.query_row("SELECT facts FROM at_check LIMIT 1", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(first, None, "no fact is in work while its check is out");
    let stage = db
        .with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityProcess', 'an earlier process')",
                [],
            )?;
            conn.query_row("SELECT stage_key FROM memory_stage_attempts", [], |row| {
                row.get::<_, String>(0)
            })
        })
        .unwrap();
    super::restart_tests::restart(&db);
    assert_eq!(
        ledger(&db),
        (
            vec![
                ("applied".into(), 0, None),
                ("in_flight".into(), 0, Some(stage))
            ],
            vec!["replied".into()],
        )
    );

    // From a check's answer on, a restart is the fact's doing again.
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE at_answer(named INTEGER);
             CREATE TEMP TRIGGER see_answer AFTER UPDATE OF state ON memory_check_attempts
             WHEN OLD.state = 'in_flight' AND NEW.state <> 'in_flight'
             BEGIN INSERT INTO at_answer
                 SELECT json_array_length(request_json, '$.factsInWork') FROM memory_stage_attempts; END;",
        )
    })
    .unwrap();
    let after = Client::new(vec![active()], check_verdicts());
    assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
    let named: Vec<Option<i64>> = db
        .with_connection(|conn| {
            conn.prepare("SELECT named FROM at_answer")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(
        named,
        [Some(1), Some(1)],
        "one fact for each answered check"
    );
    let (sent, found) = (before.sends.lock().unwrap(), after.sends.lock().unwrap());
    assert_eq!(found.len(), 2, "the open check and the next one");
    assert_eq!(found[0].0, sent[1].0);
    assert_eq!(found[0].1.send_id, sent[1].1.send_id);
    assert_eq!(
        ledger(&db),
        (
            vec![("applied".into(), 0, None); 2],
            vec!["resolved".into()],
        )
    );
}
