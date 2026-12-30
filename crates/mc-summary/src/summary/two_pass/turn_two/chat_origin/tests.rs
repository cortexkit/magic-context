use super::*;
use crate::summary::two_pass::turn_two::{self, test_support, Carrier, ContextDb, Job};
use mc_db::chat_sources::Keys;
use rusqlite::params;
use serde_json::json;
use std::sync::Arc;

fn sources() -> ReadSources {
    Arc::new(|| {
        Sources::from_chats(
            Some(Keys::from([
                ("opencode2".into(), "same".into()),
                ("codex".into(), "other-app".into()),
            ])),
            false,
        )
    })
}

fn fixture() -> (tempfile::TempDir, ContextDb, Job, Job) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        for (index, harness, session, text) in [
            (1, "pi", "same", "Managed leftover"),
            (2, "opencode2", "same", "Personal leftover"),
            (3, "codex", "other-app", "Wrong app leftover"),
            (4, "", "old", "Unproved leftover"),
        ] {
            let publication = format!("older-{index}");
            conn.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
                  VALUES (?1,'project',?2,?3,1)", params![publication, session, index]).unwrap();
            if !harness.is_empty() {
                conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,
                    session_id,harness,carrier,state,request_json,started_at)
                    VALUES (?1,'project',?1,1,'turn_one',?2,?3,'ck-mc:runner','published','{}',1)",
                    params![publication, session, harness]).unwrap();
            }
            conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
                    VALUES ('project',?1,0,'CONSTRAINTS',?2)", params![publication, text]).unwrap();
        }
    });
    let mut managed = test_support::job("pi");
    managed.owner.session = "same".into();
    let unique = dir.path().file_name().unwrap().to_string_lossy();
    managed.continuation.publication_id = format!("managed-{unique}");
    let mut personal = test_support::job("opencode2");
    personal.owner.session = "same".into();
    personal.owner.harness = "opencode2".into();
    personal.owner.runner = "thalamus-harness".into();
    personal.continuation.publication_id = format!("personal-{unique}");
    (dir, db, managed, personal)
}

fn publish_a_fresh_fact(db: &ContextDb, job: &Job) {
    db.with_connection(|conn| {
        let publication = &job.continuation.publication_id;
        let source = &job.owner;
        conn.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
                      VALUES (?1,'project',?2,5,1)", params![publication, source.session]).unwrap();
        conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,
                        session_id,harness,carrier,state,request_json,started_at)
                      VALUES (?1,'project',?1,1,'turn_one',?2,?3,?4,'published','{}',1)",
            params![publication, source.session, source.harness, format!("ck-mc:{}", source.runner)]).unwrap();
        conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
                      VALUES ('project',?1,0,'CONSTRAINTS','A fresh priority')", [publication]).unwrap();
    });
}

