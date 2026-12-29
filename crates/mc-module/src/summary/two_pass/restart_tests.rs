//! A second turn interrupted by a module restart. Before any Setup, notice or
//! upkeep runs, the next module process hands the facts of an unanswered one
//! back and keeps one whose reply was saved ([`release_at_restart`]). The
//! chat applies that reply when it is live again ([`take_up`]).

use crate::context_db::ContextDb;
use crate::memory_profile::visibility;
use crate::summary::reply_object::tests::Shape as ReplyShape;
use crate::summary::run;
use crate::summary::run::never_ran_tests::{active, completed, Client};
use crate::summary::two_pass::constants::MAX_STAGE2_ATTEMPTS;
use crate::summary::two_pass::pack_authority::{Live, PACK_DIGEST, READER_DIGEST};
use crate::summary::two_pass::turn_two::{
    test_support::{coding_choice, store_with_candidates},
    *,
};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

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

/// Reserve the facts selected for a stage of this process.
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
    journal_text(db, job, stage, reply_text());
}

fn journal_text(db: &ContextDb, job: &Job, stage: &str, text: String) {
    db.with_connection(|conn| {
        record_reply(
            conn,
            stage,
            &Carrier::of(job),
            &run::Reply {
                text,
                length_capped: false,
                steps: None,
            },
        )
    })
    .unwrap();
}

/// Open the store again in a new module, as a module restart does.
pub(super) fn restart(db: &ContextDb) -> crate::module::Module<Client> {
    restart_with(ContextDb::open(&db.path).unwrap()).unwrap()
}

fn restart_with(db: ContextDb) -> Result<crate::module::Module<Client>, String> {
    let path = db.path.clone();
    crate::start::start(db, &path, false, |db, journal| {
        crate::module::Module::with_journal(
            Client::new(vec![active()], vec![]),
            crate::pass::Settings::default(),
            Some(db),
            None,
            journal,
            false,
        )
    })
}

fn fact_states(db: &ContextDb) -> Vec<(String, i64)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT state, fact_attempts FROM memory_pending_facts ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

fn next_publication(db: &ContextDb, job: &Job, round: i64) -> (Job, i64) {
    let mut job = job.clone();
    job.continuation.publication_id = format!("{}-round-{round}", job.continuation.publication_id);
    let fact = db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
             VALUES (?1, ?2, ?3, ?4, 1)",
            params![job.continuation.publication_id, job.project, job.owner.session, round + 1],
        )?;
        conn.query_row(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
             VALUES (?1, ?2, 0, 'CONSTRAINTS', ?3) RETURNING id",
            params![job.project, job.continuation.publication_id, format!("Check the result of round {round}.")],
            |row| row.get(0),
        )
    }).unwrap();
    (job, fact)
}

fn memories(db: &ContextDb) -> i64 {
    db.with_connection(|conn| conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0)))
        .unwrap()
}

