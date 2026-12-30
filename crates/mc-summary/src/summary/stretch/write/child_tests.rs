use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{states, FinalMessage, RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{
    states as send_states, SendReply, SendRequest, REASON_HOST_REFUSED,
};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectRequest};
use serde_json::{json, Value};

use super::child::*;
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{self, Router};
use crate::search::background::Background;
use crate::summary::stretch::HistoryStretch;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_routing::{report::Outcome, select::SelectAnswer};

#[derive(Clone)]
enum Answer {
    Reply(String),
    SendError,
    HostRefused,
    Wait,
    Uncertain,
    Transient,
    /// Starts a run that a spending limit pauses.
    SpendLimited,
    RefuseSpend,
    SpentAtLimit,
}

struct Seen {
    child: SessionRef,
    request: SendRequest,
    attribution: Value,
}

#[derive(Default)]
struct Coverage {
    declared: bool,
    omit_echo_on_route: Option<usize>,
}

struct Client {
    db: Arc<ContextDb>,
    routes: usize,
    coverage: Coverage,
    /// The context window every route reports.
    window: u64,
    sends: Mutex<Vec<Seen>>,
    reports: Mutex<Vec<ReportRequest>>,
    selects: Mutex<Vec<SelectRequest>>,
    answers: Mutex<VecDeque<Answer>>,
    result: Mutex<Option<RunResult>>,
}

impl RunnerClient for Client {
    async fn decision_accounts_only(&self, runner: &SessionRef) -> Option<bool> {
        assert_eq!(runner.harness, "child-harness");
        Some(self.coverage.declared)
    }

    async fn child_on_spend_limit(&self, _: &Child) -> bool {
        self.coverage.declared
    }

    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        panic!("stretch writes do not read the raw transcript")
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        panic!("stretch writes do not publish views")
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        let attribution: String = self
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT body FROM attribution_facts WHERE fact_id = ?1",
                    [crate::attribution::fact_id(&child.session)],
                    |row| row.get(0),
                )
            })
            .expect("attribution is already present at each send");
        self.sends.lock().unwrap().push(Seen {
            child: child.session.clone(),
            request,
            attribution: serde_json::from_str(&attribution).unwrap(),
        });
        match self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra send")
        {
            Answer::Reply(text) => {
                let mut result = RunResult::new("run", states::COMPLETED);
                // A terminal reply without usage can still fail validation.
                result.final_message = Some(FinalMessage {
                    ordinal: 1,
                    mid: "answer".into(),
                    text,
                });
                *self.result.lock().unwrap() = Some(result);
                let mut active = SendReply::new(states::ACTIVE);
                active.run_id = Some("run".into());
                Ok(active)
            }
            Answer::SendError => Err(ClientError::new("send failed")),
            Answer::HostRefused => {
                Ok(SendReply::new(send_states::NOT_DELIVERED).with_reason(REASON_HOST_REFUSED))
            }
            Answer::Wait => Err(ClientError::refused(
                "concurrency_full",
                "no account capacity",
            )),
            Answer::SpendLimited => {
                *self.result.lock().unwrap() = None;
                let mut active = SendReply::new(states::ACTIVE);
                active.run_id = Some("run".into());
                Ok(active)
            }
            Answer::RefuseSpend => Err(crate::summary::spend_limit_fixture::refused(
                crate::summary::account_wait::now_ms() + 60 * 60_000,
            )),
            Answer::SpentAtLimit => {
                let reset = crate::summary::account_wait::now_ms() + 60 * 60_000;
                *self.result.lock().unwrap() = Some(
                    crate::summary::spend_limit_fixture::stopped_step_at_limit(reset),
                );
                Ok(SendReply::new(states::ACTIVE).with_run_id("r1"))
            }
            Answer::Uncertain => Err(ClientError::unanswered("lost receipt")),
            Answer::Transient => Err(ClientError::refused("transient", "retry the send")),
        }
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let Some(result) = self.result.lock().unwrap().take() else {
            let reset = crate::summary::account_wait::now_ms() + 60 * 60_000;
            return Ok(crate::summary::spend_limit_fixture::paused(reset, None));
        };
        Ok(result)
    }
    async fn cancel_child_run(&self, _: &Child, _: &str) -> Result<bool, ClientError> {
        Ok(true)
    }
}

