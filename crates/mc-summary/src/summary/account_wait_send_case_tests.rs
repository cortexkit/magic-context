use super::*;
use cortexkit_role_llm_runner::run::RunStatusRequest;

fn how(model: &ModelRef) -> Model<'_> {
    Model {
        model,
        decision_id: "decision",
        output_tokens: 1000,
        system: "system",
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        continuation: true,
        creates_child: false,
        attribution: None,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
        send: SendKind::TurnTwo,
    }
}

fn child() -> Child {
    Child {
        session: SessionRef::new("runner", "pi", "head:mc-summary:1-4:decision"),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/project".into()),
    }
}

/// The wait the sample names: 120 s after the refusal arrived.
fn assert_waits_120_s(error: SummaryError, before: i64, send: SendKind) {
    let SummaryError::AccountWait(wait) = error else {
        panic!("not an account wait: {error:?}");
    };
    let after = crate::summary::account_wait::now_ms();
    assert_eq!(wait.code, "account_limit_exhausted");
    assert_eq!(wait.send, send);
    assert!(
        (before + 120_000..=after + 120_000).contains(&wait.until_ms),
        "{wait:?}"
    );
}

#[tokio::test]
async fn account_wait_a_refused_send_is_a_wait_not_a_failure() {
    let client = Client::new(Answer::RefuseSend);
    let model = ModelRef::new("provider", "model");
    let before = crate::summary::account_wait::now_ms();
    let error = refusal_of(
        send_and_wait(&client, &child(), "send", "prompt", &how(&model), &mut None).await,
    );
    assert_waits_120_s(error, before, SendKind::TurnTwo);
}

#[tokio::test]
async fn account_wait_a_run_ended_by_the_refusal_is_a_wait_not_a_failure() {
    let client = Client::new(Answer::RunEndsRefused);
    let model = ModelRef::new("provider", "model");
    let before = crate::summary::account_wait::now_ms();
    let error = refusal_of(
        send_and_wait(&client, &child(), "send", "prompt", &how(&model), &mut None).await,
    );
    assert_waits_120_s(error, before, SendKind::TurnTwo);
}

/// When routing has no usable answer or reset, keep the runner's named wait
/// without charging a failure against its route.
#[tokio::test]
async fn account_wait_uses_the_runner_wait_when_routing_cannot_reselect() {
    for answer in [Answer::RefuseSend, Answer::RunEndsRefused] {
        let client = Client::new(answer).with_route_refusal_after(
            1,
            RouteError {
                code: "no_route".into(),
                message: "no route and no reset".into(),
                detail: None,
            },
        );
        let before = crate::summary::account_wait::now_ms();
        let error = run(&client, None, &job()).await.expect_err("no summary");
        assert_waits_120_s(error, before, SendKind::TurnOne);
        assert_eq!(*client.sends.lock().unwrap(), 1);
        assert_eq!(*client.selects.lock().unwrap(), 2);
        assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Cancelled]);
    }
}

fn reroute_client(models: &[(&'static str, Option<&'static str>)], answers: &[Answer]) -> Client {
    Client {
        scripted_models: models.to_vec(),
        scripted_answers: answers.to_vec(),
        ..Client::new(Answer::LongAccountLimit)
    }
}

#[tokio::test(start_paused = true)]
async fn account_reroute_summary_selects_again_immediately() {
    for refusal in [Answer::LongAccountLimit, Answer::RunEndsRefused] {
        for next_model in ["next", "first"] {
            let client = reroute_client(
                &[("first", Some("acct-a")), (next_model, Some("acct-b"))],
                &[refusal, Answer::Completed],
            );
            let start = tokio::time::Instant::now();
            assert!(run(&client, None, &job()).await.unwrap().is_some());
            assert_eq!(start.elapsed(), Duration::ZERO);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], requests[1], "the re-select is plain");
            let sent = client.sent.lock().unwrap();
            assert_eq!(sent[1].1.route_decision_id.as_deref(), Some("decision-2"));
            assert_eq!(
                client.reports.lock().unwrap().as_slice(),
                [Outcome::Cancelled, Outcome::Completed]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn account_reroute_repeated_account_gets_one_exclusion_and_no_loop() {
    for (credential, sends) in [(Some("acct-a"), 2), (None, 3)] {
        let client = reroute_client(
            &[
                ("first", credential),
                ("first", credential),
                ("alternate", None),
            ],
            &[],
        );
        let start = tokio::time::Instant::now();
        let error = run(&client, None, &job()).await.unwrap_err();
        let SummaryError::AccountWait(wait) = error else {
            panic!("{error:?}")
        };
        assert_eq!(wait.until_ms - wait.at_ms, 3 * 3_600_000);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0], requests[1]);
        assert_eq!(
            requests[2].exclude.as_deref(),
            Some(["test/first".to_owned()].as_slice())
        );
        assert_eq!(client.sent.lock().unwrap().len(), sends);
        assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Cancelled; 3]);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

