use crate::summary::two_pass::envelope::Score;
use crate::summary::two_pass::gates::{self, Check};
use crate::summary::two_pass::turn_two::{test_support::*, *};
use serde_json::{json, Value};

#[tokio::test(start_paused = true)]
async fn fleet_join_recovers_an_unfinished_filing_stage_by_its_original_key() {
    use crate::summary::run::never_ran_tests::{
        active, completed, restart_reply, restart_result, Client,
    };
    let (_dir, db, mut job) = store_with_candidates();
    let mut before = Client::new(vec![active()], vec![]);
    before.lose_ack_at = Some(1);
    assert_eq!(run(&before, &db, &job).await, Outcome::InFlight);
    let stage = before.sends.lock().unwrap()[0].1.send_id.clone();
    assert_eq!(
        serde_json::from_str::<Value>(&stage).unwrap()[0],
        job.project
    );

    crate::legacy_projects::joins::apply_project_join_for_test(&db, &job.project, "pj-joined");
    job.project = "pj-joined".into();
    assert_eq!(
        ledger(&db).0,
        vec![("in_flight".into(), 0, Some(stage.clone())); 2]
    );
    db.with_connection(|conn| {
        let moved: String = conn
            .query_row(
                "SELECT project_path FROM memory_stage_attempts WHERE stage_key = ?1",
                [&stage],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved, job.project);
    });

    let reply = json!({"result": {"step": "turn_two", "decisions": [
        {"fact_id": 1, "action": "new", "check": "new fact"},
        {"fact_id": 2, "action": "new", "check": "new fact"}
    ]}})
    .to_string();
    let after = Client::new(
        vec![restart_reply()],
        vec![restart_result(), completed(reply)],
    );
    for _ in 0..2 {
        assert_eq!(recover(&after, &db, &job).await.unwrap(), None);
        assert_recovery_applied_once(&db);
    }
    let sends = after.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_same_send(&before.sends.lock().unwrap()[0], &sends[0]);
    db.with_connection(|conn| {
        let owners: Vec<String> = conn
            .prepare("SELECT owner_id FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(owners, [job.project.as_str(), job.project.as_str()]);
    });
}

/// The second turn's provisional scores are captured for the user's other
/// computers: one outbox row for each memory a score landed on
/// ([`crate::replica`]).
#[test]
fn provisional_scores_queue_one_outbox_row_per_scored_memory() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let (_dir, db, _job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', 'project', 'swe:naming', 'NAMING', 'Crates are named mc-*.', 'h1', 1, 1, 1, 1),
                    ('project', 'project', 'swe:naming', 'NAMING', 'Tests sit next to code.', 'h2', 1, 1, 1, 1);
             INSERT INTO memory_classification_items
                 (project_path, memory_id, saved_revision, source_session_id, tool_call_part_id, save_ordinal)
             VALUES ('project', 1, 1, 'head', 'part-1', 1), ('project', 2, 1, 'head', 'part-2', 2);",
        )
        .unwrap();
        mark_sent(conn);
        let before = state(conn);
        let scores = [Score {
            item: 1,
            importance: 70,
            proposed_class: "durable".into(),
        }];
        assert_eq!(record_scores(conn, &[1, 2], &scores).unwrap(), 1);
        assert_eq!(assert_changes_captured(conn, &before), ["memory:1"]);
    });
}

mod spending_placement {
    use super::*;
    use crate::summary::account_wait::{SendKind, TEST_NOW_MS};
    use crate::summary::placement;
    use crate::summary::placement_tests::{run_result, thalamus_run_status, PlacementRunner};