impl Router for Client {
    async fn cost_nothing_extra(&self) -> Option<bool> {
        Some(self.coverage.declared)
    }

    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        self.selects.lock().unwrap().push(request.clone());
        assert_eq!(request.consumer, "magic-context.summary");
        assert_eq!(request.harness.as_deref(), Some("child-harness"));
        let runners = request.runners.unwrap();
        assert_eq!(runners, ["runner"]);
        let excluded = request.exclude.unwrap_or_default();
        for i in 1..=self.routes {
            let route = RouteRef::new("test", format!("model-{i}"));
            if !excluded.contains(&route.route_key()) {
                let runner = RunnerRef::new(&runners[0], route.clone());
                let id = if request.cost.is_some() {
                    format!("covered-{i}")
                } else {
                    format!("decision-{i}")
                };
                let answer =
                    SelectAnswer::new(id, route, runner, self.window, 32_000, u64::MAX, "test");
                return Ok(match request.cost {
                    Some(cost) if self.coverage.omit_echo_on_route != Some(i) => {
                        answer.with_cost(cost)
                    }
                    _ => answer,
                });
            }
        }
        Err(routing::RouteError {
            code: "no_route".into(),
            message: "out of routes".into(),
            detail: None,
        })
    }

    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request);
    }
}

async fn write(
    routes: usize,
    answers: impl IntoIterator<Item = Answer>,
) -> (WriteOutcome, Client, tempfile::TempDir) {
    write_in(400_000, routes, answers).await
}

async fn write_in(
    window: u64,
    routes: usize,
    answers: impl IntoIterator<Item = Answer>,
) -> (WriteOutcome, Client, tempfile::TempDir) {
    write_stretch(window, routes, answers, false).await
}

async fn write_stretch(
    window: u64,
    routes: usize,
    answers: impl IntoIterator<Item = Answer>,
    rewrite: bool,
) -> (WriteOutcome, Client, tempfile::TempDir) {
    write_with_coverage(window, routes, answers, rewrite, Coverage::default()).await
}

async fn write_with_coverage(
    window: u64,
    routes: usize,
    answers: impl IntoIterator<Item = Answer>,
    rewrite: bool,
    coverage: Coverage,
) -> (WriteOutcome, Client, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (outcome, client) = write_on_db(db, window, routes, answers, rewrite, coverage).await;
    (outcome, client, dir)
}

async fn write_on_db(
    db: ContextDb,
    window: u64,
    routes: usize,
    answers: impl IntoIterator<Item = Answer>,
    rewrite: bool,
    coverage: Coverage,
) -> (WriteOutcome, Client) {
    let db = Arc::new(db);
    let client = Arc::new(Client {
        db: Arc::clone(&db),
        routes,
        coverage,
        window,
        answers: Mutex::new(answers.into_iter().collect()),
        sends: Mutex::new(Vec::new()),
        reports: Mutex::new(Vec::new()),
        selects: Mutex::new(Vec::new()),
        result: Mutex::new(None),
    });
    let writer = Background::new(client.clone(), db.path.clone(), db.message_index.clone());
    let owner = SessionRef::new("runner", "parent-harness", "owner");
    let stretch = HistoryStretch {
        stretch_index: 12,
        first_message: 5000,
        last_message: 6000,
        members: 2,
        forms: if rewrite {
            [Some("Old long".into()), None, None, Some("Old line".into())]
        } else {
            Default::default()
        },
        next_attempt_at: rewrite.then_some(1),
        ..HistoryStretch::default()
    };
    let request = Request {
        payer: &crate::client::Payer::Unnamed,
        owner: &owner,
        child_harness: Some("child-harness"),
        project_root: Some("/test"),
        project: Some("project"),
        agent_id: Some("agent"),
        keep_subagents: false,
        stretch: &stretch,
        input: "## 5000-6000 · importance 50 · Title\nText with a literal ⟦over⟧ marker.",
        deletion_fence: None,
    };
    let FinishedWrite { outcome, record } = run(
        client.as_ref(),
        &db,
        &request,
        Some(writer.historian_writer()),
    )
    .await;
    drop(record);
    assert_eq!(writer.historian_idle().await, Some(Ok(())));
    drop(writer);
    assert!(
        client.answers.lock().unwrap().is_empty(),
        "not all expected sends were made"
    );
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT COUNT(*) FROM memory_stage_attempts",
            [],
            |row| row.get::<_, i64>(0)
        ))
        .unwrap(),
        0
    );
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT COUNT(*) FROM memory_publications",
            [],
            |row| row.get::<_, i64>(0)
        ))
        .unwrap(),
        0
    );
    let client = Arc::into_inner(client).expect("no runner left after telemetry flush");
    (outcome, client)
}