#[tokio::test(start_paused = true)]
async fn account_reroute_cancels_a_paused_run_without_reusing_its_child() {
    let client = reroute_client(
        &[("first", Some("acct-a")), ("alternate", Some("acct-b"))],
        &[Answer::PausedForAccount, Answer::Completed],
    );
    let start = tokio::time::Instant::now();
    assert!(run(&client, None, &job()).await.unwrap().is_some());
    assert_eq!(start.elapsed(), Duration::ZERO);
    let sent = client.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].1.prompt, sent[1].1.prompt);
    assert_ne!(sent[0].0, sent[1].0);
    assert_ne!(sent[0].1.send_id, sent[1].1.send_id);
    assert_eq!(*client.cancelled.lock().unwrap(), [sent[0].0.clone()]);
}

#[tokio::test(start_paused = true)]
async fn account_reroute_walks_three_rungs_without_parking() {
    let client = reroute_client(
        &[
            ("first", Some("one")),
            ("second", Some("one")),
            ("third", Some("two")),
        ],
        &[
            Answer::LongAccountLimit,
            Answer::RunEndsSelectionRefused,
            Answer::Completed,
        ],
    );
    let start = tokio::time::Instant::now();
    assert!(run(&client, None, &job()).await.unwrap().is_some());
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request == &requests[0]));
    assert_eq!(client.sent.lock().unwrap().len(), 3);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn account_reroute_parks_after_four_distinct_refused_routes() {
    let client = reroute_client(
        &[
            ("first", Some("one")),
            ("first", Some("two")),
            ("second", Some("one")),
            ("third", Some("one")),
            ("third", Some("two")),
        ],
        &[],
    );
    let SummaryError::AccountWait(wait) = run(&client, None, &job()).await.unwrap_err() else {
        panic!("the cap should park the work")
    };
    assert_eq!(wait.until_ms - wait.at_ms, 3 * 3_600_000);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|request| request.exclude.is_none()));
    assert_eq!(client.sent.lock().unwrap().len(), 4);
}

/// `account_selection_final` is no wait: waiting cannot change it. It keeps
/// the handling every other refusal has: the run fails on this model and
/// the next models routing picks are tried.
#[tokio::test]
async fn account_wait_a_final_selection_refusal_fails_as_before() {
    for answer in [Answer::RefuseSendFinal, Answer::RunEndsFinal] {
        let client = Client::new(answer);
        let model = ModelRef::new("provider", "model");
        let error = refusal_of(
            send_and_wait(&client, &child(), "send", "prompt", &how(&model), &mut None).await,
        );
        assert!(matches!(error, SummaryError::Failed(_)), "{error:?}");
        let client = Client::new(answer);
        let error = run(&client, None, &job()).await.expect_err("no summary");
        assert!(matches!(error, SummaryError::Failed(_)), "{error:?}");
        assert_eq!(*client.selects.lock().unwrap(), 1 + MAX_FALLBACKS);
        assert_eq!(
            *client.reports.lock().unwrap(),
            vec![Outcome::Failed; 1 + MAX_FALLBACKS]
        );
    }
}

/// The error a send ended with; a reply fails the test.
fn refusal_of(result: Result<Reply, SummaryError>) -> SummaryError {
    match result {
        Ok(reply) => panic!("the send was answered: {}", reply.text),
        Err(error) => error,
    }
}

