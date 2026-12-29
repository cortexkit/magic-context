use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use cortexkit_role_compaction::read::{Head, ReadPage};
use mc_ports::own_app::{test_support::Owner, OwnApp, Target};
use serde_json::{json, Value};

use super::{
    tests::{as_earlier_process, entries, following, job, publish, store},
    *,
};
use crate::summary::two_pass::turn_two;

fn choice() -> Value {
    json!({"result":{"choice":{
        "provider":"anthropic","model":"claude-haiku-5-5","sign_in":"fixture/account:one",
        "context":400_000,"output":32_000,"source":"configured"
    }}})
}

fn transcript() -> ReadPage {
    ReadPage::new(entries("the parser example"), Head::new())
}

fn app(owner: &Arc<Owner>, job: &Request) -> OwnApp<Owner> {
    OwnApp::new(
        owner.clone(),
        Target::Chat(job.session.clone()),
        crate::routing::SUMMARY_CONSUMER,
    )
}

fn turn_two_job(job: &Request, summary: Summarized) -> turn_two::Job {
    turn_two::Job {
        owner: job.session.clone(),
        project: job.project.clone().unwrap(),
        project_root: None,
        continuation: summary.continuation.unwrap(),
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    }
}

fn scripted_summary(running: Arc<AtomicBool>, reading: Arc<tokio::sync::Notify>) -> Arc<Owner> {
    let mut replies = HashMap::new();
    Arc::new(Owner::new(move |method, params| {
        let task = || params["task_id"].as_str().unwrap();
        Ok(match method {
            "personal.task_model" => choice(),
            "personal.task_run" => {
                let messages = params["messages"].as_array().unwrap();
                let prompt = messages.last().unwrap()["text"].as_str().unwrap();
                let text = if messages.len() == 1 {
                    let summary = mc_mock_runner::child::summarize(prompt);
                    mc_mock_runner::child::turn_one_reply(&summary.replace("</output>",
                        "<facts><PROJECT_RULES>\n* [at_compartment=1 messages=2-2] Check the parser.\n</PROJECT_RULES></facts></output>"))
                } else {
                    let decisions = mc_mock_runner::child::facts_of(prompt).into_iter().map(|(id, _)|
                        format!(r#"{{"fact_id":{id},"action":"abstain","check":"no memory matches"}}"#)).collect::<Vec<_>>();
                    mc_mock_runner::child::turn_two_reply(&decisions)
                };
                assert!(replies.insert(task().to_owned(), text).is_none(), "a paid question was resent");
                json!({"result":{"task_id":task(),"state":"running"}})
            }
            "personal.task_result" => {
                reading.notify_one();
                if running.load(Ordering::Relaxed) {
                    json!({"result":{"task_id":task(),"state":"running"}})
                } else {
                    json!({"result":{"task_id":task(),"state":"done","text":replies[task()],"cut":false,
                        "usage":{"input":100,"output":30,"cache_read":40,"cache_write":20}}})
                }
            }
            "personal.task_end" => json!({"result":{"ended":true}}),
            _ => panic!("unexpected call {method}"),
        })
    }).with_transcript(transcript()))
}

#[tokio::test(start_paused = true)]
async fn both_summary_turns_share_exact_texts_and_end_after_the_reply_is_saved() {
    let (_dir, db) = store();
    let owner = scripted_summary(Arc::default(), Arc::default());
    let job = job();
    let app = app(&owner, &job);
    let summary = run::run_tracked(&app, Some(&db), &job, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.publication.as_ref().unwrap().candidates.len(), 1);
    assert!(!owner
        .calls()
        .iter()
        .any(|(method, _)| method == "personal.task_end"));
    publish(&db, &job, &summary);
    assert_eq!(
        turn_two::run(&app, &db, &turn_two_job(&job, summary)).await,
        turn_two::Outcome::Resolved
    );
    let calls = owner.calls();
    assert_eq!(
        calls
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        [
            "personal.task_model",
            "personal.task_run",
            "personal.task_result",
            "personal.task_run",
            "personal.task_result",
            "personal.task_end",
        ]
    );
    let first = &calls[1].1;
    let second = &calls[3].1;
    assert_eq!(first["conversation"], second["conversation"]);
    assert_eq!(first["entry"], second["entry"]);
    assert_eq!(first["system"], second["system"]);
    assert_eq!(first["messages"][0], second["messages"][0]);
    assert_eq!(second["messages"][1]["role"], "assistant");
    let mut original =
        mc_mock_runner::child::summarize(first["messages"][0]["text"].as_str().unwrap());
    original = original.replace("</output>",
        "<facts><PROJECT_RULES>\n* [at_compartment=1 messages=2-2] Check the parser.\n</PROJECT_RULES></facts></output>");
    assert_eq!(
        second["messages"][1]["text"],
        mc_mock_runner::child::turn_one_reply(&original)
    );
    assert_ne!(first["task_id"], second["task_id"]);
    assert_eq!(first["max_output_tokens"], 32_000);
}

#[tokio::test(start_paused = true)]
async fn a_restart_follows_the_original_app_task_then_hands_back_unasked_facts() {
    let (_dir, db) = store();
    let running = Arc::new(AtomicBool::new(true));
    let reading = Arc::new(tokio::sync::Notify::new());
    let owner = scripted_summary(running.clone(), reading.clone());
    let job = job();
    {
        let app = app(&owner, &job);
        tokio::select! {
            biased;
            () = reading.notified() => {},
            result = run::run_tracked(&app, Some(&db), &job, None) => panic!("the run didn't wait: {result:?}"),
        }
    }
    as_earlier_process(&db);
    let following = following(&db, &job).expect("the first turn was recorded");
    running.store(false, Ordering::Relaxed);
    let app = app(&owner, &job);
    let summary = run::run_tracked(&app, Some(&db), &following, None)
        .await
        .unwrap()
        .unwrap();
    publish(&db, &job, &summary);
    let turn_two::Outcome::AccountWait(wait) =
        turn_two::run(&app, &db, &turn_two_job(&job, summary)).await
    else {
        panic!("the restarted conversation accepted another question");
    };
    assert_eq!(wait.code, mc_ports::own_app::NEVER_STARTED);
    let attempts: Vec<(String, i64)> = db.with_connection(|conn| {
        let mut query = conn
            .prepare("SELECT state, fact_attempts FROM memory_pending_facts")
            .unwrap();
        query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    });
    assert_eq!(attempts, [("retryable".into(), 0)]);
    let calls = owner.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "personal.task_run")
            .count(),
        1
    );
    let task = &calls[1].1["task_id"];
    for (method, params) in &calls[2..] {
        if method == "personal.task_result" {
            assert_eq!(&params["task_id"], task);
        }
    }
}