#[tokio::test]
async fn turn_two_applies_live_and_saved_replies_with_recoverable_framing() {
    for shape in ReplyShape::ALL {
        let text = shape.apply(&reply_text());
        let (_dir, db, job) = store_with_candidates();
        let client = Client::new(vec![active()], vec![completed(text.clone())]);
        assert_eq!(
            run(&client, &db, &job).await,
            Outcome::Resolved,
            "{shape:?}"
        );
        assert_eq!(client.sends.lock().unwrap().len(), 1, "{shape:?}");
        assert_eq!(
            fact_states(&db),
            [("applied".into(), 0), ("applied".into(), 0)],
            "{shape:?}"
        );

        let (_dir, db, job) = store_with_candidates();
        let saved = reserved(&db, &job).await;
        set_state(&db, &saved.stage, "sending");
        journal_text(&db, &job, &saved.stage, text.clone());
        assert_eq!(row(&db, &saved.stage).reply.unwrap()["text"], text);
        from_earlier_process(&db, &saved.stage);
        restart(&db);
        assert_eq!(
            live_again(&db, &job).await,
            0,
            "{shape:?} needs no repeat send"
        );
        assert_eq!(row(&db, &saved.stage).state, "resolved", "{shape:?}");
        assert_eq!(
            fact_states(&db),
            [("applied".into(), 0), ("applied".into(), 0)],
            "{shape:?}"
        );
    }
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

/// A chat that is live again settles what its second turns left open. The
/// runner has one more answer, so a reply that is asked for again shows.
async fn live_again(db: &ContextDb, job: &Job) -> usize {
    let client = Client::new(vec![active()], vec![reply()]);
    assert_eq!(recover(&client, db, job).await.unwrap(), None);
    let sends = client.sends.lock().unwrap().len();
    sends
}

/// A stage of an earlier process with a saved reply.
async fn saved_by_an_earlier_process(db: &ContextDb, job: &Job) -> String {
    let saved = reserved(db, job).await;
    set_state(db, &saved.stage, "sending");
    journal_reply(db, job, &saved.stage);
    from_earlier_process(db, &saved.stage);
    saved.stage
}

/// The process ended while it worked on the saved decisions of `facts`.
fn ended_working_on(db: &ContextDb, stage: &str, facts: &[i64]) {
    update(db, stage, |request| request["factsInWork"] = json!(facts));
}

fn age(db: &ContextDb, stage: &str, by_ms: i64) {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at = started_at - ?2 WHERE stage_key = ?1",
            params![stage, by_ms],
        )
    })
    .unwrap();
}

const HOUR_MS: i64 = 60 * 60 * 1000;
const STORED_SEND: &str = "the-previous-send";

/// Stage an unanswered send with a recorded ID that same-process recovery can revisit.
async fn unanswered(
    db: &ContextDb,
    job: &Job,
    stage_age: i64,
    publication_age: Option<i64>,
    first_turn_age: Option<i64>,
) -> String {
    let stage = reserved(db, job).await.stage;
    set_state(db, &stage, "sending");
    assert!(record_transport(db, &stage, STORED_SEND, None));
    let now = crate::memory_writes::now_ms();
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at = ?2 WHERE stage_key = ?1",
            params![stage, now - stage_age],
        )?;
        conn.execute(
            "UPDATE memory_publications SET committed_at = ?2 WHERE publication_id = ?1",
            params![job.continuation.publication_id, publication_age.map(|age| now - age)],
        )?;
        if let Some(age) = first_turn_age {
            conn.execute(
                "INSERT INTO memory_stage_attempts
                    (stage_key, project_path, publication_id, run_attempt, stage, session_id, harness,
                     child_session_id, carrier, state, request_json, started_at)
                 SELECT 'first-turn', project_path, publication_id, 1, 'turn_one', session_id, harness,
                        child_session_id, carrier, 'published', '{}', ?2
                 FROM memory_stage_attempts WHERE stage_key = ?1",
                params![stage, now - age],
            )?;
        }
        Ok(())
    })
    .unwrap();
    stage
}

async fn assert_abandoned(db: &ContextDb, job: &Job, stage: &str, reason: &str) {
    let client = Client::new(vec![active()], vec![reply()]);
    assert_eq!(recover(&client, db, job).await.unwrap(), None);
    assert!(
        client.sends.lock().unwrap().is_empty(),
        "recovery resent the stage"
    );
    assert_eq!(row(db, stage).state, "expired");
    assert_eq!(fact_states(db), vec![("retryable".into(), 1); 2]);
    let reasons = db
        .with_connection(|conn| {
            conn.prepare("SELECT reason FROM memory_pending_facts ORDER BY id")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(reasons, [reason; 2]);
}

#[tokio::test]
async fn turn_two_reattach_does_not_resend_after_a_day() {
    let (_dir, db, job) = store_with_candidates();
    let age = 24 * HOUR_MS + 1;
    let stage = unanswered(&db, &job, age, Some(age), None).await;
    assert_abandoned(&db, &job, &stage, "too_old").await;
}

#[tokio::test]
async fn turn_two_reattach_resends_to_a_child_less_than_a_day_old() {
    let (_dir, db, job) = store_with_candidates();
    let age = 24 * HOUR_MS - 60 * 1000;
    let stage = unanswered(&db, &job, age, Some(age), None).await;
    let client = Client::new(vec![active()], vec![reply()]);
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0, job.continuation.child);
    assert_eq!(sends[0].1.send_id, STORED_SEND);
    assert_eq!(row(&db, &stage).state, "resolved");
}

/// A restored runner can answer that it can't tell whether the send ran. The
/// facts stay with it for as many visits as after a lost answer.
#[tokio::test]
async fn turn_two_reattach_does_not_take_an_unknowable_send_for_an_unsent_one() {
    let (_dir, db, job) = store_with_candidates();
    let age = HOUR_MS;
    let stage = unanswered(&db, &job, age, Some(age), None).await;
    for visit in 1..=UNKNOWN_MAX_VISITS {
        let mut client = Client::new(vec![active()], vec![reply()]);
        client.refuse_first = Some(crate::replaced_outcome_tests::of_a_send());
        assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].1.send_id, STORED_SEND);
        if visit < UNKNOWN_MAX_VISITS {
            assert_eq!(row(&db, &stage).state, "sending", "visit {visit}");
            assert_eq!(fact_states(&db), vec![("in_flight".into(), 0); 2]);
        }
    }
    assert_eq!(row(&db, &stage).state, "expired");
    assert_eq!(fact_states(&db), vec![("retryable".into(), 1); 2]);
}

