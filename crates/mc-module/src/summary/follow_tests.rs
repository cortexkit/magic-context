//! Following a first turn across a module restart, with a scripted runner.
//!
//! A test's "earlier module process" is a first-turn run that is dropped once
//! the runner has named its run and the module has started reading it; the
//! send record it kept is then marked as written by another process, as a
//! record a restart leaves behind is. No test waits on real time: the clock
//! is paused wherever a run polls.

use std::sync::Mutex;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Head, ReadPage, ReadRequest, Role, Select};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{states, FinalMessage, RunError, RunResult, RunStatus};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use serde_json::json;

use super::*;
use crate::routing::RouteError;
use crate::summary::run::account_wait_send_tests;

const PROJECT: &str = "project";
const RUN: &str = "run-1";

/// How a run the scripted runner started ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Completed with a summary of what it was sent.
    Completed,
    /// Completed with text that is no first-turn reply.
    Invalid,
    /// Completed with a reply cut off at its output limit.
    CutOff,
    /// Ended with a provider error.
    Failed,
}

struct Runner {
    entries: Mutex<Vec<Entry>>,
    /// Result reads answered `active` before the run ends; `None` holds it
    /// active for good.
    active_reads: Mutex<Option<usize>>,
    end: Mutex<End>,
    /// What `run.status` answers: `None` serves no status, as an older
    /// runner; a refusal code names a child or run the runner doesn't know.
    status_refusal: Mutex<Option<&'static str>>,
    /// A state `run.status` answers with instead.
    status_state: Mutex<Option<&'static str>>,
    sends: Mutex<Vec<(String, SendRequest)>>,
    reads: Mutex<usize>,
    /// Signalled on every result read: the module has started waiting.
    read: tokio::sync::Notify,
    selects: Mutex<usize>,
    reports: Mutex<Vec<(Outcome, Option<String>)>>,
}

impl Runner {
    fn new(end: End) -> Self {
        Self {
            entries: Mutex::new(entries("about the build")),
            active_reads: Mutex::new(Some(0)),
            end: Mutex::new(end),
            status_refusal: Mutex::new(None),
            status_state: Mutex::new(None),
            sends: Mutex::default(),
            reads: Mutex::new(0),
            read: tokio::sync::Notify::new(),
            selects: Mutex::new(0),
            reports: Mutex::default(),
        }
    }

    fn sends(&self) -> usize {
        self.sends.lock().unwrap().len()
    }

    fn reports(&self) -> Vec<(Outcome, Option<String>)> {
        self.reports.lock().unwrap().clone()
    }
}

/// Four messages, each saying `topic`.
fn entries(topic: &str) -> Vec<Entry> {
    (1..=4)
        .map(|ordinal| {
            let mut part = Part::new(
                "p",
                PartBody::Text {
                    text: format!("message {ordinal} {topic}").into(),
                },
            );
            part.tag = Some(ordinal);
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                if ordinal % 2 == 1 {
                    Role::User
                } else {
                    Role::Assistant
                },
                ordinal,
                vec![part],
            )
        })
        .collect()
}

impl RunnerClient for Runner {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let Select::After { after_ordinal, .. } = request.select else {
            panic!("expected a transcript range read");
        };
        let entries = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
            .cloned()
            .collect();
        Ok(ReadPage::new(entries, Head::new()))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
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
        let mut sends = self.sends.lock().unwrap();
        sends.push((child.session.session.clone(), request));
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some(format!("run-{}", sends.len()));
        Ok(reply)
    }
    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        if let Some(state) = *self.status_state.lock().unwrap() {
            return Ok(RunStatus::new(state));
        }
        match *self.status_refusal.lock().unwrap() {
            Some(code) => Err(ClientError::refused(code, "not known here")),
            None => Err(ClientError::new("run.status unavailable")),
        }
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        *self.reads.lock().unwrap() += 1;
        self.read.notify_one();
        {
            let mut active = self.active_reads.lock().unwrap();
            match active.as_mut() {
                None => return Ok(RunResult::new(request.run_id, states::ACTIVE)),
                Some(0) => {}
                Some(left) => {
                    *left -= 1;
                    return Ok(RunResult::new(request.run_id, states::ACTIVE));
                }
            }
        }
        let index: usize = request.run_id["run-".len()..].parse().unwrap();
        let prompt = self.sends.lock().unwrap()[index - 1]
            .1
            .prompt
            .clone()
            .unwrap_or_default();
        let mut result =
            match *self.end.lock().unwrap() {
                End::Failed => RunResult::new(request.run_id, states::ERROR)
                    .with_error(RunError::new("provider", "the provider failed", "mock")),
                end => {
                    let mut result = RunResult::new(request.run_id, states::COMPLETED);
                    if end == End::CutOff {
                        result.finish = Some(cortexkit_role_llm_runner::finish::Finish::Length);
                    }
                    result.final_message = Some(FinalMessage {
                        ordinal: 1,
                        mid: "answer".into(),
                        text: if end == End::Invalid {
                            "not a summary".into()
                        } else {
                            mc_mock_runner::child::turn_one_reply(
                                &mc_mock_runner::child::summarize(&prompt),
                            )
                        },
                    });
                    result
                }
            };
        result.usage = Some(
            serde_json::from_value(json!({"steps": 1, "unreported_steps": 0, "input_tokens": 900, "output_tokens": 40}))
                .unwrap(),
        );
        Ok(result)
    }
}