#[tokio::test(start_paused = true)]
async fn personal_guard_recovery_never_reads_a_saved_question_over_the_other_way() {
    use crate::summary::run::never_ran_tests::{active, completed, Client};

    for app in [false, true] {
        let (_dir, db, managed, personal) = fixture();
        let mut job = if app { personal } else { managed };
        // The carried fact belongs to a different chat of the correct kind,
        // so the evidence check alone permits the saved question.
        job.owner.session = "recovering".into();
        let harness = app.then(|| job.owner.harness.clone());
        let marks = |owner_is_personal| -> ReadSources {
            let owner = (job.owner.harness.clone(), job.owner.session.clone());
            Arc::new(move || {
                let mut keys = sources()().personal().unwrap().clone();
                if owner_is_personal {
                    keys.insert(owner.clone());
                }
                Sources::from_chats(Some(keys), false)
            })
        };
        let (stage, id) = with_chat_sources(marks(app), harness.clone(), async {
            let facts = turn_two::turn_facts(&db, &job).unwrap();
            let stage = turn_two::prepare(&db, &job, &Carrier::of(&job), &facts, None, None)
                .await
                .unwrap()
                .unwrap();
            (stage.stage, facts[0].id)
        })
        .await;
        db.with_connection(|conn| conn.execute(
            "UPDATE memory_stage_attempts SET state='sending', request_json=json_set(request_json,
              '$.payerRest',json('true'),'$.payerRunId','run','$.transportSendId','first-send') WHERE stage_key=?1",
            [&stage],
        )).unwrap();
        let reply = json!({"result":{"step":"turn_two","decisions":[{"fact_id":id,"action":"abstain","check":"not a rule"}],"scores":[]}}).to_string();
        let wrong = Client::new(vec![active()], vec![completed(reply.clone())]);
        with_chat_sources(marks(!app), harness.clone(), async {
            let request = db.with_connection(|conn| {
                turn_two::stage_row(conn, &stage).unwrap().unwrap().request
            });
            assert!(recovered_evidence_matches(&db, &request).unwrap());
            turn_two::recover_one(&wrong, &db, &job, &stage)
                .await
                .unwrap();
        })
        .await;
        assert!(
            wrong.reads.lock().unwrap().is_empty(),
            "the wrong client followed a paid question"
        );
        assert_eq!(
            db.with_connection(|conn| turn_two::stage_row(conn, &stage).unwrap().unwrap().state),
            "sending"
        );

        let right = Client::new(vec![active()], vec![completed(reply)]);
        with_chat_sources(
            marks(app),
            harness,
            turn_two::recover_one(&right, &db, &job, &stage),
        )
        .await
        .unwrap();
        assert_eq!(*right.reads.lock().unwrap(), ["run"]);
    }
}

#[tokio::test]
async fn turn_two_filters_leftovers_by_exact_chat_kind_before_and_after_restart() {
    let (dir, db, managed, personal) = fixture();
    for db in [db, ContextDb::open(&dir.path().join("context.db")).unwrap()] {
        for (job, app, own, other) in [
            (&managed, None, "Managed leftover", "Personal leftover"),
            (
                &personal,
                Some("opencode2".into()),
                "Personal leftover",
                "Managed leftover",
            ),
        ] {
            with_chat_sources(sources(), app, async {
                let facts = turn_two::turn_facts(&db, job).unwrap();
                assert_eq!(facts.len(), 1);
                let stage = turn_two::prepare(&db, job, &Carrier::of(job), &facts, None, None)
                    .await.unwrap().unwrap();
                assert!(stage.prompt.contains(own));
                assert!(!stage.prompt.contains(other));
                assert!(!stage.prompt.contains("Wrong app leftover"));
                assert!(!stage.prompt.contains("Unproved leftover"));
                let fact = facts[0].id;
                let request = json!({"factAttempts": {(fact.to_string()): 0}});
                assert!(recovered_evidence_matches(&db, &request).unwrap());
                assert!(!recovered_evidence_matches(&db, &json!({"factAttempts": {(3 - fact).to_string(): 0}})).unwrap());
                db.with_connection(|conn| {
                    conn.execute("UPDATE memory_pending_facts SET state='retryable',reserved_stage_key=NULL WHERE id=?1", [fact]).unwrap();
                    conn.execute("DELETE FROM memory_stage_attempts WHERE stage_key=?1", [&stage.stage]).unwrap();
                });
            }).await;
        }
    }
}