#[tokio::test]
async fn turn_two_reattach_counts_from_turn_one_not_the_later_stage() {
    let (_dir, db, job) = store_with_candidates();
    let stage = unanswered(
        &db,
        &job,
        23 * HOUR_MS,
        Some(24 * HOUR_MS - 60 * 1000),
        Some(25 * HOUR_MS),
    )
    .await;
    assert_abandoned(&db, &job, &stage, "too_old").await;
}

#[tokio::test]
async fn turn_two_reattach_does_not_resend_without_the_childs_age() {
    let (_dir, db, job) = store_with_candidates();
    let stage = unanswered(&db, &job, HOUR_MS, None, None).await;
    assert_abandoned(&db, &job, &stage, "child_age_unknown").await;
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
    /// The startup transaction fails after releasing fact 1.
    MidReleaseAtRestart,
}

#[tokio::test]
async fn restart_releases_the_facts_still_held_at_each_crash_boundary() {
    use Boundary::*;
    for boundary in [
        BeforeReservation,
        AfterReservation,
        AfterSendRecorded,
        AfterDelivery,
        AfterReplyJournaled,
        MidApplyInEarlierProcess,
        MidReleaseAtRestart,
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
                if matches!(boundary, AfterReplyJournaled | MidReleaseAtRestart) {
                    set_state(&db, &saved.stage, "sending");
                }
                if boundary == AfterReplyJournaled {
                    journal_reply(&db, &job, &saved.stage);
                }
                Some(saved.stage)
            }
        };
        if let Some(stage) = &stage {
            from_earlier_process(&db, stage);
        }
        if boundary == MidReleaseAtRestart {
            let restarting = ContextDb::open(&db.path).unwrap();
            crash_on_fact_two(&restarting, true);
            let error = restart_with(restarting)
                .err()
                .expect("a failed release cannot serve");
            assert!(
                error.contains("turn-two stages could not be released"),
                "{error}"
            );
            let stage = stage.as_deref().unwrap();
            assert_eq!(
                row(&db, stage).state,
                "sending",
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
            AfterReservation | AfterSendRecorded | AfterDelivery | MidReleaseAtRestart => {
                assert_eq!(
                    row(&db, stage.as_deref().unwrap()).state,
                    RELEASED_AT_RESTART,
                    "{boundary:?}"
                );
                assert_eq!(
                    fact_states(&db),
                    [("retryable".into(), 0), ("retryable".into(), 0)],
                    "{boundary:?}"
                );
                assert_eq!(memories(&db), before, "{boundary:?}");
            }
            AfterReplyJournaled => {
                assert_eq!(row(&db, stage.as_deref().unwrap()).state, "replied");
                assert_eq!(
                    fact_states(&db),
                    [("in_flight".into(), 0), ("in_flight".into(), 0)]
                );
                assert_eq!(memories(&db), before);
            }
            MidApplyInEarlierProcess => {
                assert_eq!(row(&db, stage.as_deref().unwrap()).state, "replied");
                assert_eq!(
                    fact_states(&db),
                    [("applied".into(), 0), ("in_flight".into(), 0)]
                );
                assert_eq!(memories(&db), before + 1);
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
        if matches!(boundary, AfterReplyJournaled | MidApplyInEarlierProcess) {
            assert_eq!(
                live_again(&db, &job).await,
                0,
                "{boundary:?}: the reply was asked for again"
            );
            assert_eq!(row(&db, stage.as_deref().unwrap()).state, "resolved");
            assert_eq!(
                fact_states(&db),
                [("applied".into(), 0), ("applied".into(), 0)],
                "{boundary:?}"
            );
            assert_eq!(memories(&db), before + 2, "{boundary:?}");
        }
    }
}

#[tokio::test]
async fn a_saved_reply_of_another_pack_is_released_by_its_chat_not_applied() {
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
    assert_eq!(row(&db, &saved.stage).state, "replied");
    assert_eq!(live_again(&db, &job).await, 0);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_ON_PACK_CHANGE);
    // As for a reply that arrives now, a changed pack spends an attempt.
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
    assert_eq!(fact_states(&db), vec![("retryable".into(), 0); 2]);
}