impl Router for Runner {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        let mut selects = self.selects.lock().unwrap();
        *selects += 1;
        let route = RouteRef::new("test", "model");
        let runner = RunnerRef::new(
            request.runners.unwrap_or_default()[0].clone(),
            route.clone(),
        );
        Ok(SelectAnswer::new(
            format!("decision-{selects}"),
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "test",
        ))
    }
    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push((
            request.outcome,
            request.usage.and_then(|usage| usage.run_id),
        ));
    }
}

fn job() -> Request {
    let mut job = account_wait_send_tests::job();
    job.project = Some(PROJECT.into());
    job.memory_enabled = true;
    job.auto_promote = true;
    job
}

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

fn pack() -> Option<String> {
    SummaryPrompts::for_context(None)
        .unwrap()
        .categories
        .pack()
        .map(str::to_owned)
}

/// The earlier module process: start the first turn and stop once the
/// runner named its run and the module reads it. The record is then marked
/// as another process's.
async fn send_and_stop(runner: &Runner, db: &ContextDb, job: &Request) {
    start_and_stop(runner, db, job).await;
    as_earlier_process(db);
}

/// Start the first turn and stop once the module reads its named run, in
/// this process.
async fn start_and_stop(runner: &Runner, db: &ContextDb, job: &Request) {
    *runner.active_reads.lock().unwrap() = None;
    tokio::select! {
        biased;
        () = runner.read.notified() => {}
        result = run::run(runner, Some(db), job) => panic!("the first run ended: {result:?}"),
    }
    *runner.active_reads.lock().unwrap() = Some(0);
}

fn as_earlier_process(db: &ContextDb) {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')
             WHERE stage = 'turn_one'",
            [],
        )
    })
    .unwrap();
}

/// Every first-turn record: its state, child and request.
fn records(db: &ContextDb) -> Vec<(String, Option<String>, Value)> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT state, child_session_id, request_json FROM memory_stage_attempts
             WHERE stage = 'turn_one' ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                serde_json::from_str(&row.get::<_, String>(2)?).unwrap(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    })
}

fn states_of(db: &ContextDb) -> Vec<String> {
    records(db).into_iter().map(|(state, ..)| state).collect()
}

/// The run that follows the record a new process finds for the session.
fn following(db: &ContextDb, job: &Request) -> Option<Request> {
    let follow = inherited(db, &job.session, job.from, None, pack().as_deref())?;
    let mut request = job.clone();
    let (_, last) = follow.chunk();
    request.until = last + 1;
    request.follow = Some(follow);
    Some(request)
}