#[tokio::test]
async fn turn_two_holds_scoring_without_one_proven_harness() {
    let (_dir, db, _managed, _personal) = fixture();
    with_chat_sources(sources(), None, async {
        verified(|| {
            db.with_connection(|conn| {
                conn.execute_batch("CREATE TEMP TABLE evidence(source_session_id TEXT);
                    INSERT INTO evidence VALUES ('same'), ('other-app'), ('managed'), ('unproved');
                    INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('managed','pi','project',1);").unwrap();
                let sql = format!("SELECT source_session_id FROM evidence i WHERE 1{}", for_scoring_item());
                assert_eq!(conn.prepare(&sql).unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap(), ["managed"]);
                conn.execute_batch("DROP TABLE evidence").unwrap();
            });
            Ok(())
        }).unwrap();
    }).await;
}

#[tokio::test(start_paused = true)]
async fn personal_turn_two_restart_does_not_send_the_same_facts_again() {
    use crate::summary::run::never_ran_tests::{active, Client};
    use turn_two::Outcome;

    for app in [false, true] {
        let (_dir, db, managed, personal) = fixture();
        let mut job = if app { personal } else { managed };
        let harness = app.then(|| job.owner.harness.clone());
        let mut first = Client::new(vec![active()], vec![]);
        first.lose_ack_at = Some(1);
        assert_eq!(
            with_chat_sources(sources(), harness.clone(), turn_two::run(&first, &db, &job)).await,
            Outcome::InFlight
        );
        assert_eq!(first.sends.lock().unwrap().len(), 1);
        let old_text = if app {
            "Personal leftover"
        } else {
            "Managed leftover"
        };
        assert!(serde_json::to_string(&first.sends.lock().unwrap()[0].1)
            .unwrap()
            .contains(old_text));
        db.with_connection(|conn| {
            conn.execute("UPDATE memory_stage_attempts SET request_json=json_set(request_json,'$.visibilityProcess','before-restart') WHERE stage='turn_two'", []).unwrap();
            turn_two::release_at_restart(conn).unwrap();
            turn_two::release_at_restart(conn).unwrap();
            let (stage, carrier): (String, String) = conn.query_row("SELECT state, carrier FROM memory_stage_attempts WHERE stage='turn_two'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
            assert_eq!(stage, if app { turn_two::APP_INTERRUPTED } else { turn_two::RELEASED_AT_RESTART });
            assert_eq!(carrier, if app { "ck-mc:app:thalamus-harness" } else { "ck-mc:runner" });
        });
        job.continuation.publication_id.push_str("-next");
        publish_a_fresh_fact(&db, &job);
        let mut next = Client::new(vec![active()], vec![]);
        next.lose_ack_at = Some(1);
        let outcome = with_chat_sources(sources(), harness, turn_two::run(&next, &db, &job)).await;
        assert_eq!(outcome, Outcome::InFlight);
        let sends = next.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        let question = serde_json::to_string(&sends[0].1).unwrap();
        assert!(question.contains("A fresh priority"));
        // A managed lost answer may ride with a new fact. An interrupted app
        // question is settled, so the fresh fact cannot cause a second bill.
        assert_eq!(question.contains(old_text), !app);
    }
}

#[tokio::test]
async fn personal_turn_two_restart_releases_a_reservation_that_never_sent() {
    let (_dir, db, _, job) = fixture();
    with_chat_sources(sources(), Some(job.owner.harness.clone()), async {
        let facts = turn_two::turn_facts(&db, &job).unwrap();
        let stage = turn_two::prepare(&db, &job, &Carrier::of(&job), &facts, None, None).await.unwrap().unwrap();
        db.with_connection(|conn| {
            conn.execute("UPDATE memory_stage_attempts SET request_json=json_set(request_json,'$.visibilityProcess','before-restart') WHERE stage_key=?1", [&stage.stage]).unwrap();
            turn_two::release_at_restart(conn).unwrap();
            let row = turn_two::stage_row(conn, &stage.stage).unwrap().unwrap();
            assert_eq!(row.state, turn_two::RELEASED_AT_RESTART);
            let state: String = conn.query_row("SELECT state FROM memory_pending_facts WHERE id=?1", [facts[0].id], |row| row.get(0)).unwrap();
            assert_eq!(state, "retryable");
        });
        publish_a_fresh_fact(&db, &job);
        let offered = turn_two::turn_facts(&db, &job).unwrap();
        assert!(offered.iter().any(|fact| fact.id == facts[0].id));
    }).await;
}