#[tokio::test]
async fn restart_does_not_leave_earlier_process_facts_reserved_after_a_busy_write() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    from_earlier_process(&db, &saved.stage);
    let restarting = ContextDb::open(&db.path).unwrap();

    let (release, wait) = std::sync::mpsc::channel();
    let writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let writer = std::thread::spawn(move || {
        wait.recv().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        writer.execute_batch("ROLLBACK").unwrap();
    });
    release.send(()).unwrap();
    let result = restart_with(restarting);
    writer.join().unwrap();
    let module = result.unwrap();

    assert_no_runner_call(&module);
    let client = module.runner_client();
    assert_eq!(recover(client, &db, &job).await.unwrap(), None);
    assert_no_runner_call(&module);
    assert_eq!(fact_states(&db), vec![("retryable".into(), 0); 2]);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
}

#[tokio::test]
async fn startup_cannot_serve_when_the_store_outlasts_its_busy_budget() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    from_earlier_process(&db, &saved.stage);
    let restarting = ContextDb::open(&db.path).unwrap();
    let writer = Connection::open(&db.path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();

    let start = std::time::Instant::now();
    let error = crate::start::start_with_busy_limit::<Client>(
        restarting,
        &db.path,
        false,
        |_, _| panic!("a locked store cannot serve"),
        Duration::from_millis(100),
    )
    .err()
    .expect("a locked store must fail startup");
    assert!(start.elapsed() >= Duration::from_millis(90), "{error}"); // timing-ok: SQLite's busy handler waits on its own real clock, not Tokio's clock.
    assert!(error.contains("the module does not serve"), "{error}");
    assert_eq!(fact_states(&db), vec![("in_flight".into(), 0); 2]);
    writer.execute_batch("ROLLBACK").unwrap();
    assert_no_runner_call(&restart(&db));
    assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
}

/// Restarts lose no fact, however often they happen in ordinary use. But a
/// fact that ends the process each time it is sent must reach an end too.
#[tokio::test]
async fn a_facts_first_restarts_are_free_and_later_ones_spend_its_attempts() {
    let (_dir, db, job) = store_with_candidates();
    for restarts in 1..=FREE_RESTARTS + MAX_STAGE2_ATTEMPTS {
        // After the first restart, a new publication lets the interrupted facts ride along.
        let next = if restarts == 1 {
            job.clone()
        } else {
            next_publication(&db, &job, restarts).0
        };
        let saved = reserved(&db, &next).await;
        from_earlier_process(&db, &saved.stage);
        assert_no_runner_call(&restart(&db));
        assert_eq!(row(&db, &saved.stage).state, RELEASED_AT_RESTART);
        let attempts = (restarts - FREE_RESTARTS).max(0);
        let state = if attempts < MAX_STAGE2_ATTEMPTS {
            "retryable"
        } else {
            "decided_pending"
        };
        assert_eq!(
            fact_states(&db)[..2],
            vec![(state.into(), attempts); 2],
            "restart {restarts}"
        );
    }
    assert!(turn_facts(&db, &job).unwrap().is_empty());
}