fn publish(db: &ContextDb, job: &Request, summarized: &Summarized) {
    db.publish_summaries_with_receipt(
        &job.session.harness,
        &job.session.session,
        &summarized.validated.compartments,
        summarized.publication.as_ref(),
        &crate::context_db::Recall::default(),
        10,
    )
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_named_run_is_kept_in_its_send_record_without_chat_text() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job()).await;
    let records = records(&db);
    assert_eq!(records.len(), 1);
    let (state, child, request) = &records[0];
    assert_eq!(state, "dispatched");
    assert_eq!(request["runId"], RUN);
    assert_eq!(
        child.as_deref(),
        Some(runner.sends.lock().unwrap()[0].0.as_str())
    );
    for field in [
        "chunkTokens",
        "hasMore",
        "routeKey",
        "childHarness",
        "contextWindow",
        "outputTokens",
        "systemTokens",
        "promptTokens",
        "sourceDigest",
        "moduleRun",
    ] {
        assert!(request.get(field).is_some(), "{field}: {request}");
    }
    assert!(
        !request.to_string().contains("about the build"),
        "the record holds no chat text: {request}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_new_process_follows_the_run_and_publishes_it_without_sending() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    // The first read the new process makes still finds the run active.
    *runner.active_reads.lock().unwrap() = Some(1);
    let log = crate::test_log::capture();
    let request = following(&db, &job).expect("the record is followed");
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the run's answer");
    assert_eq!(runner.sends(), 1, "nothing is sent again");
    assert_eq!(
        *runner.selects.lock().unwrap(),
        1,
        "no route is picked again"
    );
    let child = runner.sends.lock().unwrap()[0].0.clone();
    assert_eq!(
        runner.reports(),
        [(Outcome::Completed, Some(format!("{child}:turn1")))],
        "the run's usage is counted once, under the id the lost pass would have used"
    );
    let publication = summarized.publication.as_ref().unwrap();
    let (_, _, recorded) = &records(&db)[0];
    assert_eq!(publication.send.chunk, (1, 4));
    assert_eq!(recorded["chunkEnd"], 4);
    let continuation = summarized.continuation.as_ref().expect("a second turn");
    assert_eq!(continuation.child.session.session, child);
    assert_eq!(continuation.publication_id, publication.send.publication_id);
    publish(&db, &job, &summarized);
    assert_eq!(states_of(&db), ["published"]);
    let text = log.text();
    assert!(
        text.contains("following a first turn sent before a restart")
            && text.contains("run_state=active"),
        "{text}"
    );
    assert!(
        text.contains("outcome=published") && text.contains("reason=answered"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_run_still_active_is_waited_for_then_published() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    *runner.active_reads.lock().unwrap() = Some(3);
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(summarized.is_some());
    assert_eq!(runner.sends(), 1);
    assert!(*runner.reads.lock().unwrap() >= reads + 4);
}

#[tokio::test(start_paused = true)]
async fn a_failed_run_is_given_up_counted_once_and_sent_again_by_the_next_pass() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let error = run::run(&runner, Some(&db), &request).await.unwrap_err();
    assert!(
        matches!(&error, SummaryError::Failed(error) if error.contains("ended without completing")),
        "{error:?}"
    );
    assert_eq!(runner.sends(), 1);
    assert_eq!(runner.reports().len(), 1);
    assert_eq!(runner.reports()[0].0, Outcome::Failed);
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(following(&db, &job).is_none());
    *runner.end.lock().unwrap() = End::Completed;
    let next = run::run(&runner, Some(&db), &job).await.unwrap();
    assert!(next.is_some());
    assert_eq!(runner.sends(), 2, "the next pass sends the chunk again");
}

#[tokio::test(start_paused = true)]
async fn a_child_or_run_the_runner_no_longer_knows_is_given_up_unread() {
    for code in ["unknown_session", "unknown_run"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let reads = *runner.reads.lock().unwrap();
        *runner.status_refusal.lock().unwrap() = Some(code);
        let request = following(&db, &job).unwrap();
        assert!(run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            *runner.reads.lock().unwrap(),
            reads,
            "{code}: no result read"
        );
        assert!(runner.reports().is_empty(), "{code}");
        assert_eq!(states_of(&db), ["superseded"], "{code}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_chunk_whose_messages_changed_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.entries.lock().unwrap() = entries("about the release");
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.reports().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_invalid_reply_is_given_up_and_charged_to_its_route_only() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Invalid);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.reports().len(), 1);
    assert_eq!(runner.reports()[0].0, Outcome::Failed);
}

#[tokio::test(start_paused = true)]
async fn a_record_of_another_memory_pack_is_left_as_it_is() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    assert!(inherited(&db, &job.session, job.from, None, Some("another:pack")).is_none());
    let (state, _, request) = &records(&db)[0];
    assert_eq!(state, "dispatched");
    assert!(request.get("recoveryVisits").is_none(), "no visit counted");
}