fn failing_summary(code: &'static str, started: &'static str) -> Arc<Owner> {
    Arc::new(Owner::new(move |method, params| Ok(match method {
        "personal.task_model" if params["tried"].as_array().unwrap().is_empty() => choice(),
        "personal.task_model" => json!({"result":{"none":{"code":"tried_out","message":"no more accounts","retryable":false}}}),
        "personal.task_run" if code == "task_id_reuse" => json!({"code":code,"message":"wrong content for task"}),
        "personal.task_run" => json!({"result":{"task_id":params["task_id"],"state":"running"}}),
        "personal.task_result" => json!({"result":{"task_id":params["task_id"],"state":"failed",
            "code":code,"started":started,"message":"fixture failure","retry_after_ms":90_000}}),
        "personal.task_end" => json!({"result":{"ended":true}}),
        _ => panic!("unexpected call {method}"),
    })).with_transcript(transcript()))
}

#[tokio::test(start_paused = true)]
async fn overload_retries_twice_and_only_then_excludes_the_entry() {
    let owner = failing_summary("overloaded", "no");
    let job = job();
    let app = app(&owner, &job);
    let before = tokio::time::Instant::now();
    assert!(matches!(
        run::run_tracked(&app, None, &job, None).await,
        Err(SummaryError::Failed(_))
    ));
    // Both pauses must happen. Sampled backoffs would use different jitter
    // from the sleeps in the run; their documented bounds don't depend on it.
    assert!(before.elapsed() >= std::time::Duration::from_secs(8));
    let all = owner.calls();
    let ids = all
        .iter()
        .filter(|(method, _)| method == "personal.task_run")
        .map(|(_, params)| params["task_id"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), 3);
    assert_eq!(
        all.last().unwrap().1["tried"][0]["sign_in"],
        "fixture/account:one"
    );
}

#[tokio::test(start_paused = true)]
async fn a_disappearing_entry_is_reselected_at_most_three_times_without_exclusion() {
    let owner = failing_summary("model_unavailable_now", "no");
    let job = job();
    let app = app(&owner, &job);
    assert!(matches!(run::run_tracked(&app, None, &job, None).await,
        Err(SummaryError::NeverRan(wait)) if wait.code == "model_unavailable_now"));
    let all = owner.calls();
    let model: Vec<_> = all
        .iter()
        .filter(|(method, _)| method == "personal.task_model")
        .collect();
    assert_eq!(model.len(), 4);
    assert!(model.iter().all(|(_, params)| params["tried"] == json!([])));
}

#[tokio::test(start_paused = true)]
async fn a_known_failure_can_run_the_same_range_later_with_a_new_task_id() {
    let owner = failing_summary("failed", "maybe");
    let job = job();
    for _ in 0..2 {
        assert!(run::run_tracked(&app(&owner, &job), None, &job, None)
            .await
            .is_err());
    }
    let all = owner.calls();
    let sends: Vec<_> = all
        .iter()
        .filter(|(method, _)| method == "personal.task_run")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0]["task_id"], sends[1]["task_id"]);
    assert_eq!(sends[0]["messages"], sends[1]["messages"]);
    assert_eq!(sends[0]["entry"], sends[1]["entry"]);
}