/// A saved reply that is taken up but never finished counts the same way: it
/// is kept for its chat, and each process that took it up and ended is one
/// interruption of the facts it still holds.
#[tokio::test]
async fn a_saved_reply_taken_up_again_and_again_spends_its_facts_attempts() {
    let (_dir, db, job) = store_with_candidates();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    for taken in 0..FREE_RESTARTS {
        restart(&db);
        assert_eq!(
            fact_states(&db),
            vec![("in_flight".into(), 0); 2],
            "taken up {taken} times"
        );
        assert!(take_up(&db, &stage, &row(&db, &stage)).unwrap());
        from_earlier_process(&db, &stage);
    }
    restart(&db);
    assert_eq!(fact_states(&db), vec![("retryable".into(), 1); 2]);
}

/// A fact whose own decision ends the process: each time, it alone spends an
/// attempt, the reply still serves the other fact, and it ends pending.
#[tokio::test]
async fn a_fact_that_ends_the_process_spends_its_own_attempts_only() {
    let (_dir, db, job) = store_with_candidates();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    ended_working_on(&db, &stage, &[2]);
    restart(&db);
    assert_eq!(
        fact_states(&db),
        [("in_flight".into(), 0), ("retryable".into(), 1)]
    );
    let settled = snapshot(&db);
    restart(&db);
    assert_eq!(snapshot(&db), settled, "a second restart charged it again");
    assert_eq!(live_again(&db, &job).await, 0);
    assert_eq!(row(&db, &stage).state, "resolved");
    assert_eq!(
        fact_states(&db),
        [("applied".into(), 0), ("retryable".into(), 1)]
    );

    for attempts in 2..=MAX_STAGE2_ATTEMPTS {
        let (next, new_fact) = next_publication(&db, &job, attempts);
        let stage = saved_by_an_earlier_process(&db, &next).await;
        // The earlier process finished the new fact before it died on fact 2.
        assert_eq!(
            db.with_connection(|conn| conn.execute(
                "UPDATE memory_pending_facts SET state = 'applied', reserved_stage_key = NULL
             WHERE id = ?1 AND state = 'in_flight' AND reserved_stage_key = ?2",
                params![new_fact, stage],
            ))
            .unwrap(),
            1
        );
        ended_working_on(&db, &stage, &[2]);
        restart(&db);
        // Nobody is left for the reply to serve.
        assert_eq!(row(&db, &stage).state, RELEASED_AT_RESTART);
        assert_eq!(fact_states(&db)[1].1, attempts);
    }
    assert_eq!(
        fact_states(&db)[1],
        ("decided_pending".into(), MAX_STAGE2_ATTEMPTS)
    );
    assert!(turn_facts(&db, &job).unwrap().is_empty());
}