#[tokio::test(start_paused = true)]
async fn a_record_past_three_visits_or_a_day_is_given_up() {
    for (column, value) in [
        (
            "request_json",
            "json_set(request_json, '$.recoveryVisits', 3)",
        ),
        ("started_at", "started_at - 86400000"),
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        db.with_connection(|conn| {
            conn.execute(
                &format!("UPDATE memory_stage_attempts SET {column} = {value}"),
                [],
            )
        })
        .unwrap();
        assert!(following(&db, &job).is_none(), "{column}");
        assert_eq!(states_of(&db), ["superseded"], "{column}");
    }
}

#[tokio::test(start_paused = true)]
async fn each_follow_counts_a_visit() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    for visit in 1..=3 {
        drop(following(&db, &job).unwrap());
        assert_eq!(records(&db)[0].2["recoveryVisits"], visit);
    }
    assert!(following(&db, &job).is_none());
    assert_eq!(states_of(&db), ["superseded"]);
}

#[tokio::test(start_paused = true)]
async fn a_record_still_sending_is_sent_again_as_before() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = 'sending', request_json = json_remove(request_json, '$.runId')",
            [],
        )
    })
    .unwrap();
    assert!(following(&db, &job).is_none());
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2);
    assert_eq!(states_of(&db), ["superseded", "dispatched"]);
}

#[tokio::test(start_paused = true)]
async fn a_record_this_process_is_following_is_not_followed_twice() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let first = following(&db, &job).unwrap();
    assert!(following(&db, &job).is_none());
    assert_eq!(records(&db)[0].0, "dispatched");
    drop(first);
    assert!(following(&db, &job).is_some());
}

#[tokio::test(start_paused = true)]
async fn a_run_this_process_sent_and_could_not_use_is_not_followed_later() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    assert!(run::run(&runner, Some(&db), &job).await.is_err());
    let states = states_of(&db);
    assert!(
        !states.is_empty() && states.iter().all(|state| state == "superseded"),
        "{states:?}"
    );
    as_earlier_process(&db);
    assert!(following(&db, &job).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_record_this_process_sent_is_not_followed() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    start_and_stop(&runner, &db, &job).await;
    assert!(following(&db, &job).is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
}

#[tokio::test(start_paused = true)]
async fn a_chunk_the_session_summarized_or_cut_since_is_given_up() {
    for (from, cut) in [(5, None), (1, Some(1))] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        assert!(inherited(&db, &job.session, from, cut, pack().as_deref()).is_none());
        assert_eq!(states_of(&db), ["superseded"], "{from} {cut:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_memory_setting_changed_since_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let mut request = following(&db, &job).unwrap();
    request.memory_enabled = false;
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
}

#[tokio::test(start_paused = true)]
async fn a_reply_cut_off_at_its_limit_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::CutOff);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.reports().len(), 1);
    assert_eq!(runner.reports()[0].0, Outcome::Failed);
}

#[tokio::test(start_paused = true)]
async fn a_run_the_runner_reports_unknown_is_given_up_unread() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    *runner.status_state.lock().unwrap() = Some("unknown");
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(*runner.reads.lock().unwrap(), reads);
    assert_eq!(states_of(&db), ["superseded"]);
}

#[tokio::test(start_paused = true)]
async fn a_run_still_active_at_the_deadline_stays_recorded_for_a_later_visit() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
    assert!(runner.reports().is_empty());
}

#[test]
fn a_retry_childs_usage_keeps_its_retry_number() {
    assert_eq!(
        usage_id("head:mc-summary:1-4:d:turn-one"),
        "head:mc-summary:1-4:d:turn-one:turn1"
    );
    assert_eq!(
        usage_id("head:mc-summary:1-4:d:turn-one:retry2"),
        "head:mc-summary:1-4:d:turn-one:turn1:retry2"
    );
}

#[test]
fn a_shape_reads_back_as_written() {
    let shape = Shape {
        chunk_tokens: 9,
        has_more: true,
        emergency: true,
        force_keep_last_compartment: false,
        memory_enabled: true,
        auto_promote: false,
        route_key: "test/model".into(),
        child_harness: "pi".into(),
        context_window: 400_000,
        output_tokens: 32_000,
        service_tier: Some("flex".into()),
        system_tokens: 10,
        prompt_tokens: 20,
        memory_pack: Some("swe".into()),
        source_digest: "abc".into(),
    };
    let mut request = json!({"lane": "enabled"});
    shape.write(&mut request);
    assert_eq!(Shape::read(&request), Some(shape));
}
