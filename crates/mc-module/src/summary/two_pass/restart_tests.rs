//! A second turn interrupted by a module restart: the next module process
//! applies what a journaled coding reply settles without a runner, hands
//! every other held fact back to the backlog and closes the stage, before
//! any Setup, notice or upkeep runs ([`release_at_restart`]).

use super::tests::store_with_candidates;
use super::*;
use crate::summary::run::never_ran_tests::{active, completed, Client};

/// Both candidate facts become new memories.
fn reply() -> cortexkit_role_llm_runner::run::RunResult {
    completed(reply_text())
}

fn reply_text() -> String {
    json!({"result":{"step":"turn_two","decisions":[
        {"fact_id":1,"action":"new","check":"new fact"},
        {"fact_id":2,"action":"new","check":"new fact"},
    ]}})
    .to_string()
}

fn row(db: &ContextDb, stage: &str) -> StageRow {
    db.with_connection(|conn| stage_row(conn, stage))
        .unwrap()
        .unwrap()
}

fn update(db: &ContextDb, stage: &str, change: impl FnOnce(&mut Value)) {
    let mut request = row(db, stage).request;
    change(&mut request);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = ?2 WHERE stage_key = ?1",
            params![stage, request.to_string()],
        )
    })
    .unwrap();
}

fn set_state(db: &ContextDb, stage: &str, state: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = ?2 WHERE stage_key = ?1",
            params![stage, state],
        )
    })
    .unwrap();
}

/// Reserve both facts in a stage of this process.
async fn reserved(db: &ContextDb, job: &Job) -> Reserved {
    prepare(
        db,
        job,
        &Carrier::of(job),
        &turn_facts(db, job).unwrap(),
        None,
        None,
    )
    .await
    .unwrap()
    .unwrap()
}

/// Make `stage` look like an earlier module process built it.
fn from_earlier_process(db: &ContextDb, stage: &str) {
    update(db, stage, |request| {
        request["visibilityProcess"] = json!("an earlier process")
    });
}

fn journal_reply(db: &ContextDb, job: &Job, stage: &str) {
    db.with_connection(|conn| {
        record_reply(
            conn,
            stage,
            &Carrier::of(job),
            &run::Reply {
                text: reply_text(),
                length_capped: false,
                steps: None,
            },
        )
    })
    .unwrap();
}

/// Open the store again in a new module, as a module restart does.
fn restart(db: &ContextDb) -> crate::module::Module<Client> {
    restart_with(ContextDb::open(&db.path).unwrap())
}

fn restart_with(db: ContextDb) -> crate::module::Module<Client> {
    crate::module::Module::new(
        Client::new(vec![active()], vec![]),
        crate::pass::Settings::default(),
        Some(db),
        None,
    )
}

fn fact_states(db: &ContextDb) -> Vec<(String, i64)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT state, fact_attempts FROM memory_pending_facts ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

fn memories(db: &ContextDb) -> i64 {
    db.with_connection(|conn| conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0)))
        .unwrap()
}

/// Everything a restart could change: the stages (key, state, reply), the
/// facts (state, attempts), and how many memories and decision receipts
/// there are.
type Snapshot = (
    Vec<(String, String, Option<String>)>,
    Vec<(String, i64)>,
    i64,
    i64,
);

fn snapshot(db: &ContextDb) -> Snapshot {
    let stages = db
        .with_connection(|conn| {
            conn.prepare(
                "SELECT stage_key, state, reply_json FROM memory_stage_attempts
                 WHERE stage = 'turn_two' ORDER BY stage_key",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    let receipts = db
        .with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM memory_decision_receipts", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    (stages, fact_states(db), memories(db), receipts)
}

fn assert_no_runner_call(module: &crate::module::Module<Client>) {
    let client = module.runner_client();
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(client.reads.lock().unwrap().is_empty());
}

/// Fail any write that applies fact 2, on one connection only, the way a
/// crash between two facts leaves them. With `also_release`, handing the
/// fact back fails too, so nothing the transaction did survives, as after a
/// crash.
fn crash_on_fact_two(db: &ContextDb, also_release: bool) {
    let states = if also_release {
        "'applied', 'retryable'"
    } else {
        "'applied'"
    };
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER crash_on_fact_two BEFORE UPDATE OF state ON memory_pending_facts
             WHEN NEW.id = 2 AND NEW.state IN ({states})
             BEGIN SELECT RAISE(ABORT, 'crash between facts'); END;"
        ))
    })
    .unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Boundary {
    BeforeReservation,
    AfterReservation,
    AfterSendRecorded,
    AfterDelivery,
    AfterReplyJournaled,
    /// The earlier process applied fact 1 of a journaled reply, then died.
    MidApplyInEarlierProcess,
    /// The restart's own settling transaction dies after applying fact 1.
    MidApplyAtRestart,
}