/// The stage names the facts in work before each step that could end the
/// process, and none once the reply is settled.
#[tokio::test]
async fn a_saved_reply_names_the_facts_in_work_step_by_step() {
    let (_dir, db, job) = store_with_candidates();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TEMP TABLE work_seen(step INTEGER PRIMARY KEY, facts TEXT);
             CREATE TEMP TRIGGER see_noted AFTER UPDATE OF request_json ON memory_stage_attempts
             WHEN NEW.state = 'replied'
             BEGIN INSERT INTO work_seen(facts)
                 VALUES ('noted ' || COALESCE(json_extract(NEW.request_json, '$.factsInWork'), '-')); END;
             CREATE TEMP TRIGGER see_applied AFTER UPDATE OF state ON memory_pending_facts
             WHEN NEW.state = 'applied'
             BEGIN INSERT INTO work_seen(facts) VALUES ('applied ' || NEW.id); END;",
        )
    })
    .unwrap();
    assert_eq!(live_again(&db, &job).await, 0);
    let seen: Vec<String> = db
        .with_connection(|conn| {
            conn.prepare("SELECT facts FROM work_seen ORDER BY step")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(
        seen,
        [
            "noted -",
            "noted [1,2]",
            "noted [1]",
            "applied 1",
            "noted [2]",
            "applied 2"
        ]
    );
    let settled = row(&db, &stage);
    assert_eq!(settled.state, "resolved");
    assert!(settled.request.get("factsInWork").is_none());
}

/// The chat stayed away: its facts go back for the project's other chats,
/// without a charge, from the module's upkeep and from a module start alike.
#[tokio::test]
async fn a_saved_reply_whose_chat_stays_away_lets_its_facts_go_after_a_day() {
    for at_start in [false, true] {
        let (_dir, db, job) = store_with_candidates();
        let stage = saved_by_an_earlier_process(&db, &job).await;
        let release = || {
            if at_start {
                restart(&db);
            } else {
                release_unclaimed(&db).unwrap();
            }
        };
        age(&db, &stage, UNREACHABLE_MAX_AGE_MS - HOUR_MS);
        release();
        assert_eq!(row(&db, &stage).state, "replied");
        assert_eq!(fact_states(&db), vec![("in_flight".into(), 0); 2]);
        age(&db, &stage, HOUR_MS);
        release();
        assert_eq!(row(&db, &stage).state, "expired", "at start: {at_start}");
        assert_eq!(fact_states(&db), vec![("retryable".into(), 0); 2]);
        assert_eq!(turn_facts(&db, &job).unwrap().len(), 2);
    }
}

/// A module start charges the fact it ended on. Upkeep passes over a reply
/// that still waits for its chat, so it can't charge a second time.
#[tokio::test]
async fn upkeep_charges_nothing_for_a_reply_that_still_waits() {
    let (_dir, db, job) = store_with_candidates();
    let facts: Vec<_> = turn_facts(&db, &job)
        .unwrap()
        .iter()
        .map(|f| f.id)
        .collect();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    ended_working_on(&db, &stage, &facts[..1]);
    let before = snapshot(&db);
    release_unclaimed(&db).unwrap();
    assert_eq!(snapshot(&db), before);
    restart(&db);
    assert_ne!(snapshot(&db), before, "a start does charge it");
}

/// A module start releases such a reply. One that is there all the same can't
/// be checked against the memory pack it was sent under, so it is not applied.
#[tokio::test]
async fn a_saved_reply_without_its_packs_digest_is_not_applied() {
    let (_dir, db, job) = store_with_candidates();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    update(&db, &stage, |request| {
        request.as_object_mut().unwrap().remove(PACK_DIGEST);
    });
    let before = snapshot(&db);
    let client = Client::new(vec![active()], vec![reply()]);
    recover_live(&client, &db, &job, Arc::default(), Live::default()).await;
    assert_eq!(snapshot(&db), before);
}

/// Upkeep leaves the stages this process works on alone, whatever their age.
#[tokio::test]
async fn upkeep_does_not_release_a_stage_of_this_process() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    journal_reply(&db, &job, &saved.stage);
    age(&db, &saved.stage, 2 * UNREACHABLE_MAX_AGE_MS);
    release_unclaimed(&db).unwrap();
    assert_eq!(row(&db, &saved.stage).state, "replied");
}