#[tokio::test(start_paused = true)]
async fn the_day_writer_can_use_a_covered_sign_in_on_the_same_model() {
    let (outcome, client, _dir) = write_with_coverage(
        400_000,
        1,
        [Answer::RefuseSpend, forms("5000-6000", "title")],
        false,
        Coverage {
            declared: true,
            omit_echo_on_route: None,
        },
    )
    .await;
    assert!(matches!(outcome, WriteOutcome::Written(text) if text.model == "test/model-1"));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].child, sends[1].child);
    assert_eq!(
        sends[1].request.route_decision_id.as_deref(),
        Some("covered-1")
    );
}

#[tokio::test(start_paused = true)]
async fn a_stretch_first_selects_at_no_extra_cost_after_reopening_the_store() {
    let (outcome, client, dir) = write_with_coverage(
        400_000,
        1,
        [Answer::RefuseSpend],
        false,
        Coverage {
            declared: true,
            omit_echo_on_route: Some(1),
        },
    )
    .await;
    let WriteOutcome::SpendHold { until_ms } = outcome else {
        panic!("expected a spending wait");
    };
    // The limit starts anew an hour after the refusal, and the next try is then.
    let wait = until_ms - crate::summary::account_wait::now_ms();
    assert!((50 * 60_000..=60 * 60_000).contains(&wait), "{wait}");
    drop(client);
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    let (outcome, client) = write_on_db(
        db,
        400_000,
        1,
        [forms("5000-6000", "title")],
        false,
        Coverage {
            declared: true,
            omit_echo_on_route: None,
        },
    )
    .await;
    assert!(matches!(outcome, WriteOutcome::Written(_)));
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 1);
    assert_eq!(selects[0].cost, Some(routing::NOTHING_EXTRA));
}

#[tokio::test(start_paused = true)]
async fn tokens_from_a_stopped_day_writer_step_prevent_a_cost_switch() {
    let (_, client, _dir) = write_with_coverage(
        400_000,
        1,
        [Answer::SpentAtLimit],
        false,
        Coverage {
            declared: true,
            omit_echo_on_route: None,
        },
    )
    .await;
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 2);
    assert!(selects[1].cost.is_none());
    assert_eq!(selects[1].exclude.as_ref().unwrap(), &["test/model-1"]);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    let reports = client.reports.lock().unwrap();
    assert_eq!(reports[0].usage.as_ref().unwrap().input_tokens, Some(8000));
}

#[tokio::test(start_paused = true)]
async fn a_later_day_writer_selection_still_requires_the_cost_echo() {
    let (outcome, client, _dir) = write_with_coverage(
        400_000,
        2,
        [Answer::RefuseSpend, forms("5000-6001", "invalid")],
        false,
        Coverage {
            declared: true,
            omit_echo_on_route: Some(2),
        },
    )
    .await;
    assert!(matches!(outcome, WriteOutcome::FailedAttempt));
    let selects = client.selects.lock().unwrap();
    assert_eq!(selects.len(), 3);
    assert!(selects[0].cost.is_none());
    assert!(selects[1..]
        .iter()
        .all(|request| request.cost == Some(routing::NOTHING_EXTRA)));
    assert_eq!(client.sends.lock().unwrap().len(), 2);
    let reports = client.reports.lock().unwrap();
    assert_eq!(reports.last().unwrap().decision_id, "covered-2");
    assert_eq!(reports.last().unwrap().outcome, Outcome::Cancelled);
}

fn forms(first: &str, last: &str) -> Answer {
    Answer::Reply(format!("=== P1 ===\n  {first}  \n=== P2 ===\n second \n=== P3 ===\n third \n=== P4 ===\n {last} \n"))
}