/// A runner whose summarizer run stays paused, with `error` as the pause's
/// run error, and which serves `run.cancel` when `cancels` is set.
struct PausedRunner {
    cancels: bool,
    reason: Option<&'static str>,
    error: Option<cortexkit_role_llm_runner::run::RunError>,
    resume_not_before_ms: Option<u64>,
    status_fails: bool,
    status_reads: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
}

impl PausedRunner {
    fn new(reason: Option<&'static str>) -> Self {
        Self {
            cancels: true,
            reason,
            error: None,
            resume_not_before_ms: None,
            status_fails: false,
            status_reads: Mutex::new(Vec::new()),
            cancelled: Mutex::new(Vec::new()),
        }
    }
}

impl RunnerClient for PausedRunner {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!()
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
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("run".into());
        Ok(reply)
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let mut paused = RunResult::new("run", states::PAUSED);
        paused.reason = self.reason.map(str::to_owned);
        paused.error = self.error.clone();
        Ok(paused)
    }
    async fn child_status(
        &self,
        _: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        assert!(
            self.cancelled.lock().unwrap().is_empty(),
            "read before cancel"
        );
        self.status_reads
            .lock()
            .unwrap()
            .push(request.run_id.unwrap());
        if self.status_fails {
            return Err(ClientError::new("status read failed"));
        }
        let mut status = RunStatus::new(states::PAUSED);
        status.resume_not_before_ms = self.resume_not_before_ms;
        Ok(status)
    }
    async fn cancel_child_run(&self, _: &Child, run_id: &str) -> Result<bool, ClientError> {
        if !self.cancels {
            return Ok(false);
        }
        self.cancelled.lock().unwrap().push(run_id.to_owned());
        Ok(true)
    }
}

/// A run still paused when its time runs out, with no run error that names
/// an account wait (this one waits for a sign-in), ends as the timeout an
/// active run would, and is cancelled first where the runner serves
/// `run.cancel`.
#[tokio::test]
async fn account_wait_a_run_still_paused_at_its_deadline_times_out_and_is_cancelled() {
    for cancels in [true, false] {
        let client = PausedRunner {
            cancels,
            ..PausedRunner::new(Some("auth_required"))
        };
        let model = ModelRef::new("provider", "model");
        let mut how = how(&model);
        how.deadline = tokio::time::Instant::now() + Duration::from_millis(700);
        let error =
            refusal_of(send_and_wait(&client, &child(), "send", "prompt", &how, &mut None).await);
        assert_eq!(
            error,
            if cancels {
                SummaryError::Failed("the run did not finish in time".into())
            } else {
                SummaryError::Uncertain("the run did not finish in time".into())
            }
        );
        let expected: Vec<String> = if cancels { vec!["run".into()] } else { vec![] };
        assert_eq!(*client.cancelled.lock().unwrap(), expected);
        assert_eq!(*client.status_reads.lock().unwrap(), vec!["run"]);
    }
}

/// A run a runner paused for an account limit reports the limit's run error
/// beside the pause. The call cancels immediately and returns that account
/// refusal for its caller to re-select.
#[tokio::test(start_paused = true)]
async fn account_wait_a_run_paused_for_an_account_is_cancelled_at_once() {
    let client = PausedRunner {
        error: Answer::RunEndsRefused.run_end().error,
        ..PausedRunner::new(Some("account_limit"))
    };
    let model = ModelRef::new("provider", "model");
    let mut how = how(&model);
    how.send = SendKind::TurnOne;
    how.deadline = tokio::time::Instant::now() + Duration::from_millis(700);
    let before = crate::summary::account_wait::now_ms();
    let start = tokio::time::Instant::now();
    let error =
        refusal_of(send_and_wait(&client, &child(), "send", "prompt", &how, &mut None).await);
    assert_waits_120_s(error, before, SendKind::TurnOne);
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(*client.cancelled.lock().unwrap(), vec!["run".to_owned()]);
}