/// Right after a start a chat's memory pack is not read yet. A reply sent
/// under a known pack waits for it instead of counting as another pack's.
#[tokio::test]
async fn a_saved_reply_waits_until_its_chats_pack_is_known() {
    let (_dir, db, mut job) = store_with_candidates();
    let context = coding_choice();
    job.authority = crate::memory_levels::Authority::from_context(&context);
    let known = Live::default();
    known.update(&context, job.authority.as_ref());
    let stage = LIVE_PACK
        .scope(known.clone(), saved_by_an_earlier_process(&db, &job))
        .await;
    assert!(row(&db, &stage).request[READER_DIGEST].is_string());
    restart(&db);

    let held = snapshot(&db);
    let recovered = |live: Live| {
        let (db, job) = (&db, &job);
        async move {
            let client = Client::new(vec![active()], vec![reply()]);
            let outcome = recover_live(&client, db, job, Arc::default(), live).await;
            assert_eq!(outcome, Outcome::Recovered);
            assert!(client.sends.lock().unwrap().is_empty());
        }
    };
    let saved_for = |owner: &SessionRef, live: &Live| {
        saved_reply(
            &db,
            owner,
            &job.project,
            None,
            live,
            job.continuation.prompts.clone(),
            false,
        )
        .unwrap()
    };
    let saved = |live: &Live| saved_for(&job.owner, live);
    let unread = Live::default();
    assert!(matches!(saved(&unread), SavedReply::Waiting));
    recovered(unread).await;
    assert_eq!(snapshot(&db), held);

    let other = SessionRef::new(&job.owner.runner, &job.owner.harness, "another-chat");
    assert!(matches!(saved_for(&other, &known), SavedReply::Nothing));
    let SavedReply::Ready(continuation) = saved(&known) else {
        panic!("the reply is ready once the pack is known");
    };
    assert_eq!(continuation.publication_id, job.continuation.publication_id);
    assert_eq!(continuation.child.session, job.continuation.child.session);
    recovered(known.clone()).await;
    assert_eq!(row(&db, &stage).state, "resolved");
    assert_eq!(fact_states(&db), vec![("applied".into(), 0); 2]);
    assert!(matches!(saved(&known), SavedReply::Nothing));
}

#[tokio::test]
async fn restart_logs_retryable_facts_separately_from_capped_facts() {
    let (_dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_pending_facts SET fact_attempts = ?1 WHERE id = 2",
            [MAX_STAGE2_ATTEMPTS - 1],
        )
    })
    .unwrap();
    let stage = saved_by_an_earlier_process(&db, &job).await;
    ended_working_on(&db, &stage, &[1, 2]);
    let capture = crate::test_log::capture();
    assert_no_runner_call(&restart(&db));
    assert_eq!(
        fact_states(&db),
        [
            ("retryable".into(), 1),
            ("decided_pending".into(), MAX_STAGE2_ATTEMPTS),
        ]
    );
    let log = capture.text();
    assert!(
        log.lines().any(|line| line.contains("released held facts")
            && line.contains(RELEASED_AT_RESTART)
            && line.contains("retryable_facts=1")
            && line.contains("capped_facts=1")),
        "{log}"
    );
}

#[tokio::test]
async fn a_saved_reply_respects_the_projects_disabled_auto_promotion() {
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

    let module = crate::start::start(
        ContextDb::open(&db.path).unwrap(),
        &db.path,
        false,
        |db, journal| {
            crate::module::Module::with_journal(
                Client::new(vec![active()], vec![]),
                config,
                Some(db),
                None,
                journal,
                false,
            )
        },
    )
    .unwrap();

    assert_no_runner_call(&module);
    assert_eq!(live_again(&db, &job).await, 0);
    assert_eq!(memories(&db), before);
    assert_eq!(row(&db, &saved.stage).state, "resolved");
    assert_eq!(fact_states(&db), vec![("decided_pending".into(), 0); 2]);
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

#[tokio::test(start_paused = true)]
async fn a_reattached_turn_two_releases_on_reader_change_before_journaling_the_reply() {
    let (_dir, db, job) = store_with_candidates();
    let saved = reserved(&db, &job).await;
    set_state(&db, &saved.stage, "sending");
    let live = Live::default();
    let mut client = Client::new(vec![active()], vec![reply()]);
    client.hold_result = true;
    let mut reattach = Box::pin(LIVE_PACK.scope(live.clone(), recover(&client, &db, &job)));
    tokio::select! {
        () = client.read_started.notified() => {},
        result = &mut reattach => panic!("the reattached send must be waiting for its reply: {result:?}"),
    }
    let context = coding_choice();
    live.update(
        &context,
        crate::memory_levels::Authority::from_context(&context).as_ref(),
    );
    client.result_release.notify_one();
    assert_eq!(reattach.await.unwrap(), None);

    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(row(&db, &saved.stage).state, RELEASED_ON_PACK_CHANGE);
    assert!(row(&db, &saved.stage).reply.is_none());
    assert_eq!(fact_states(&db), vec![("retryable".into(), 1); 2]);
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