fn written(outcome: WriteOutcome) -> Text {
    let WriteOutcome::Written(text) = outcome else {
        panic!("expected text, got {outcome:?}")
    };
    text
}

fn reports(client: &Client) -> Vec<(&'static str, Outcome)> {
    client
        .reports
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            assert!(request.runner_code.is_none());
            let decision = match request.decision_id.as_str() {
                "decision-1" => "first",
                "decision-2" => "second",
                "decision-3" => "third",
                _ => unreachable!(),
            };
            (decision, request.outcome.clone())
        })
        .collect()
}

fn run_record(client: &Client) -> (String, String, Option<String>, Value) {
    client.db.with_connection(|conn| {
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM historian_runs", [], |row| row.get::<_, i64>(0))?, 1);
        conn.query_row("SELECT run_kind, status, failure_reason, facts_by_category_json FROM historian_runs WHERE session_id = 'owner' AND harness = 'parent-harness'", [], |row| {
            let counters: String = row.get(3)?;
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, serde_json::from_str(&counters).unwrap()))
        })
    }).unwrap()
}

#[tokio::test]
async fn valid_in_limit_reply_uses_one_turn_and_counts_trimmed_forms() {
    let (outcome, client, _dir) = write(1, [forms("5000-6000", "title")]).await;
    let text = written(outcome);
    assert_eq!(text.model, "test/model-1");
    assert_eq!(
        text.forms,
        ["5000-6000", "second", "third", "title"].map(|s| Some(s.to_owned()))
    );
    assert_eq!(
        text.form_tokens,
        ["5000-6000", "second", "third", "title"]
            .map(|s| Some(mc_tokenizer::estimate_tokens(s) as u64))
    );
    assert_eq!(reports(&client), [("first", Outcome::Completed)]);
    let (kind, status, reason, mut counters) = run_record(&client);
    assert_eq!(
        (kind.as_str(), status.as_str(), reason),
        ("stretch", "success", None)
    );
    assert!(counters
        .as_object_mut()
        .unwrap()
        .remove("duration_ms")
        .unwrap()
        .is_u64());
    assert_eq!(
        counters,
        json!({
            "facts_promoted": 0, "events_published": 0, "chunk_chars": 71, "chunk_messages": 2,
            "tier_chars": [9, 6, 5, 5], "requests": 1, "stretch_index": 12
        })
    );
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].request.plan, None);
    assert_eq!(
        sends[0].request.runner_params.get("tools"),
        Some(&json!([]))
    );
    assert!(!sends[0].request.runner_params.contains_key("on_restart"));
    assert!(sends[0].request.prompt.as_deref().unwrap().starts_with(
        "## 5000-6000 · importance 50 · Title\nText with a literal ⟦over⟧ marker.\n\n"
    ));
}

#[tokio::test]
async fn an_unsaved_rewrite_identifies_the_model_failure_but_not_the_run_record() {
    let ((outcome, client, _dir), log) = crate::test_log::logged_async(write_stretch(
        400_000,
        2,
        [
            forms("5000-6001", "invalid"),
            forms("(5000-6000)", "replacement"),
        ],
        true,
    ))
    .await;
    assert_eq!(written(outcome).forms[3].as_deref(), Some("replacement"));
    let (kind, status, reason, counters) = run_record(&client);
    assert_eq!(
        (kind.as_str(), status.as_str(), reason),
        ("stretch", "success", None)
    );
    assert_eq!(counters.get("rewrite"), None);
    let failed = log
        .lines()
        .find(|line| line.contains("stretch model did not produce usable text"))
        .unwrap();
    assert!(failed.contains("rewrite=true"), "{failed}");
}

#[tokio::test]
async fn malformed_first_reply_falls_back_without_shortening_that_model() {
    let (outcome, client, _dir) = write(
        2,
        [
            Answer::Reply("=== P1 ===\nnot enough markers".into()),
            forms("fallback 5000-6000", "title"),
        ],
    )
    .await;
    let text = written(outcome);
    assert_eq!(text.model, "test/model-2");
    assert_eq!(text.forms[0].as_deref(), Some("fallback 5000-6000"));
    assert_eq!(
        reports(&client),
        [("first", Outcome::Failed), ("second", Outcome::Completed)]
    );
    let counters = run_record(&client).3;
    assert_eq!(counters.get("recovered"), None);
    assert_eq!(counters["stretch_index"], 12);
    assert_eq!(
        counters["model_failures"],
        json!([{
            "model": "test/model-1", "cause": "invalid_stretch_reply", "over_form_chars": [null, null, null, null]
        }])
    );
    let sends = client.sends.lock().unwrap();
    assert_ne!(sends[0].child, sends[1].child);
}