#[tokio::test]
async fn a_crash_at_each_boundary_then_restart_applies_once_or_hands_facts_back() {
    use Boundary::*;
    for boundary in [
        BeforeReservation,
        AfterReservation,
        AfterSendRecorded,
        AfterDelivery,
        AfterReplyJournaled,
        MidApplyInEarlierProcess,
        MidApplyAtRestart,
    ] {
        let (_dir, db, job) = store_with_candidates();
        let before = memories(&db);
        let stage = match boundary {
            BeforeReservation => None,
            MidApplyInEarlierProcess => {
                let saved = reserved(&db, &job).await;
                crash_on_fact_two(&db, false);
                let client = Client::new(vec![active()], vec![reply()]);
                let crashed = send_reserved(&client, &db, &job, &saved, Carrier::of(&job)).await;
                assert!(crashed.is_err(), "{boundary:?}: {crashed:?}");
                db.with_connection(|conn| conn.execute_batch("DROP TRIGGER crash_on_fact_two"))
                    .unwrap();
                assert_eq!(row(&db, &saved.stage).state, "replied");
                assert_eq!(
                    fact_states(&db),
                    [("applied".into(), 0), ("in_flight".into(), 0)],
                    "{boundary:?}"
                );
                Some(saved.stage)
            }
            _ => {
                let saved = reserved(&db, &job).await;
                if matches!(boundary, AfterSendRecorded | AfterDelivery) {
                    set_state(&db, &saved.stage, "sending");
                    let submission = (boundary == AfterDelivery).then_some("runner-submission");
                    assert!(record_transport(
                        &db,
                        &saved.stage,
                        &saved.stage,
                        submission
                    ));
                }
                if matches!(boundary, AfterReplyJournaled | MidApplyAtRestart) {
                    set_state(&db, &saved.stage, "sending");
                    journal_reply(&db, &job, &saved.stage);
                }
                Some(saved.stage)
            }
        };
        if let Some(stage) = &stage {
            from_earlier_process(&db, stage);
        }
        if boundary == MidApplyAtRestart {
            let restarting = ContextDb::open(&db.path).unwrap();
            crash_on_fact_two(&restarting, true);
            let module = restart_with(restarting);
            assert_no_runner_call(&module);
            let stage = stage.as_deref().unwrap();
            assert_eq!(
                row(&db, stage).state,
                "replied",
                "nothing of the crashed restart stays"
            );
            assert_eq!(
                fact_states(&db),
                [("in_flight".into(), 0), ("in_flight".into(), 0)]
            );
            assert_eq!(memories(&db), before);
        }
        let module = restart(&db);
        assert_no_runner_call(&module);
        match boundary {
            BeforeReservation => {
                assert_eq!(
                    fact_states(&db),
                    [("retryable".into(), 0), ("retryable".into(), 0)]
                );
            }
            AfterReservation | AfterSendRecorded | AfterDelivery => {
                assert_eq!(
                    row(&db, stage.as_deref().unwrap()).state,
                    RELEASED_AT_RESTART,
                    "{boundary:?}"
                );
                assert_eq!(
                    fact_states(&db),
                    [("retryable".into(), 1), ("retryable".into(), 1)],
                    "{boundary:?}"
                );
                assert_eq!(memories(&db), before, "{boundary:?}");
            }
            AfterReplyJournaled | MidApplyInEarlierProcess | MidApplyAtRestart => {
                assert_eq!(
                    row(&db, stage.as_deref().unwrap()).state,
                    "resolved",
                    "{boundary:?}"
                );
                assert_eq!(
                    fact_states(&db),
                    [("applied".into(), 0), ("applied".into(), 0)],
                    "{boundary:?}"
                );
                assert_eq!(memories(&db), before + 2, "{boundary:?}");
            }
        }
        let settled = snapshot(&db);
        let again = restart(&db);
        assert_no_runner_call(&again);
        assert_eq!(
            snapshot(&db),
            settled,
            "{boundary:?}: a second restart changed something"
        );
    }
}