async fn pause_at_deadline(client: &PausedRunner) -> AccountWait {
    let error = wait_for(
        client,
        &child(),
        "run",
        RunWait {
            deadline: tokio::time::Instant::now() + Duration::from_millis(10),
            send: SendKind::TurnOne,
            send_id: "send",
            reading: None,
            recorded_state: None,
        },
        &mut None,
        None,
    )
    .await
    .expect_err("the run stays paused");
    let SummaryError::AccountWait(wait) = error else {
        panic!("the pause counted as a failure: {error:?}");
    };
    assert_eq!(*client.status_reads.lock().unwrap(), vec!["run"]);
    assert_eq!(*client.cancelled.lock().unwrap(), vec!["run"]);
    wait
}

#[tokio::test]
async fn account_pause_0842_reason_and_resume_time_override_the_error_hints() {
    let resume = crate::summary::account_wait::now_ms() + 20 * 60_000;
    let client = PausedRunner {
        error: Answer::RunEndsRefused.run_end().error,
        resume_not_before_ms: Some(resume as u64),
        ..PausedRunner::new(Some("account_limit"))
    };
    let wait = pause_at_deadline(&client).await;
    assert_eq!(wait.until_ms, resume);
    assert_eq!(wait.send, SendKind::TurnOne);
}

#[tokio::test]
async fn account_pause_0842_reason_alone_waits_without_a_run_error() {
    let client = PausedRunner::new(Some("account_limit"));
    let wait = pause_at_deadline(&client).await;
    assert_eq!(wait.until_ms, wait.at_ms + 5 * 60_000);
}

#[tokio::test]
async fn account_pause_0842_reason_without_resume_uses_error_timing_then_default() {
    use cortexkit_role_llm_runner::run::RunError;
    for (error, expected) in [
        (Answer::RunEndsRefused.run_end().error, 120_000),
        (
            Some(
                RunError::new("transient", "limit", "new_provider_code")
                    .with_resets_at_ms((crate::summary::account_wait::now_ms() + 600_000) as u64),
            ),
            0,
        ),
    ] {
        let reset = error.as_ref().and_then(|error| error.resets_at_ms);
        let client = PausedRunner {
            error,
            ..PausedRunner::new(Some("account_limit"))
        };
        let wait = pause_at_deadline(&client).await;
        if expected == 0 {
            assert_eq!(wait.until_ms, reset.unwrap() as i64);
        } else {
            assert_eq!(wait.until_ms, wait.at_ms + expected);
        }
    }
}

#[tokio::test]
async fn account_pause_0842_status_failure_keeps_the_account_wait_and_error_timing() {
    let mut error =
        cortexkit_role_llm_runner::run::RunError::new("transient", "limit", "new_provider_code");
    error.retry_after_secs = Some(120.0);
    let client = PausedRunner {
        status_fails: true,
        error: Some(error),
        ..PausedRunner::new(Some("account_limit"))
    };
    let wait = pause_at_deadline(&client).await;
    assert_eq!(wait.until_ms, wait.at_ms + 120_000);
}

#[tokio::test]
async fn account_pause_0842_resume_floor_is_bounded_to_one_minute_and_six_hours() {
    let now = crate::summary::account_wait::now_ms();
    for (resume, expected) in [
        (now - 60_000, 60_000),
        (now + 10 * 3_600_000, 6 * 3_600_000),
    ] {
        let client = PausedRunner {
            resume_not_before_ms: Some(resume as u64),
            ..PausedRunner::new(Some("account_limit"))
        };
        let wait = pause_at_deadline(&client).await;
        assert_eq!(wait.until_ms, wait.at_ms + expected);
    }
}

#[tokio::test]
async fn account_pause_0842_older_provider_code_only_body_keeps_its_wait() {
    let client = PausedRunner {
        error: Answer::RunEndsRefused.run_end().error,
        ..PausedRunner::new(None)
    };
    let wait = pause_at_deadline(&client).await;
    assert_eq!(wait.until_ms, wait.at_ms + 120_000);
}

#[cfg(test)]
#[path = "routing_wait_tests.rs"]
mod routing_wait_tests;

#[cfg(test)]
#[path = "concurrency_wait_tests.rs"]
mod concurrency_wait_tests;