#[tokio::test]
async fn a_spend_limited_model_is_passed_over_without_an_attempt() {
    let (outcome, client, _dir) =
        write(2, [Answer::SpendLimited, forms("5000-6000", "title")]).await;
    assert_eq!(written(outcome).model, "test/model-2");
    assert_eq!(
        reports(&client),
        [
            ("first", Outcome::Cancelled),
            ("second", Outcome::Completed)
        ]
    );
    let (outcome, _client, _dir) = write(1, [Answer::SpendLimited]).await;
    assert!(matches!(outcome, WriteOutcome::NotAnAttempt), "{outcome:?}");
}

#[tokio::test]
async fn exhausted_invalid_ladder_returns_one_failed_attempt() {
    let (outcome, client, _dir) = write(
        2,
        [
            forms("5000-6001", "title"),
            Answer::Reply("malformed".into()),
        ],
    )
    .await;
    assert!(matches!(outcome, WriteOutcome::FailedAttempt));
    assert_eq!(
        reports(&client),
        [("first", Outcome::Failed), ("second", Outcome::Failed)]
    );
    let (kind, status, reason, counters) = run_record(&client);
    assert_eq!(kind, "stretch");
    assert_eq!(status, "failed");
    assert_eq!(reason.as_deref(), Some("invalid_stretch_reply"));
    assert_eq!(counters["requests"], 2);
}