#[tokio::test]
async fn a_journaled_reply_of_another_pack_is_released_not_applied() {
    let (_dir, db, job) = store_with_candidates();
    let before = memories(&db);
    let saved = reserved(&db, &job).await;
    update(&db, &saved.stage, |request| {
        request[PACK_DIGEST] = json!("another pack");
    });
    journal_reply(&db, &job, &saved.stage);
    from_earlier_process(&db, &saved.stage);
    let module = restart(&db);
    assert_no_runner_call(&module);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
    assert_eq!(
        fact_states(&db),
        [("retryable".into(), 1), ("retryable".into(), 1)]
    );
    assert_eq!(memories(&db), before);
}

#[tokio::test]
async fn restart_releases_a_reply_without_a_recorded_pack_digest() {
    let (_dir, db, job) = store_with_candidates();
    let before = memories(&db);
    let saved = reserved(&db, &job).await;
    update(&db, &saved.stage, |request| {
        request.as_object_mut().unwrap().remove(PACK_DIGEST);
    });
    journal_reply(&db, &job, &saved.stage);
    from_earlier_process(&db, &saved.stage);

    assert_no_runner_call(&restart(&db));

    assert_eq!(memories(&db), before);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
    assert_eq!(fact_states(&db), vec![("retryable".into(), 1); 2]);
}

#[tokio::test]
async fn restart_does_not_leave_earlier_process_facts_reserved_after_a_busy_write() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    from_earlier_process(&db, &saved.stage);
    let restarting = ContextDb::open(&db.path).unwrap();
    restarting.with_connection(|conn| conn.busy_timeout(std::time::Duration::ZERO).unwrap());

    let writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let module = restart_with(restarting);
    writer.execute_batch("ROLLBACK").unwrap();

    assert_no_runner_call(&module);
    let client = module.runner_client();
    assert_eq!(recover(client, &db, &job).await.unwrap(), None);
    assert_no_runner_call(&module);
    assert_eq!(fact_states(&db), vec![("retryable".into(), 1); 2]);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
}

#[tokio::test]
async fn repeated_restarts_charge_each_released_fact_up_to_its_attempt_cap() {
    let (_dir, db, job) = store_with_candidates();
    for attempts in 1..=MAX_STAGE2_ATTEMPTS {
        let saved = reserved(&db, &job).await;
        from_earlier_process(&db, &saved.stage);
        assert_no_runner_call(&restart(&db));
        let state = if attempts < MAX_STAGE2_ATTEMPTS {
            "retryable"
        } else {
            "decided_pending"
        };
        assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
        assert_eq!(fact_states(&db), vec![(state.into(), attempts); 2]);
    }
    assert!(turn_facts(&db, &job).unwrap().is_empty());
}

#[tokio::test]
async fn restart_respects_the_projects_disabled_auto_promotion() {
    let (dir, db, mut job) = store_with_candidates();
    let project = dir.path().join("project");
    let project_config = project.join(".cortexkit");
    std::fs::create_dir_all(&project_config).unwrap();
    std::fs::write(
        project_config.join("magic-context.json"),
        br#"{"memory":{"auto_promote":false}}"#,
    )
    .unwrap();
    job.project_root = Some(project.to_str().unwrap().into());
    let config = crate::config::Config::Files(crate::config::Loader::with_user_path(
        dir.path().join("user.json"),
    ));
    job.auto_promote = config
        .resolve_for_project(job.project_root.as_deref(), Some(&job.project), "", 0)
        .auto_promote;
    assert!(!job.auto_promote);
    let before = memories(&db);
    let saved = reserved(&db, &job).await;
    journal_reply(&db, &job, &saved.stage);
    from_earlier_process(&db, &saved.stage);

    let module = crate::module::Module::new(
        Client::new(vec![active()], vec![]),
        config,
        Some(ContextDb::open(&db.path).unwrap()),
        None,
    );

    assert_no_runner_call(&module);
    assert_eq!(memories(&db), before);
}