#[tokio::test(start_paused = true)]
async fn task_id_reuse_fails_without_a_second_send_or_selection() {
    let owner = failing_summary("task_id_reuse", "no");
    let job = job();
    assert!(run::run_tracked(&app(&owner, &job), None, &job, None)
        .await
        .is_err());
    let calls = owner.calls();
    assert_eq!(
        calls
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        ["personal.task_model", "personal.task_run"]
    );
}

#[tokio::test(start_paused = true)]
async fn account_limits_and_sign_in_skip_only_the_exact_entry_and_keep_the_wait() {
    for code in ["limit", "sign_in"] {
        let owner = failing_summary(code, "no");
        let job = job();
        let Err(SummaryError::AccountWait(wait)) =
            run::run_tracked(&app(&owner, &job), None, &job, None).await
        else {
            panic!("the app's account wait was not kept: {code}");
        };
        assert_eq!(wait.code, code);
        assert_eq!(wait.until_ms - wait.at_ms, 90_000);
        assert_eq!(wait.own_app_message(), Some("fixture failure"));
        let calls = owner.calls();
        assert_eq!(
            calls.last().unwrap().1["tried"][0]["sign_in"],
            "fixture/account:one"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_task_is_not_reasked_after_the_loss_is_recorded() {
    let (_dir, db) = store();
    let owner = failing_summary("unknown_task", "maybe");
    let job = job();
    assert!(matches!(
        run::run_tracked(&app(&owner, &job), Some(&db), &job, None).await,
        Err(SummaryError::OutcomeUnknown(_))
    ));
    assert!(matches!(
        payer_gate(&db, &job.session),
        Some(Gate::Lost { .. })
    ));
    assert_eq!(
        owner
            .calls()
            .iter()
            .filter(|(method, _)| method == "personal.task_run")
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn app_cancellation_does_not_count_as_a_model_failure_or_choose_another_entry() {
    let owner = failing_summary("ended", "maybe");
    let job = job();
    assert!(run::run_tracked(&app(&owner, &job), None, &job, None)
        .await
        .unwrap_err()
        .is_stopped());
    let calls = owner.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "personal.task_model")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == "personal.task_run")
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn owner_unavailability_is_not_a_failed_attempt_and_lasting_waits_have_no_timer() {
    for (code, lasting) in [
        ("app_closed", true),
        ("routing_unavailable", false),
        ("inventory_incomplete", false),
        ("cost_unknown", true),
        ("not_runnable", true),
        ("unknown_chat", true),
    ] {
        let owner = Arc::new(Owner::new(move |method, _| {
            assert_eq!(method, "personal.task_model");
            Ok(json!({"result":{"none":{"code":code,"retryable":!lasting,"message":"fixture refusal"}}}))
        }).with_transcript(transcript()));
        let mut job = job();
        job.session.harness = "opencode2".into();
        let Err(SummaryError::NeverRan(wait)) =
            run::run_tracked(&app(&owner, &job), None, &job, None).await
        else {
            panic!("the owner refusal {code} was not treated as an unsent wait");
        };
        assert_eq!(wait.code, code);
        assert_eq!(wait.until_ms == i64::MAX, lasting);
        if !lasting {
            assert_eq!(
                wait.until_ms - wait.at_ms,
                crate::summary::account_wait::MIN_WAIT_MS
            );
        }
        assert_eq!(
            wait.own_app_setup(),
            (lasting && code != "unknown_chat").then_some("opencode2")
        );
        if code == "app_closed" {
            assert_eq!(wait.own_app_notice(), Some("opencode2"));
            assert_eq!(
                wait.own_app_message(),
                Some("Waits until OpenCode is open again.")
            );
        }
        if code != "app_closed" {
            assert_eq!(wait.own_app_notice(), None);
        }
        assert_eq!(owner.calls().len(), 1);
    }
}

#[tokio::test]
async fn an_old_app_that_does_not_serve_task_model_waits_for_setup() {
    let owner = Arc::new(
        Owner::new(|method, _| {
            assert_eq!(method, "personal.task_model");
            Err(crate::client::ClientError::refused(
                "unknown_method",
                "Unknown method",
            ))
        })
        .with_transcript(transcript()),
    );
    let mut job = job();
    job.session.harness = "pi".into();
    let Err(SummaryError::NeverRan(wait)) =
        run::run_tracked(&app(&owner, &job), None, &job, None).await
    else {
        panic!("the old app did not leave an unsent wait");
    };
    assert_eq!(wait.own_app_setup(), Some("pi"));
    assert_eq!(wait.own_app_notice(), None);
    assert_eq!(wait.until_ms, i64::MAX);
    assert_eq!(owner.calls().len(), 1);
}