    #[tokio::test(start_paused = true)]
    async fn second_turn_replays_stop_with_no_second_model_no_attempt_and_hold() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS.scope(now, async {
            let makers: Vec<(&str, PlacementRunner)> = vec![
                ("direct", PlacementRunner::direct()),
                ("queued", PlacementRunner::queued("placement")),
                ("resumed result", PlacementRunner::ended(run_result("resumed"))),
                ("placement result", PlacementRunner::ended(run_result("placement"))),
                ("thalamus first-question", PlacementRunner::thalamus_delivery("first-question")),
                ("thalamus after-a-pause", PlacementRunner::thalamus_delivery("after-a-pause")),
            ];
            for (name, client) in makers {
                let (_dir, db, job) = store_with_candidates();
                let outcome = run(&client, &db, &job).await;
                let Outcome::AccountWait(wait) = &outcome else {
                    panic!("{name}: expected AccountWait outcome, got {outcome:?}");
                };
                assert!(wait.is_placement_changed(), "{name}: {wait:?}");
                assert_eq!(wait.send, SendKind::TurnTwo, "{name}");
                assert_eq!(wait.until_ms - wait.at_ms, placement::HOLD_MS, "{name}");
                assert_eq!(wait.until_ms, now + placement::HOLD_MS, "{name}");

                let stage = only_stage(&db);
                assert_eq!(stage.state, "revoked", "{name}: not left open for old-id recovery");
                assert_eq!(
                    stage.request["factAttempts"],
                    json!({"1": 0, "2": 0}),
                    "{name}: no fact attempt spent"
                );
                let free_facts: i64 = db
                    .with_connection(|conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM memory_pending_facts WHERE state = 'retryable' AND reserved_stage_key IS NULL",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap()
                    });
                assert_eq!(free_facts, 2, "{name}: facts back for a later turn");
                assert_eq!(client.select_count(), 0, "{name}: turn two asks no second model");

                {
                    let sends = client.sends.lock().unwrap();
                    if name == "queued" {
                        assert!(sends.len() >= 2);
                        assert!(sends.iter().all(|(_, s)| s.send_id == sends[0].1.send_id));
                    } else {
                        assert_eq!(sends.len(), 1, "{name}: one turn-two request");
                    }
                    for (child, _) in sends.iter() {
                        assert_eq!(child.session, job.continuation.child.session, "{name}: same first-turn child");
                    }
                }
                assert!(client.reports.lock().unwrap().iter().all(|r| {
                    r.outcome != cortexkit_role_routing::report::Outcome::Failed
                }));

            }
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_fact_check_refused_for_its_placement_also_stops_and_holds() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS
            .scope(now, async {
                let (_dir, db, job) = store_with_candidates();
                let client = PlacementRunner::ended(run_result("resumed"));
                let resolver = resolver_for_placement(&client, &db, &job);
                let check = Check {
                    kind: gates::CheckKind::Disproof,
                    operands: vec![gates::Operand {
                        id: "memory:1@1:1".into(),
                        text: "Ask before pushing.".into(),
                    }],
                    pairs: Vec::new(),
                    input: "Releases need two reviewers.".into(),
                };
                let outcome = resolver
                    .check("decision", &check, &a_reservation())
                    .await
                    .unwrap();
                let Err(Stopped::AccountWait(wait)) = outcome else {
                    panic!("a refused check must return a wait, not a verdict");
                };
                assert!(wait.is_placement_changed(), "{wait:?}");
                assert_eq!(wait.send, SendKind::FactCheck, "{wait:?}");
                assert_eq!(wait.until_ms, now + placement::HOLD_MS);
                assert_eq!(client.sends.lock().unwrap().len(), 1);
                let checks: i64 = db
                    .with_connection(|conn| {
                        conn.query_row("SELECT COUNT(*) FROM memory_check_attempts", [], |row| {
                            row.get(0)
                        })
                    })
                    .unwrap();
                assert_eq!(checks, 0, "no attempt is charged against the fact check");
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn turn_two_run_status_reader_reaches_the_same_hold() {
        let now = 1_800_000_000_000_i64;
        TEST_NOW_MS
            .scope(now, async {
                for status in [
                    crate::summary::placement_tests::run_status("resumed"),
                    thalamus_run_status("after-a-pause"),
                ] {
                    let (_dir, db, job) = store_with_candidates();
                    let client = PlacementRunner::status_only(status);
                    let outcome = run(&client, &db, &job).await;
                    let Outcome::AccountWait(wait) = &outcome else {
                        panic!("expected AccountWait from run.status, got {outcome:?}");
                    };
                    assert!(wait.is_placement_changed());
                    assert_eq!(client.sends.lock().unwrap().len(), 1);
                }
            })
            .await;
    }
}