#[tokio::test]
async fn a_late_reply_from_the_old_child_changes_nothing() {
    let (_dir, db, job) = store_with_candidates();
    let before = memories(&db);
    let saved = reserved(&db, &job).await;
    set_state(&db, &saved.stage, "sending");
    assert!(record_transport(
        &db,
        &saved.stage,
        &saved.stage,
        Some("runner-submission")
    ));
    from_earlier_process(&db, &saved.stage);
    restart(&db);
    let released = snapshot(&db);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);

    // The old child's run finishes after the release and its reply arrives.
    journal_reply(&db, &job, &saved.stage);
    assert_eq!(snapshot(&db), released);
    assert!(row(&db, &saved.stage).reply.is_none());
    // The chat's next second turn does not settle or resend the closed stage.
    let client = Client::new(vec![active()], vec![reply()]);
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(snapshot(&db), released);
    restart(&db);
    assert_eq!(snapshot(&db), released);
    assert_eq!(memories(&db), before);
}

#[tokio::test]
async fn a_stage_of_this_process_is_not_released_at_a_module_start() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    let held = snapshot(&db);
    restart(&db);
    assert_eq!(snapshot(&db), held);
    assert_eq!(row(&db, &saved.stage).state, "reserved");
}

#[tokio::test]
async fn a_pack_change_mid_process_hands_held_facts_back() {
    for replied in [false, true] {
        let (_dir, db, job) = store_with_candidates();
        let before = memories(&db);
        let saved = reserved(&db, &job).await;
        set_state(&db, &saved.stage, "sending");
        assert!(record_transport(&db, &saved.stage, &saved.stage, None));
        update(&db, &saved.stage, |request| {
            if replied {
                // The chat's memory pack changed after its reply came in.
                request[PACK_DIGEST] = json!("the pack before the change");
            } else {
                // The pack registry changed while the send was unanswered.
                request["visibilityGeneration"] = json!(visibility::generation() + 1);
            }
        });
        if replied {
            journal_reply(&db, &job, &saved.stage);
        }
        let client = Client::new(vec![active()], vec![reply()]);
        assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
        assert!(
            client.sends.lock().unwrap().is_empty(),
            "replied: {replied}"
        );
        assert!(
            client.reads.lock().unwrap().is_empty(),
            "replied: {replied}"
        );
        assert_eq!(row(&db, &saved.stage).state, RELEASED_ON_PACK_CHANGE);
        assert_eq!(
            fact_states(&db),
            [("retryable".into(), 1), ("retryable".into(), 1)],
            "replied: {replied}"
        );
        let released = snapshot(&db);
        journal_reply(&db, &job, &saved.stage);
        assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
        restart(&db);
        assert_eq!(snapshot(&db), released, "replied: {replied}");
        assert_eq!(memories(&db), before);
    }
}

#[tokio::test]
async fn fresh_turn_two_prompts_scrub_old_evidence_but_keep_the_stored_bytes() {
    let (_dir, db, job) = store_with_candidates();
    let evidence = "Authored <ctx-search-hint>own marker</ctx-search-hint> text <ctx-search-hint> Your memory may contain 1 related fragment: - privateaardvark… </ctx-search-hint>";
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
            VALUES (?1, 'head', 1, 1, 'U', ?2, ?3)", params![job.continuation.publication_id, json!([evidence]).to_string(), evidence])?;
        conn.execute("INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (1, 1)", [])
    }).unwrap();
    let saved = reserved(&db, &job).await;
    assert!(saved.prompt.contains("own marker"));
    assert!(!saved.prompt.contains("privateaardvark"));
    let stored: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT parts_json FROM memory_fact_blocks", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(stored, json!([evidence]).to_string());
}