#[tokio::test]
async fn fallback_recovers_a_send_error_and_shortens_in_its_own_child() {
    let (outcome, client, _dir) = write(
        2,
        [
            Answer::SendError,
            forms(&"x".repeat(3400), "title"),
            Answer::Reply("=== P1 ===\n  rewritten 5000-6000  ".into()),
        ],
    )
    .await;
    let text = written(outcome);
    assert_eq!(text.model, "test/model-2");
    assert_eq!(text.forms[0].as_deref(), Some("rewritten 5000-6000"));
    assert_eq!(
        reports(&client),
        [("first", Outcome::Failed), ("second", Outcome::Completed)]
    );
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 3);
    assert_ne!(sends[0].child, sends[1].child);
    assert_eq!(sends[1].child, sends[2].child);
    assert_eq!(sends[1].attribution, sends[2].attribution);
    assert_eq!(sends[1].attribution["parent"]["session"], "owner");
    assert_eq!(sends[1].attribution["project_id"], "project");
    assert_eq!(
        sends[2].request.route_decision_id.as_deref(),
        Some("decision-2")
    );
    assert_eq!(sends[2].request.runner_params["model"]["model"], "model-2");
    assert!(!sends[2].request.runner_params.contains_key("tools"));
    assert!(!sends[2].request.runner_params.contains_key("on_restart"));
    assert!(sends[2]
        .request
        .prompt
        .as_deref()
        .unwrap()
        .starts_with("P1 is 3,400 characters; the limit is 2,800.\n\n"));
    let (kind, status, reason, counters) = run_record(&client);
    assert_eq!(
        (kind.as_str(), status.as_str(), reason),
        ("stretch", "success", None)
    );
    assert_eq!(counters["recovered"], true);
    let invocations = client.db.with_connection(|conn| {
        let mut stmt = conn.prepare("SELECT i.task, i.model_id, p.task, h.run_kind
          FROM subagent_invocations i LEFT JOIN subagent_invocations p ON i.parent_invocation_id = p.id
          JOIN historian_runs h ON h.subagent_invocation_id = COALESCE(p.id,i.id) ORDER BY i.id")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, String>(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    }).unwrap();
    assert_eq!(
        invocations,
        [
            ("stretch".into(), "model-2".into(), None, "stretch".into()),
            (
                "stretch-shorten".into(),
                "model-2".into(),
                Some("stretch".into()),
                "stretch".into()
            ),
        ]
    );
}

#[tokio::test]
async fn shorten_send_error_or_still_over_keeps_other_forms() {
    for shortened in [
        Answer::SendError,
        Answer::Reply(format!("=== P1 ===\n{}", "y".repeat(3001))),
    ] {
        let (outcome, client, _dir) =
            write(1, [forms(&"x".repeat(3400), "title"), shortened]).await;
        let text = written(outcome);
        assert_eq!(
            text.forms,
            [
                None,
                Some("second".into()),
                Some("third".into()),
                Some("title".into())
            ]
        );
        assert_eq!(text.form_tokens[0], None);
        assert_eq!(reports(&client), [("first", Outcome::Completed)]);
    }
}

#[tokio::test]
async fn unusable_shortened_reply_falls_back_without_combining_forms() {
    let over_title = "x".repeat(141);
    let (outcome, client, _dir) = write(2, [
        forms("not kept from first model", &over_title),
        Answer::SendError,
        Answer::Reply("=== P1 ===\nnew first\n=== P2 ===\nnew second\n=== P3 ===\nnew third\n=== P4 ===\nnew title".into()),
    ]).await;
    let text = written(outcome);
    assert_eq!(
        text.forms,
        ["new first", "new second", "new third", "new title"].map(|s| Some(s.to_owned()))
    );
    assert_eq!(text.model, "test/model-2");
    assert_eq!(
        reports(&client),
        [("first", Outcome::Failed), ("second", Outcome::Completed)]
    );
    let counters = run_record(&client).3;
    assert_eq!(counters.get("recovered"), None);
    assert_eq!(
        counters["model_failures"],
        json!([{
            "model": "test/model-1", "cause": "unusable_stretch_forms", "over_form_chars": [null, null, null, 141]
        }])
    );

    let (outcome, client, _dir) = write(1, [forms("first", &over_title), Answer::SendError]).await;
    assert!(matches!(outcome, WriteOutcome::FailedAttempt));
    let (_, status, reason, _) = run_record(&client);
    assert_eq!(status, "failed");
    assert_eq!(reason.as_deref(), Some("unusable_stretch_forms"));
}

#[tokio::test(start_paused = true)]
async fn no_route_and_unaccepted_sends_are_not_attempts() {
    for (routes, answers, expected) in [
        (0, vec![], vec![]),
        (1, vec![Answer::SendError], vec![("first", Outcome::Failed)]),
        (
            1,
            vec![Answer::HostRefused],
            vec![("first", Outcome::Cancelled)],
        ),
        (1, vec![Answer::Wait], vec![("first", Outcome::Cancelled)]),
        (
            1,
            vec![Answer::Uncertain; 3],
            vec![("first", Outcome::Cancelled)],
        ),
    ] {
        let (outcome, client, _dir) = write(routes, answers).await;
        assert!(matches!(outcome, WriteOutcome::NotAnAttempt));
        assert_eq!(reports(&client), expected);
        assert_eq!(run_record(&client).1, "noop");
    }
}

#[tokio::test(start_paused = true)]
async fn transient_error_retries_the_first_model_without_a_fallback() {
    let (outcome, client, _dir) = write(1, [Answer::Transient, forms("first", "title")]).await;
    assert_eq!(written(outcome).model, "test/model-1");
    assert_eq!(reports(&client), [("first", Outcome::Completed)]);
    let sends = client.sends.lock().unwrap();
    assert_eq!(
        sends[0].request.route_decision_id,
        sends[1].request.route_decision_id
    );
    assert_ne!(sends[0].child, sends[1].child);
    assert_eq!(run_record(&client).3.get("recovered"), None);
}

/// A prompt over the window of every route it was offered will not fit
/// the next time either: it is one failed attempt, not an undelivered write.
#[tokio::test(start_paused = true)]
async fn a_prompt_over_every_window_is_one_failed_attempt() {
    for routes in [1, 2] {
        let (outcome, client, _dir) = write_in(100, routes, []).await;
        assert!(matches!(outcome, WriteOutcome::FailedAttempt), "{routes}");
        assert!(client.sends.lock().unwrap().is_empty());
        let (_, status, reason, _) = run_record(&client);
        assert_eq!(
            (status.as_str(), reason.as_deref()),
            ("failed", Some("prompt_over_window"))
        );
    }
}
