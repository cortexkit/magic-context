//! Following a first turn across a module restart, with a scripted runner.
//!
//! A test's "earlier module process" is a first-turn run that is dropped once
//! the runner has named its run and the module has started reading it; the
//! send record it kept is then marked as written by another process, as a
//! record a restart leaves behind is. No test waits on real time: the clock
//! is paused wherever a run polls.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Head, ReadPage, ReadRequest, Role, Select};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{states, FinalMessage, RunError, RunResult, RunStatus};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::send_status::SendStatusRequest;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use serde_json::json;

use super::*;
use crate::child_scopes::{tests::Recorder, ChildScopes};
use crate::routing::RouteError;
use crate::summary::reply_object::tests::Shape as ReplyShape;
use crate::summary::run::account_wait_send_tests;
use crate::transport::SubcRunnerClient;

/// A pause inside a give-up's store write ([`supersede`]), so a test can
/// admit a stop of the chat at an exact point of it.
pub(crate) mod gate {
    use std::cell::RefCell;
    use std::future::Future;
    use std::sync::{Arc, Condvar, Mutex};

    use cortexkit_role_compaction::read::SessionRef;
    use cortexkit_role_tool_provider::stop_session::StopSessionReply;

    use crate::stop_session::{Kind, Sessions};

    /// Where in the write the give-up pauses.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum At {
        /// Before the give-up takes the store's connection.
        BeforeStopCheck,
        /// With the store's connection, the last point before the stop
        /// question and the write, which are one step under the stop lock.
        BeforeStopLock,
        /// Inside that step, after the write. The stop can only be
        /// requested here: its admission waits for the step's lock.
        InsideTheEnding,
        /// After the step, the record written.
        AfterTheEnding,
    }

    #[derive(Default)]
    struct Steps {
        /// The give-up reached the pause.
        entered: bool,
        /// The stop was requested: about to be admitted.
        requested: bool,
        /// The stop was admitted; the give-up may go on.
        released: bool,
        /// The follow ended; a give-up that never paused admits no stop.
        finished: bool,
    }

    type Shared = Arc<(Mutex<Steps>, Condvar)>;

    thread_local! {
        // Per thread: a follow on a current-thread runtime runs on its
        // test's own thread, so no other test meets this pause.
        static GATE: RefCell<Option<(At, Shared)>> = const { RefCell::new(None) };
    }

    /// Called by the give-up at `at`: when a test installed its pause there,
    /// wait until the test's stop has been admitted. Inside the locked step,
    /// where no stop can be admitted, wait only until it has been requested,
    /// and then wait for its admission once the step is over, so the stop is
    /// admitted while the follow is still tracked. Passed once.
    pub(crate) fn pause(at: At) {
        let Some(shared) = GATE.with(|gate| {
            let mut gate = gate.borrow_mut();
            match (gate.as_ref()?.0, at) {
                (At::InsideTheEnding, At::InsideTheEnding) => {
                    gate.as_ref().map(|(_, shared)| shared.clone())
                }
                (At::InsideTheEnding, At::AfterTheEnding) => gate.take().map(|(_, shared)| shared),
                (installed, at) if installed == at => gate.take().map(|(_, shared)| shared),
                _ => None,
            }
        }) else {
            return;
        };
        let (lock, changed) = &*shared;
        let mut steps = lock.lock().unwrap();
        steps.entered = true;
        changed.notify_all();
        while !(steps.released || (at == At::InsideTheEnding && steps.requested)) {
            steps = changed.wait(steps).unwrap();
        }
    }

    /// Run `work` as the chat `owner`'s summary run and admit a stop of the
    /// chat while its give-up is paused at `at`. The stop is admitted from
    /// another thread and lets the give-up go on only from its `on_admit`,
    /// which runs once the stop is installed, or, inside the locked step,
    /// once the stop is requested; so the order is fixed by these events and
    /// never by elapsed time. Returns the work's result and the stop's reply,
    /// or `None` when the work never paused there.
    pub(crate) async fn stop_inside_give_up<T>(
        owner: &SessionRef,
        at: At,
        work: impl Future<Output = T>,
    ) -> (T, Option<Arc<StopSessionReply>>) {
        let sessions = Arc::new(Sessions::default());
        let shared: Shared = Arc::default();
        GATE.with(|gate| *gate.borrow_mut() = Some((at, shared.clone())));
        let stop = std::thread::spawn({
            let (sessions, owner, shared) = (sessions.clone(), owner.clone(), shared.clone());
            move || {
                {
                    let (lock, changed) = &*shared;
                    let mut steps = lock.lock().unwrap();
                    while !steps.entered && !steps.finished {
                        steps = changed.wait(steps).unwrap();
                    }
                    if !steps.entered {
                        return None;
                    }
                    steps.requested = true;
                    changed.notify_all();
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                Some(runtime.block_on(sessions.stop_with(
                    owner,
                    "stop-inside-the-give-up".into(),
                    move |_| {
                        let (lock, changed) = &*shared;
                        lock.lock().unwrap().released = true;
                        changed.notify_all();
                        None
                    },
                )))
            }
        });
        let result = sessions.track(owner, Kind::Summary, None, work).await;
        GATE.with(|gate| gate.borrow_mut().take());
        {
            let (lock, changed) = &*shared;
            lock.lock().unwrap().finished = true;
            changed.notify_all();
        }
        (result, stop.join().unwrap())
    }
}

const PROJECT: &str = "project";
const RUN: &str = "run-1";

/// How a run the scripted runner started ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Completed with a summary of what it was sent.
    Completed,
    /// Completed with a summary that states a fact, which a second turn
    /// then checks.
    WithFact,
    /// Completed with text that is no first-turn reply.
    Invalid,
    /// Completed without any text.
    Empty,
    /// Completed with a reply cut off at its output limit.
    CutOff,
    /// Ended with a provider error.
    Failed,
    /// Ended refused by the host before the words reached it.
    HostRefused,
    /// Ended because the account had no room.
    AccountWait,
    /// Ended transient, with the runner's next try past the run's deadline.
    RetryLater,
    /// Ended transient, with a retry allowed at once: the sender retries in
    /// another child, whose run ends as `retry_end` says.
    RetryNow,
}

/// A report as routing keys it: its decision and its delivery key.
type ReportKey = (String, String);

struct Runner {
    entries: Mutex<Vec<Entry>>,
    reply_shapes: [Option<ReplyShape>; 2],
    /// Result reads answered `active` before the run ends; `None` holds it
    /// active for good.
    active_reads: Mutex<Option<usize>>,
    end: Mutex<End>,
    /// What `run.status` answers: `None` serves no status, as an older
    /// runner; a refusal code names a child or run the runner doesn't know.
    status_refusal: Mutex<Option<&'static str>>,
    /// A state `run.status` answers with instead.
    status_state: Mutex<Option<&'static str>>,
    status_sample: Mutex<Option<RunStatus>>,
    /// Hold the next `run.status` read until `status_release`, after
    /// signalling `status_started`.
    status_pause: Mutex<bool>,
    status_started: tokio::sync::Notify,
    status_release: tokio::sync::Notify,
    send_transport: Mutex<Option<Arc<SubcRunnerClient>>>,
    sends: Mutex<Vec<(String, SendRequest)>>,
    reads: Mutex<usize>,
    /// Signalled on every result read: the module has started waiting.
    read: tokio::sync::Notify,
    cancels: Mutex<Vec<String>>,
    /// Whether the runner accepts a cancel; refused by default.
    cancel_accepted: Mutex<bool>,
    /// Hold the run of the first retry active, and signal `retry_read` when
    /// the module reads it: the sending process is then lost during a retry.
    hold_retry: Mutex<bool>,
    retry_read: tokio::sync::Notify,
    /// How a retry's run ends after a [`End::RetryNow`].
    retry_end: Mutex<End>,
    /// How every run after the first ends, when set: a fallback route's run
    /// after the first model failed.
    later_end: Mutex<Option<End>>,
    /// The usage a run reports, by run id, instead of the usual numbers;
    /// `None` reports none.
    usage_by_run: Mutex<HashMap<String, Option<Value>>>,
    catalog_result: Mutex<Option<RunResult>>,
    send_receipt: Mutex<Option<(String, SendReply)>>,
    receipt_queries: Mutex<Vec<String>>,
    /// Whether the runner declares sampling temperature.
    temperature: Mutex<bool>,
    /// How many times the runner was asked whether it takes a temperature.
    temperature_reads: Mutex<usize>,
    /// Answer the first send `not_delivered`, so the module resends it.
    not_delivered_first: Mutex<bool>,
    /// How many transcript reads the runner answered.
    transcript_reads: Mutex<usize>,
    /// Refuse transcript reads.
    transcript_fails: Mutex<bool>,
    /// Hold the next transcript read for good, after signalling
    /// `transcript_started`.
    transcript_pause: Mutex<bool>,
    transcript_started: tokio::sync::Notify,
    selects: Mutex<usize>,
    /// Every report body received, in order.
    received: Mutex<Vec<Value>>,
    /// The first body of each key, as routing keeps it.
    routed: Mutex<HashMap<ReportKey, Value>>,
    /// The reports routing counted: outcome and usage run id.
    reports: Mutex<Vec<(Outcome, Option<String>)>>,
}

impl Runner {
    fn new(end: End) -> Self {
        Self {
            entries: Mutex::new(entries("about the build")),
            reply_shapes: [None; 2],
            active_reads: Mutex::new(Some(0)),
            end: Mutex::new(end),
            status_refusal: Mutex::new(None),
            status_state: Mutex::new(None),
            status_sample: Mutex::new(None),
            status_pause: Mutex::new(false),
            status_started: tokio::sync::Notify::new(),
            status_release: tokio::sync::Notify::new(),
            send_transport: Mutex::default(),
            sends: Mutex::default(),
            reads: Mutex::new(0),
            read: tokio::sync::Notify::new(),
            cancels: Mutex::default(),
            cancel_accepted: Mutex::new(false),
            hold_retry: Mutex::new(false),
            retry_read: tokio::sync::Notify::new(),
            retry_end: Mutex::new(End::Completed),
            later_end: Mutex::new(None),
            usage_by_run: Mutex::default(),
            catalog_result: Mutex::default(),
            send_receipt: Mutex::default(),
            receipt_queries: Mutex::default(),
            temperature: Mutex::new(false),
            temperature_reads: Mutex::new(0),
            not_delivered_first: Mutex::new(false),
            transcript_reads: Mutex::new(0),
            transcript_fails: Mutex::new(false),
            transcript_pause: Mutex::new(false),
            transcript_started: tokio::sync::Notify::new(),
            selects: Mutex::new(0),
            received: Mutex::default(),
            routed: Mutex::default(),
            reports: Mutex::default(),
        }
    }

    fn sends(&self) -> usize {
        self.sends.lock().unwrap().len()
    }

    /// The reports routing counted.
    fn reports(&self) -> Vec<(Outcome, Option<String>)> {
        self.reports.lock().unwrap().clone()
    }

    /// Every report body received for `decision`, counted or not.
    fn bodies(&self, decision: &str) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body["decision_id"] == decision)
            .cloned()
            .collect()
    }

    /// `route.report` as routing answers it: a report counts once per
    /// decision and delivery key (`run:<id>` with a usage run id, `usage`
    /// with usage alone, `outcome` without usage). The same body again is a
    /// duplicate and counts nothing; another body under the key is refused.
    fn route(&self, request: ReportRequest) -> Result<(), RouteError> {
        let body = serde_json::to_value(&request).unwrap();
        self.received.lock().unwrap().push(body.clone());
        let delivery = match &request.usage {
            Some(usage) => usage
                .run_id
                .as_ref()
                .map_or_else(|| "usage".to_owned(), |id| format!("run:{id}")),
            None => "outcome".to_owned(),
        };
        let mut routed = self.routed.lock().unwrap();
        match routed.get(&(request.decision_id.clone(), delivery.clone())) {
            Some(first) if *first == body => Ok(()),
            Some(_) => Err(RouteError {
                code: "report_conflict".into(),
                message: "another report under this key".into(),
                detail: None,
            }),
            None => {
                routed.insert((request.decision_id.clone(), delivery), body);
                self.reports.lock().unwrap().push((
                    request.outcome,
                    request.usage.and_then(|usage| usage.run_id),
                ));
                Ok(())
            }
        }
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
        *self.transcript_reads.lock().unwrap() += 1;
        if std::mem::take(&mut *self.transcript_pause.lock().unwrap()) {
            self.transcript_started.notify_one();
            std::future::pending::<()>().await;
        }
        if *self.transcript_fails.lock().unwrap() {
            return Err(ClientError::new("session.read unavailable"));
        }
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
        let transport = self.send_transport.lock().unwrap().clone();
        if let Some(transport) = transport {
            transport.send_child(child, request.clone()).await?;
        }
        let mut sends = self.sends.lock().unwrap();
        sends.push((child.session.session.clone(), request));
        if sends.len() == 1 && std::mem::take(&mut *self.not_delivered_first.lock().unwrap()) {
            return Ok(SendReply::new(
                cortexkit_role_llm_runner::send::states::NOT_DELIVERED,
            ));
        }
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some(format!("run-{}", sends.len()));
        if child.session.session.ends_with(":retry1")
            && std::mem::take(&mut *self.hold_retry.lock().unwrap())
        {
            *self.active_reads.lock().unwrap() = None;
        }
        Ok(reply)
    }
    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        let pause = std::mem::take(&mut *self.status_pause.lock().unwrap());
        if pause {
            self.status_started.notify_one();
            self.status_release.notified().await;
        }
        if let Some(state) = *self.status_state.lock().unwrap() {
            return Ok(RunStatus::new(state));
        }
        if let Some(status) = self.status_sample.lock().unwrap().take() {
            return Ok(status);
        }
        match *self.status_refusal.lock().unwrap() {
            Some(code) => Err(ClientError::refused(code, "not known here")),
            None => Err(ClientError::new("run.status unavailable")),
        }
    }
    async fn child_send_status(
        &self,
        _: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendReply, ClientError>> {
        let receipt = self.send_receipt.lock().unwrap();
        let (id, reply) = receipt.as_ref()?;
        self.receipt_queries
            .lock()
            .unwrap()
            .push(request.send_id.clone());
        Some(if id == &request.send_id {
            Ok(reply.clone())
        } else {
            Err(ClientError::refused(
                "unknown_send",
                "the send was not recorded",
            ))
        })
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        *self.reads.lock().unwrap() += 1;
        self.read.notify_one();
        if request.run_id == "run-2" {
            self.retry_read.notify_one();
        }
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
        if let Some(result) = self.catalog_result.lock().unwrap().as_ref() {
            assert_eq!(request.run_id, result.run_id);
            return Ok(result.clone());
        }
        let index: usize = request.run_id["run-".len()..].parse().unwrap();
        let prompt = self.sends.lock().unwrap()[index - 1]
            .1
            .prompt
            .clone()
            .unwrap_or_default();
        let failed = |class: &str, code: &str| {
            RunResult::new(request.run_id.clone(), states::ERROR).with_error(RunError::new(
                class,
                "the run failed",
                code,
            ))
        };
        let facts = mc_mock_runner::child::facts_of(&prompt);
        let later = *self.later_end.lock().unwrap();
        let end = match *self.end.lock().unwrap() {
            _ if request.run_id != "run-1" && later.is_some() => later.unwrap(),
            End::RetryNow if request.run_id != "run-1" => *self.retry_end.lock().unwrap(),
            end => end,
        };
        let mut result = match end {
            End::Failed => failed("provider", "mock"),
            End::HostRefused => failed("host_refused", "host_refused"),
            End::AccountWait => failed("permanent", "account_limit_exhausted"),
            End::RetryNow => {
                let mut result = failed("transient", "transient");
                result.error = result.error.map(|error| error.with_retry_after_secs(0.0));
                result
            }
            End::RetryLater => {
                let mut result = failed("transient", "transient");
                result.awaits = Some(
                    serde_json::from_value(json!({
                        "party": "caller",
                        "since_ms": 0,
                        "next_ms": run::now_ms() as u64 + 2 * 86_400_000,
                    }))
                    .unwrap(),
                );
                result
            }
            end => {
                let mut result = RunResult::new(request.run_id.clone(), states::COMPLETED);
                if end == End::CutOff {
                    result.finish = Some(cortexkit_role_llm_runner::finish::Finish::Length);
                }
                let summary = mc_mock_runner::child::summarize(&prompt);
                let text = if end == End::Invalid {
                    "not a summary".into()
                } else if end == End::Empty {
                    String::new()
                } else if !facts.is_empty() {
                    // The second turn: no memory matches any fact.
                    let decisions: Vec<String> = facts
                            .iter()
                            .map(|(id, _)| {
                                format!(r#"{{"fact_id":{id},"action":"abstain","check":"no memory matches"}}"#)
                            })
                            .collect();
                    mc_mock_runner::child::turn_two_reply(&decisions)
                } else if end == End::WithFact {
                    mc_mock_runner::child::turn_one_reply(&summary.replace(
                            "</output>",
                            "<facts><PROJECT_RULES>\n* [at_compartment=1 messages=2-2] Check the parser.\n</PROJECT_RULES></facts></output>",
                        ))
                } else {
                    mc_mock_runner::child::turn_one_reply(&summary)
                };
                let shape = self.reply_shapes[usize::from(!facts.is_empty())];
                result.final_message = Some(FinalMessage {
                    ordinal: 1,
                    mid: "answer".into(),
                    text: match shape {
                        Some(shape) => shape.apply(&text),
                        None => text,
                    },
                });
                result
            }
        };
        let usage = self
            .usage_by_run
            .lock()
            .unwrap()
            .get(&request.run_id)
            .cloned()
            .unwrap_or_else(|| {
                Some(json!({"steps": 1, "unreported_steps": 0, "input_tokens": 900, "output_tokens": 40}))
            });
        result.usage = usage.map(|value| serde_json::from_value(value).unwrap());
        Ok(result)
    }
    async fn cancel_child_run(&self, _: &Child, run_id: &str) -> Result<bool, ClientError> {
        self.cancels.lock().unwrap().push(run_id.to_owned());
        Ok(*self.cancel_accepted.lock().unwrap())
    }
    async fn child_temperature(&self, _: &Child) -> bool {
        *self.temperature_reads.lock().unwrap() += 1;
        *self.temperature.lock().unwrap()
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
        let _ = self.route(request);
    }
    async fn report_answer(&self, request: ReportRequest) -> Result<(), RouteError> {
        self.route(request)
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
/// as another process's, and a new process starts.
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

/// Mark every first turn as an earlier process's, and start a new process:
/// it reads which chats have one open ([`read_at_start`]).
fn as_earlier_process(db: &ContextDb) {
    by_earlier_process(db);
    read_at_start(db);
}

fn by_earlier_process(db: &ContextDb) {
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

/// The record a new process follows for the session at Setup, if any: a
/// record given up at Setup gives none.
fn follow_of(
    db: &ContextDb,
    job: &Request,
    from: u64,
    cut: Option<u64>,
    pack: Option<&str>,
) -> Option<Follow> {
    match inherited(
        db,
        &job.session,
        from,
        cut,
        pack,
        None,
        &crate::stop_session::Sessions::default(),
    )? {
        Inherited::Follow(follow) => Some(*follow),
        Inherited::GivenUp(_) => None,
    }
}

/// The run that follows the record a new process finds for the session.
fn following(db: &ContextDb, job: &Request) -> Option<Request> {
    let follow = follow_of(db, job, job.from, None, pack().as_deref())?;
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
        crate::context_db::Obsolete::default(),
        10,
    )
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn turn_one_publishes_with_recoverable_reply_framing() {
    for shape in ReplyShape::ALL {
        for follow_after_restart in [false, true] {
            let (_dir, db) = store();
            let mut runner = Runner::new(End::Completed);
            runner.reply_shapes[0] = Some(shape);
            let job = job();
            let request = if follow_after_restart {
                send_and_stop(&runner, &db, &job).await;
                following(&db, &job).unwrap()
            } else {
                job.clone()
            };
            let summarized = run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("{shape:?}, followed={follow_after_restart}: no summary")
                });
            publish(&db, &job, &summarized);
            assert_eq!(states_of(&db), ["published"], "{shape:?}");
            assert_eq!(runner.sends(), 1, "{shape:?} needs no repeat send");
        }
    }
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
        "until",
        "sendDigest",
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
async fn workspace_head_follow_requires_the_first_turns_agent_marker() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let agent = "workspace-head";
    let scope = crate::memory_levels::agent_staging_key(agent);
    db.with_connection(|conn| {
        conn.execute("UPDATE memory_publications SET project_path = ?1", [&scope])?;
        conn.execute(
            "UPDATE memory_stage_attempts SET project_path = ?1, stage_key = json_set(stage_key,'$[0]',?1)",
            [&scope],
        )
    }).unwrap();
    read_at_start(&db);
    let follow = follow_of(&db, &job, job.from, None, pack().as_deref()).unwrap();
    assert!(!follow.matches_memory_scope(&scope, Some(agent)));
    drop(follow);
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_set(request_json,'$.agentMemoryOwner',?1)",
        [agent],
    )).unwrap();
    read_at_start(&db);
    let follow = follow_of(&db, &job, job.from, None, pack().as_deref()).unwrap();
    assert!(follow.matches_memory_scope(&scope, Some(agent)));
    assert!(!follow.matches_memory_scope(&scope, Some("another-agent")));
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
    assert_eq!(states_of(&db), ["dispatched"]);
    let text = log.text();
    assert!(
        text.contains("following a first turn sent before a restart")
            && text.contains("run_state=active"),
        "{text}"
    );
    assert!(
        text.contains("outcome=validated") && text.contains("reason=answered"),
        "{text}"
    );
    assert!(
        !text.contains("published a first turn followed after a restart"),
        "nothing is published before it is stored: {text}"
    );
    publish(&db, &job, &summarized);
    assert_eq!(states_of(&db), ["published"]);
    assert!(
        log.text()
            .contains("published a first turn followed after a restart"),
        "the publication is logged where it is stored"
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
async fn persistent_reasoning_samples_tests_sleeping_clock_run_is_followed_as_active() {
    use crate::summary::persistent_reasoning_corpus::{corpus, reply};

    let Some(dir) = corpus("1.2") else { return };
    let status: RunStatus = reply(&dir, "chatgpt_sleeping.run_status.json");
    assert_eq!(status.state, states::ACTIVE);
    assert!(status.error.is_none());
    assert!(status.awaits.is_none());

    let (_temp, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads_before = *runner.reads.lock().unwrap();
    *runner.active_reads.lock().unwrap() = Some(1);
    *runner.status_sample.lock().unwrap() = Some(status);
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(
        summarized.is_some(),
        "the sleeping run must be followed to completion"
    );
    assert!(runner.status_sample.lock().unwrap().is_none());
    assert!(log.text().contains("run_state=active"), "{}", log.text());
    assert_eq!(*runner.reads.lock().unwrap() - reads_before, 2);
    assert_eq!(runner.sends(), 1);
    assert!(runner.cancels.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_failed_run_is_given_up_unreported_and_sent_again_by_the_next_pass() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    // Nothing for the session to handle: the ordinary path decides.
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=run_not_completed"));
    assert_eq!(runner.sends(), 1);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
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

/// Messages that changed since the send, in their words or only in their
/// ids, give the record up before the prompt is compared.
#[tokio::test(start_paused = true)]
async fn a_chunk_whose_messages_changed_is_given_up() {
    for change in ["words", "ids"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let mut changed = entries("about the build");
        if change == "words" {
            changed = entries("about the release");
        } else {
            changed[1].mid = "another message".into();
        }
        *runner.entries.lock().unwrap() = changed;
        let log = crate::test_log::capture();
        let request = following(&db, &job).unwrap();
        assert!(
            run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .is_none(),
            "{change}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{change}");
        assert!(runner.reports().is_empty(), "{change}");
        assert!(log.text().contains("reason=chunk_changed"), "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unusable_reply_is_given_up_unreported() {
    for (end, reason) in [
        (End::Invalid, "reason=reply_invalid"),
        (End::Empty, "reason=reply_empty"),
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(end);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let log = crate::test_log::capture();
        assert!(run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .is_none());
        assert!(log.text().contains(reason), "{}", log.text());
        assert_eq!(states_of(&db), ["superseded"]);
        assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    }
}

#[tokio::test(start_paused = true)]
async fn a_record_of_another_memory_pack_is_left_as_it_is() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    assert!(inherited(
        &db,
        &job.session,
        job.from,
        None,
        Some("another:pack"),
        None,
        &crate::stop_session::Sessions::default(),
    )
    .is_none());
    // Not given up either: the record is left as it is.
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
        // Each visit is a new process's.
        read_at_start(&db);
        drop(following(&db, &job).unwrap());
        assert_eq!(records(&db)[0].2["recoveryVisits"], visit);
    }
    read_at_start(&db);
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
    // Listed again, as for a Setup that read the list before the first
    // follow took the chat off it: only the claim keeps the two apart.
    read_at_start(&db);
    assert!(following(&db, &job).is_none());
    assert_eq!(records(&db)[0].0, "dispatched");
    drop(first);
    read_at_start(&db);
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
    // Listed, as a record of this process could be if it were read at start.
    read_at_start(&db);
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
        assert!(follow_of(&db, &job, from, cut, pack().as_deref()).is_none());
        assert_eq!(states_of(&db), ["superseded"], "{from} {cut:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_memory_setting_changed_since_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let reads = *runner.reads.lock().unwrap();
    let log = crate::test_log::capture();
    let mut request = following(&db, &job).unwrap();
    request.memory_enabled = false;
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    // Given up before the runner is asked about the run.
    assert_eq!(*runner.reads.lock().unwrap(), reads);
    assert!(log.text().contains("reason=memory_changed"));
}

#[tokio::test(start_paused = true)]
async fn a_reply_cut_off_at_its_limit_is_given_up_unreported() {
    let (_dir, db) = store();
    let runner = Runner::new(End::CutOff);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=reply_cut_off"));
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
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
async fn a_run_still_active_at_the_deadline_is_given_up_unreported() {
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
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
}

#[test]
fn a_retry_child_is_told_from_the_first_one() {
    assert_eq!(retry_of("head:mc-summary:1-4:d:turn-one"), 0);
    assert_eq!(retry_of("head:mc-summary:1-4:d:turn-one:retry2"), 2);
    assert_eq!(
        usage_id("head:mc-summary:1-4:d:turn-one"),
        "head:mc-summary:1-4:d:turn-one:turn1"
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
        memory_pack_digest: None,
        source_digest: "abc".into(),
        until: 12,
        wrapup: true,
        floor_lift: Some(FloorLift {
            mark: Some((4, "m4".into())),
            lifted_before: None,
        }),
    };
    let mut request = json!({"lane": "enabled"});
    shape.write(&mut request);
    assert_eq!(Shape::read(&request), Some(shape));
}

/// Each field of two report bodies, nested ones included, is the same.
fn assert_same_report(first: &Value, again: &Value, path: &str) {
    match (first, again) {
        (Value::Object(first), Value::Object(again)) => {
            let keys: BTreeSet<&String> = first.keys().chain(again.keys()).collect();
            for key in keys {
                assert_same_report(
                    first.get(key).unwrap_or(&Value::Null),
                    again.get(key).unwrap_or(&Value::Null),
                    &format!("{path}.{key}"),
                );
            }
        }
        _ => assert_eq!(first, again, "report field {path}"),
    }
}

/// When a stop reaches a run in [`stop_during`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopAt {
    /// While a follow's first read of the run's state is held.
    Status,
    /// Once the module waits for the run's result.
    Reading,
}

/// Run `request` as a session's summary run and stop the session at `at`.
async fn stop_during(
    runner: &Arc<Runner>,
    db: &Arc<ContextDb>,
    request: Request,
    at: StopAt,
) -> Result<Option<Summarized>, SummaryError> {
    use crate::stop_session::{Kind, Sessions};

    let sessions = Arc::new(Sessions::default());
    let owner = request.session.clone();
    if at == StopAt::Status {
        *runner.status_pause.lock().unwrap() = true;
    }
    let mut work = tokio::spawn({
        let (sessions, runner, db, owner) =
            (sessions.clone(), runner.clone(), db.clone(), owner.clone());
        async move {
            sessions
                .track(
                    &owner,
                    Kind::Summary,
                    None,
                    run::run(runner.as_ref(), Some(db.as_ref()), &request),
                )
                .await
        }
    });
    let reached = async {
        match at {
            StopAt::Status => runner.status_started.notified().await,
            StopAt::Reading => runner.read.notified().await,
        }
    };
    tokio::select! {
        biased;
        () = reached => {}
        result = &mut work => panic!("the run ended before the stop: {result:?}"),
    }
    let stop = tokio::spawn({
        let (sessions, owner) = (sessions.clone(), owner.clone());
        async move { sessions.stop(owner, "stop".into()).await }
    });
    // The stop registers before the held read is let go.
    tokio::task::yield_now().await;
    if at == StopAt::Status {
        runner.status_release.notify_one();
    }
    let result = work.await.unwrap();
    stop.await.unwrap();
    result
}

/// A process that reported a run's success and stopped before the
/// publication was stored: the next process follows the same run and sends
/// the same report, which routing counts once.
#[tokio::test(start_paused = true)]
async fn a_success_reported_before_its_publication_is_counted_once_when_followed() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    let old = run::run(&runner, Some(&db), &job)
        .await
        .unwrap()
        .expect("the old process validated an answer");
    assert_eq!(
        runner.reports().len(),
        1,
        "the old process settled its route"
    );
    assert_eq!(states_of(&db), ["dispatched"]);
    drop(old); // the old process stops before publication
    as_earlier_process(&db);
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let recovered = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the new process reads the same answer");
    assert_eq!(runner.sends(), 1);
    let bodies = runner.bodies("decision-1");
    assert_eq!(bodies.len(), 2, "the follower reports the run too");
    assert_same_report(&bodies[0], &bodies[1], "report");
    assert_eq!(
        runner.reports().len(),
        1,
        "routing counts one report for one run: {:?}",
        runner.reports()
    );
    assert!(
        !log.text().contains("routing refused"),
        "a duplicate is no refusal"
    );
    publish(&db, &job, &recovered);
    assert_eq!(states_of(&db), ["published"]);
}

/// A give-up whose write failed leaves the record open and is not logged as
/// given up; the next process follows the run again and gives it up, and
/// neither process reports it.
#[tokio::test(start_paused = true)]
async fn a_give_up_that_could_not_be_stored_is_tried_again_by_the_next_process() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_supersede BEFORE UPDATE OF state ON memory_stage_attempts
             WHEN OLD.stage='turn_one' AND NEW.state='superseded'
             BEGIN SELECT RAISE(ABORT,'injected supersede failure'); END;",
        )
    })
    .unwrap();
    let log = crate::test_log::capture();
    let first = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &first)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
    let text = log.text();
    assert!(
        text.contains("send record could not be updated")
            && text.contains("error_class=constraint")
            && text.contains("reason=run_not_completed")
            && !text.contains("outcome=given_up"),
        "a give-up that was not stored is not logged as given up: {text}"
    );
    drop(first);
    db.with_connection(|conn| conn.execute_batch("DROP TRIGGER reject_supersede"))
        .unwrap();

    read_at_start(&db); // the next process
    let second = following(&db, &job).expect("the failed write left the record open");
    assert!(run::run(&runner, Some(&db), &second)
        .await
        .unwrap()
        .is_none());
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    assert_eq!(states_of(&db), ["superseded"]);
}
/// A process lost while it follows a run leaves the record open and its
/// claim released; the next process reads and publishes the same run.
#[tokio::test(start_paused = true)]
async fn a_follow_lost_in_flight_is_followed_by_the_next_process() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let first = following(&db, &job).unwrap();
    tokio::select! {
        biased;
        () = runner.read.notified() => {}
        result = run::run(&runner, Some(&db), &first) => panic!("the follow ended: {result:?}"),
    }
    drop(first);
    assert_eq!(records(&db)[0].2["recoveryVisits"], 1);
    assert_eq!(states_of(&db), ["dispatched"]);

    *runner.active_reads.lock().unwrap() = Some(0);
    read_at_start(&db); // the next process
    let second = following(&db, &job).expect("the next process may follow");
    let recovered = run::run(&runner, Some(&db), &second)
        .await
        .unwrap()
        .expect("the same answer is usable");
    assert_eq!(runner.sends(), 1);
    assert_eq!(records(&db)[0].2["recoveryVisits"], 2);
    assert_eq!(runner.reports().len(), 1);
    publish(&db, &job, &recovered);
    assert_eq!(states_of(&db), ["published"]);
}

/// A stop that lands while the follow first reads the run's state is a
/// stop, as in an ordinary run: the run is asked to stop, the session sees
/// a stop rather than a summarizer failure, and the record stays open.
#[tokio::test(start_paused = true)]
async fn a_stop_before_the_follow_reads_its_run_is_a_stop() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    let result = stop_during(&runner, &db, request, StopAt::Status).await;
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "an ordinary stopped run ends SessionStopped; the follow ended {result:?}"
    );
    assert_eq!(states_of(&db), ["dispatched"]);
    assert_eq!(runner.sends(), 1);
    assert_eq!(
        *runner.cancels.lock().unwrap(),
        [RUN],
        "the stop reaches the run"
    );
    assert_eq!(
        runner.reports(),
        [(Outcome::Cancelled, None)],
        "reported as an ordinary stopped run is"
    );
}

/// How a run ends in the tables below.
#[derive(Clone, Copy, Debug)]
enum Case {
    Ends(End),
    /// Ends as named, with no usage reported: the model was not used.
    Free(End),
    /// The first model's run fails; the fallback route's run meets an
    /// account wait.
    FailedThenFallbackWait,
    /// Still active when the follow's deadline passes.
    Deadline,
    /// Stopped while the module waits for it; the runner accepts or
    /// refuses the cancel.
    Stopped {
        cancelled: bool,
    },
}

/// Run `request` to the end `case` names on `runner`.
async fn run_to(
    runner: &Arc<Runner>,
    db: &Arc<ContextDb>,
    request: Request,
    case: Case,
) -> Result<Option<Summarized>, SummaryError> {
    match case {
        Case::Ends(end) => {
            *runner.end.lock().unwrap() = end;
            run::run(runner.as_ref(), Some(db.as_ref()), &request).await
        }
        Case::Free(end) => {
            *runner.end.lock().unwrap() = end;
            // No run reports usage, a fallback route's included.
            {
                let mut usage = runner.usage_by_run.lock().unwrap();
                for run in 1..=8 {
                    usage.insert(format!("run-{run}"), None);
                }
            }
            run::run(runner.as_ref(), Some(db.as_ref()), &request).await
        }
        Case::FailedThenFallbackWait => {
            *runner.end.lock().unwrap() = End::Failed;
            *runner.later_end.lock().unwrap() = Some(End::AccountWait);
            run::run(runner.as_ref(), Some(db.as_ref()), &request).await
        }
        Case::Deadline => {
            *runner.active_reads.lock().unwrap() = None;
            run::run(runner.as_ref(), Some(db.as_ref()), &request).await
        }
        Case::Stopped { cancelled } => {
            *runner.active_reads.lock().unwrap() = None;
            *runner.cancel_accepted.lock().unwrap() = cancelled;
            stop_during(runner, db, request, StopAt::Reading).await
        }
    }
}

/// A followed run that completed with a usable answer, and one the chat's
/// stop ended, are reported as the process that sent the run reports the
/// same end, body for body.
#[tokio::test(start_paused = true)]
async fn a_followed_success_or_stop_is_reported_as_the_process_that_sent_it_reports_it() {
    let table = [
        (Case::Ends(End::Completed), Outcome::Completed),
        (Case::Stopped { cancelled: true }, Outcome::Cancelled),
        (Case::Stopped { cancelled: false }, Outcome::Cancelled),
    ];
    for (case, outcome) in table {
        let job = job();
        // The process that sent the run, to the run's end.
        let (_sent_dir, sent_db) = store();
        let sent_db = Arc::new(sent_db);
        let sent = Arc::new(Runner::new(End::Completed));
        let sent_result = run_to(&sent, &sent_db, job.clone(), case).await;
        // A later process following the same run.
        let (_dir, db) = store();
        let db = Arc::new(db);
        let runner = Arc::new(Runner::new(End::Completed));
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let followed = run_to(&runner, &db, request, case).await;
        let (by_sender, by_follower) = (sent.bodies("decision-1"), runner.bodies("decision-1"));
        assert_eq!(by_sender.len(), 1, "{case:?}: {by_sender:?}");
        assert_eq!(by_follower.len(), 1, "{case:?}: {by_follower:?}");
        assert_eq!(
            by_sender[0]["outcome"],
            serde_json::to_value(&outcome).unwrap(),
            "{case:?}"
        );
        assert_same_report(&by_sender[0], &by_follower[0], &format!("{case:?}"));
        assert_eq!(
            sent_result.is_ok(),
            followed.is_ok(),
            "{case:?}: sent {sent_result:?}, followed {followed:?}"
        );
        if matches!(case, Case::Stopped { .. }) {
            assert!(
                matches!(followed, Err(SummaryError::SessionStopped(_))),
                "{case:?}: {followed:?}"
            );
            assert_eq!(states_of(&db), ["dispatched"], "{case:?}");
        }
    }
}

/// Every end of a followed run but a usable answer or a stop.
const GIVE_UP_ENDS: [Case; 11] = [
    Case::Ends(End::Invalid),
    Case::Ends(End::CutOff),
    Case::Ends(End::Failed),
    Case::Ends(End::HostRefused),
    Case::Ends(End::AccountWait),
    Case::Free(End::AccountWait),
    Case::Ends(End::RetryLater),
    Case::Free(End::RetryLater),
    Case::Ends(End::RetryNow),
    Case::FailedThenFallbackWait,
    Case::Deadline,
];

/// What each end in [`GIVE_UP_ENDS`] hands the session, each followed on a
/// store of its own, named by its end.
pub(crate) async fn given_up_results() -> Vec<(String, Result<Option<Summarized>, SummaryError>)> {
    let mut results = Vec::new();
    for case in GIVE_UP_ENDS {
        let job = job();
        let (_dir, db) = store();
        let db = Arc::new(db);
        let runner = Arc::new(Runner::new(End::Completed));
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        results.push((
            format!("{case:?}"),
            run_to(&runner, &db, request, case).await,
        ));
    }
    results
}

/// Every end of a followed run but a usable answer gives the run up: the
/// record is superseded, nothing is reported to routing, the session gets
/// nothing to handle, and its next ordinary pass sends the chunk once.
#[tokio::test(start_paused = true)]
async fn every_end_but_a_usable_answer_is_given_up_unreported_and_sent_again_once() {
    for case in GIVE_UP_ENDS {
        let job = job();
        let (_dir, db) = store();
        let db = Arc::new(db);
        let runner = Arc::new(Runner::new(End::Completed));
        send_and_stop(&runner, &db, &job).await;
        let request = following(&db, &job).unwrap();
        let followed = run_to(&runner, &db, request, case).await;
        assert!(
            matches!(followed, Ok(None)),
            "{case:?}: nothing for the session to handle: {followed:?}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{case:?}");
        assert!(runner.bodies("decision-1").is_empty(), "{case:?}");
        assert_eq!(runner.sends(), 1, "{case:?}: the follow sent nothing");
        // The ordinary pass, on a runner that answers.
        *runner.end.lock().unwrap() = End::Completed;
        *runner.later_end.lock().unwrap() = None;
        *runner.active_reads.lock().unwrap() = Some(0);
        runner.usage_by_run.lock().unwrap().clear();
        assert!(
            run::run(runner.as_ref(), Some(db.as_ref()), &job)
                .await
                .unwrap()
                .is_some(),
            "{case:?}"
        );
        assert_eq!(runner.sends(), 2, "{case:?}: the next pass sends once");
    }
}

/// The sending process's first run ended in a transient error the sender
/// would retry, and the process stopped before it sent the retry: the
/// record still names the first run. The sender, had it lived, would have
/// retried and reported both runs completed. The follower reports nothing;
/// the ordinary path sends once and reports its own run.
#[tokio::test(start_paused = true)]
async fn a_first_run_the_sender_would_retry_is_given_up_unreported() {
    let job = job();
    // The uninterrupted sender: two sends, both runs reported completed.
    let (_sent_dir, sent_db) = store();
    let sent = Runner::new(End::RetryNow);
    assert!(run::run(&sent, Some(&sent_db), &job)
        .await
        .unwrap()
        .is_some());
    assert_eq!(sent.sends(), 2);
    let by_sender = sent.bodies("decision-1");
    assert_eq!(by_sender.len(), 2, "{by_sender:?}");
    assert!(
        by_sender
            .iter()
            .all(|body| body["outcome"] == serde_json::to_value(Outcome::Completed).unwrap()),
        "{by_sender:?}"
    );

    // Lost after the first run ended and before its retry was sent.
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    send_and_stop(&runner, &db, &job).await;
    assert!(!records(&db)[0].1.as_deref().unwrap().contains(":retry"));
    let request = following(&db, &job).unwrap();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(
        runner.bodies("decision-1").is_empty(),
        "the follower reports nothing for the run"
    );
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.sends(), 1);
    *runner.end.lock().unwrap() = End::Completed;
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2, "the ordinary path sends once");
    assert_eq!(
        runner.reports().len(),
        1,
        "routing counts only the ordinary pass's run"
    );
}
/// A followed first turn's second turn runs in the same child to its end.
#[tokio::test(start_paused = true)]
async fn a_followed_first_turn_runs_its_second_turn_to_its_end() {
    let (_dir, db) = store();
    let runner = Runner::new(End::WithFact);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the run's answer");
    assert_eq!(
        summarized.publication.as_ref().unwrap().candidates.len(),
        1,
        "the answer's fact is a candidate for the second turn"
    );
    publish(&db, &job, &summarized);
    let continuation = summarized.continuation.expect("a second turn");
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: None,
        continuation,
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );
    let sends = runner.sends.lock().unwrap();
    assert_eq!(
        sends.len(),
        2,
        "the second turn is the only send after the restart"
    );
    assert_eq!(sends[1].0, sends[0].0, "in the first turn's child");
}

#[tokio::test(start_paused = true)]
async fn turn_two_after_restart_sends_with_the_first_turns_scope() {
    use subc_protocol::scope::ScopeSelector;

    let (dir, db) = store();
    let root = dir.path().to_str().unwrap().to_owned();
    let mut job = job();
    job.project_root = Some(root.clone());
    let runner = Runner::new(End::WithFact);
    // The runner keeps the child's identity and the scope stamped when it was
    // created. Only ck-mc's transport and registered scopes restart.
    let binding = Arc::new(Mutex::new(None::<(SessionRef, ScopeSelector)>));
    let fresh_transport = || {
        let scopes = Arc::new(ChildScopes::open(crate::MODULE_ID, &db.path).unwrap());
        let published = Arc::new(Recorder::default());
        scopes.set_publisher(published.clone());
        let mut transport = SubcRunnerClient::new(dir.path().join("connection.json"), scopes);
        let binding = binding.clone();
        transport.test_runner_send = Some(Box::new(move |session, scope| {
            let stamp = scope.filter(|scope| {
                published.syncs.lock().unwrap().last().is_some_and(|sync| {
                    sync.1.iter().any(|record| {
                        record.scope_ref == scope.scope_ref
                            && Some(record.scope_epoch) == scope.scope_epoch
                    })
                })
            });
            let mut binding = binding.lock().unwrap();
            if let Some((child, expected)) = binding.as_ref() {
                assert_eq!(session, child, "turn two must reuse the first turn's child");
                if stamp.as_ref() != Some(expected) {
                    return Err(subc_protocol::ErrorBody::new(
                        "scope_owner_mismatch",
                        format!(
                            "this session is scoped to 'reserved:{}' (ref '{}') and accepts sends only from that owner over a route stamped with the same scope",
                            crate::MODULE_ID,
                            expected.scope_ref,
                        ),
                    ));
                }
            } else {
                *binding = Some((session.clone(), stamp.expect("scoped first send")));
            }
            Ok(SendReply::new(states::ACTIVE))
        }));
        Arc::new(transport)
    };
    *runner.send_transport.lock().unwrap() = Some(fresh_transport());
    send_and_stop(&runner, &db, &job).await;
    *runner.send_transport.lock().unwrap() = Some(fresh_transport());

    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the first turn is followed after restart");
    publish(&db, &job, &summarized);
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: Some(root),
        continuation: summarized.continuation.expect("a second turn"),
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );
    assert_eq!(runner.sends(), 2);
}

#[tokio::test(start_paused = true)]
async fn ordinary_coding_sends_keep_their_prompt_and_request_bytes() {
    use sha2::{Digest, Sha256};

    let (_dir, db) = store();
    let runner = Runner::new(End::WithFact);
    let job = job();
    let summarized = run::run(&runner, Some(&db), &job)
        .await
        .unwrap()
        .expect("an ordinary first-turn summary");
    assert_eq!(summarized.publication.as_ref().unwrap().candidates.len(), 1);
    publish(&db, &job, &summarized);
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: None,
        continuation: summarized.continuation.expect("a second turn"),
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );

    let sends = runner.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].0, sends[0].0);
    let expected = [
        (
            "d04506845c328388ebe40afb1c5d4ee31a68202b09c70be0e342450769bc3793",
            "dc3dd525c8ed91fd7cd788f5eede6023ed2a787e10cfdcffa10e962b936d7b47",
        ),
        (
            "1467cea63e2197a4c674d9c2bcc7e629f6d64847a258f42f76d722e0d575a969",
            "baf519a64e1fd5a3baebf646ea4d944857724a245b239f177b78a167a5fa04cd",
        ),
    ];
    for (index, ((_, request), (expected_prompt, expected_body))) in
        sends.iter().zip(expected).enumerate()
    {
        let turn = index + 1;
        let prompt = Sha256::digest(request.prompt_text().as_bytes());
        // The second send ID contains the random publication UUID. Compare
        // canonical JSON with only that transport field removed from both sends.
        let mut canonical = serde_json::to_value(request).unwrap();
        assert!(canonical
            .as_object_mut()
            .unwrap()
            .remove("send_id")
            .is_some());
        let body = Sha256::digest(serde_json::to_vec(&canonical).unwrap());
        eprintln!("ordinary-turn-{turn} prompt={prompt:x} request={body:x}");
        assert_eq!(format!("{prompt:x}"), expected_prompt, "turn {turn} prompt");
        assert_eq!(format!("{body:x}"), expected_body, "turn {turn} request");
    }
}

/// A new build or changed settings that would ask another question give the
/// record up unread: its answer is to the old question.
#[tokio::test(start_paused = true)]
async fn an_answer_to_other_prompt_texts_is_given_up() {
    for change in ["build", "language"] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        if change == "build" {
            db.with_connection(|conn| {
                conn.execute(
                    "UPDATE memory_stage_attempts
                     SET request_json = json_set(request_json, '$.sendDigest', 'an older build')",
                    [],
                )
            })
            .unwrap();
        }
        let log = crate::test_log::capture();
        let mut request = following(&db, &job).unwrap();
        if change == "language" {
            request.language = Some("de".into());
        }
        assert!(
            run::run(&runner, Some(&db), &request)
                .await
                .unwrap()
                .is_none(),
            "{change}"
        );
        assert_eq!(states_of(&db), ["superseded"], "{change}");
        assert!(runner.reports().is_empty(), "{change}");
        assert!(log.text().contains("reason=prompts_changed"), "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn upgrade_does_not_follow_a_turn_one_answer_to_a_prompt_with_an_old_hint() {
    let (_old_dir, old_db) = store();
    let (_dir, db) = store();
    let job = job();
    let runner = Runner::new(End::Completed);
    let hint = "<ctx-search-hint>\nYour memory may contain 1 related fragment:\n- legacyaardvark…\n</ctx-search-hint>";
    let transcript = |separator| {
        let mut entries = entries("about the build");
        entries[0].parts[0].body = PartBody::Text {
            text: format!("message 1 about the build{separator}{hint}").into(),
        };
        entries
    };
    // The unappended control renders the same words the old normalizer
    // sent, without making this test depend on production hint stripping.
    *runner.entries.lock().unwrap() = transcript(" ");
    send_and_stop(&runner, &old_db, &job).await;
    let old = records(&old_db)[0].2["sendDigest"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = transcript("\n\n");
    send_and_stop(&runner, &db, &job).await;
    assert_ne!(records(&db)[0].2["sendDigest"], old);
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.sendDigest', ?1)", [&old],
    )).unwrap();
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(runner.sends(), 1);
    assert!(log.text().contains("reason=prompts_changed"));
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 2);
    assert!(!runner.sends.lock().unwrap()[1]
        .1
        .prompt_text()
        .contains("legacyaardvark"));
}

/// Setup looks its chat up in the list read when the process started: a
/// record that list does not name is not searched for in the store.
#[tokio::test(start_paused = true)]
async fn a_chat_is_looked_up_only_in_the_list_read_at_start() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    read_at_start(&db); // the process starts with nothing open
    start_and_stop(&runner, &db, &job).await;
    by_earlier_process(&db);
    assert!(following(&db, &job).is_none(), "not on the list");
    assert!(
        records(&db)[0].2.get("recoveryVisits").is_none(),
        "the record is not read"
    );
    read_at_start(&db);
    assert!(following(&db, &job).is_some(), "on the next start's list");
}

/// A followed run is marked recovered in its run record; a sent one is not.
#[tokio::test(start_paused = true)]
async fn a_followed_run_is_marked_recovered_in_its_run_record() {
    use crate::search::background::HistorianWriter;
    use crate::summary::telemetry::Record;

    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let followed = Record::start(HistorianWriter::detached(), job.session.clone(), None);
    let summarized = run::run_tracked(&runner, Some(&db), &request, Some(followed.clone()))
        .await
        .unwrap();
    assert!(summarized.is_some());
    assert!(followed.is_recovered());

    let (_sent_dir, sent_db) = store();
    let sent = Record::start(HistorianWriter::detached(), job.session.clone(), None);
    let summarized = run::run_tracked(&runner, Some(&sent_db), &job, Some(sent.clone()))
        .await
        .unwrap();
    assert!(summarized.is_some());
    assert!(!sent.is_recovered());
}

/// The sending process is lost while the run of its first retry is active,
/// before it reported anything: the record names the retry's child and run.
async fn lose_during_retry(runner: &Runner, db: &ContextDb, job: &Request) {
    *runner.hold_retry.lock().unwrap() = true;
    tokio::select! {
        biased;
        () = runner.retry_read.notified() => {}
        result = run::run(runner, Some(db), job) => {
            panic!("the sender ended before it was lost: {result:?}")
        }
    }
    assert_eq!(runner.sends(), 2, "the first run and its retry");
    assert!(records(db)[0].1.as_deref().unwrap().ends_with(":retry1"));
    *runner.active_reads.lock().unwrap() = Some(0);
    as_earlier_process(db);
}

/// A retry's run is given up when its chat is set up, before the runner is
/// read; nothing is reported for its routing decision, and the next pass
/// sends the chunk once.
async fn assert_given_up_unread_and_sent_again_once(
    runner: &Runner,
    db: &ContextDb,
    job: &Request,
) {
    let reads = *runner.reads.lock().unwrap();
    let log = crate::test_log::capture();
    assert!(
        following(db, job).is_none(),
        "a retry's run is not followed"
    );
    assert_eq!(states_of(db), ["superseded"]);
    assert_eq!(
        *runner.reads.lock().unwrap(),
        reads,
        "the runner is not read"
    );
    let text = log.text();
    assert!(
        text.contains("outcome=given_up") && text.contains("reason=retry_run"),
        "{text}"
    );
    assert!(
        runner.bodies("decision-1").is_empty(),
        "nothing is reported"
    );
    *runner.end.lock().unwrap() = End::Completed;
    assert!(run::run(runner, Some(db), job).await.unwrap().is_some());
    assert_eq!(runner.sends(), 3, "the next pass sends once");
    assert!(runner.bodies("decision-1").is_empty());
}

/// A first run that failed transient and paid, then a retry the process
/// was lost during: the sending process would have reported both runs, so
/// the retry is not followed.
#[tokio::test(start_paused = true)]
async fn a_retry_after_a_paid_first_run_is_given_up_unread_and_sent_again_once() {
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    let job = job();
    lose_during_retry(&runner, &db, &job).await;
    assert_given_up_unread_and_sent_again_once(&runner, &db, &job).await;
}

/// An unpaid first run, then a paid retry that meets an account wait after
/// the process was lost: not followed either.
#[tokio::test(start_paused = true)]
async fn a_retry_that_met_an_account_wait_is_given_up_unread_and_sent_again_once() {
    let (_dir, db) = store();
    let runner = Runner::new(End::RetryNow);
    *runner.retry_end.lock().unwrap() = End::AccountWait;
    runner
        .usage_by_run
        .lock()
        .unwrap()
        .insert("run-1".into(), None);
    let job = job();
    lose_during_retry(&runner, &db, &job).await;
    assert_given_up_unread_and_sent_again_once(&runner, &db, &job).await;
}

/// Routing refusing a follower's report is logged with a closed word and
/// does not stop the follow from publishing.
#[tokio::test(start_paused = true)]
async fn a_refused_report_is_logged_and_the_follow_goes_on() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let child = runner.sends.lock().unwrap()[0].0.clone();
    runner.routed.lock().unwrap().insert(
        ("decision-1".into(), format!("run:{child}:turn1")),
        json!({"another": "report"}),
    );
    let log = crate::test_log::capture();
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(summarized.is_some(), "the answer is still used");
    assert!(runner.reports().is_empty(), "nothing counted again");
    let text = log.text();
    assert!(
        text.contains("routing refused a followed first turn's report")
            && text.contains("refusal=report_conflict"),
        "{text}"
    );
}

/// Four messages from ordinal 5, each saying `topic`.
fn entries_at_five(topic: &str) -> Vec<Entry> {
    let mut entries = entries(topic);
    for (offset, entry) in entries.iter_mut().enumerate() {
        entry.ordinal = offset as u64 + 5;
        entry.mid = format!("m{}", entry.ordinal);
        entry.written_at = entry.ordinal;
        for part in &mut entry.parts {
            part.tag = Some(entry.ordinal);
        }
    }
    entries
}

/// A job over messages 5 to 8 after one earlier summary of messages 1 to 4
/// whose text is `text`: the first turn shows it as a session reference.
fn job_after_summary(text: &str) -> Request {
    let mut job = job();
    job.from = 5;
    job.until = 9;
    job.summaries.push(crate::context_db::StoredCompartment {
        sequence: 0,
        start_message: 1,
        end_message: 4,
        start_message_id: "m1".into(),
        end_message_id: "m4".into(),
        title: "Earlier work".into(),
        content: text.into(),
        p1: Some(text.into()),
        importance: 50,
        ..crate::context_db::StoredCompartment::default()
    });
    job
}

/// An earlier summary shown beside the chunk is part of the question: an
/// answer asked beside another text of it is given up, not used.
#[tokio::test(start_paused = true)]
async fn an_answer_asked_beside_another_reference_text_is_given_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = entries_at_five("the new chunk");
    send_and_stop(&runner, &db, &job_after_summary("the old reference text")).await;
    let log = crate::test_log::capture();
    let request = following(&db, &job_after_summary("the replacement reference text"))
        .expect("the record is followed");
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(runner.sends(), 1, "nothing is sent");
    assert!(runner.reports().is_empty());
    assert!(log.text().contains("reason=prompts_changed"));
}

/// The routed model the scripted runner answers with.
fn test_model() -> ModelRef {
    ModelRef::new("test", "model")
}

/// The identity of the first turn this build sends for `job` over
/// `entries` on `model` with `output_tokens`, built as a follower builds it.
async fn identity_of(
    db: &ContextDb,
    job: &Request,
    entries: &[Entry],
    prompts: &Arc<SummaryPrompts>,
    model: &ModelRef,
    output_tokens: u64,
) -> String {
    identity_with(
        &turn_one::Sent::default(),
        db,
        job,
        entries,
        prompts,
        model,
        output_tokens,
    )
}

/// [`identity_of`], for a send that carried what `sent` records.
fn identity_with(
    sent: &turn_one::Sent,
    db: &ContextDb,
    job: &Request,
    entries: &[Entry],
    prompts: &Arc<SummaryPrompts>,
    model: &ModelRef,
    output_tokens: u64,
) -> String {
    let child = Child {
        session: SessionRef::new(
            job.session.runner.clone(),
            job.session.harness.clone(),
            "child",
        ),
        project_root: None,
    };
    let recorded = run::Recorded {
        child: &child,
        model,
        decision_id: "decision-1",
        route_key: "test/model",
        output_tokens,
        window: fit::Window {
            counter: crate::count::Counter::for_model(Some("test/model")),
            context_window: 400_000,
        },
        sent,
    };
    run::rebuild_turn_one(db, job, entries, recorded, prompts)
        .unwrap()
        .expect("a chunk")
        .identity
}

fn prompts() -> Arc<SummaryPrompts> {
    SummaryPrompts::for_context(None).unwrap()
}

#[tokio::test]
async fn a_reference_text_is_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries_at_five("the chunk");
    let identity = |text: &'static str| {
        let (db, entries) = (&db, &entries);
        async move {
            let job = job_after_summary(text);
            identity_of(db, &job, entries, &prompts(), &test_model(), 32_000).await
        }
    };
    assert_ne!(identity("one text").await, identity("another text").await);
}

#[tokio::test]
async fn a_seed_example_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let shown = prompts();
    assert!(
        shown.seeds_per_call > 0 && !shown.seeds.is_empty(),
        "the profile shows seed examples"
    );
    let mut changed = (*shown).clone();
    for seed in &mut changed.seeds {
        seed.block.push_str(" changed");
    }
    assert_ne!(
        identity_of(&db, &job, &entries, &shown, &test_model(), 32_000).await,
        identity_of(
            &db,
            &job,
            &entries,
            &Arc::new(changed),
            &test_model(),
            32_000
        )
        .await
    );
}

/// A first turn carries no memory block: its facts are compared with the
/// memories by the second turn. What memory changes in it is the memory
/// setting, which asks for facts or for none.
#[tokio::test]
async fn the_memory_setting_is_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries("the chunk");
    let mut without = job();
    without.memory_enabled = false;
    assert_ne!(
        identity_of(&db, &job(), &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &without, &entries, &prompts(), &test_model(), 32_000).await
    );
}

/// Message 3 as words the person spoke during a turn: the prompt then marks
/// them and carries the note on that mark.
fn with_mid_turn_words(mut entries: Vec<Entry>) -> Vec<Entry> {
    use cortexkit_role_compaction::read::HostFrame;
    use cortexkit_role_llm_runner::attribution::host_frames::{
        CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD, CLAUDE_CODE_MID_TURN_TAIL,
    };
    entries[2] = Entry::new(
        3,
        "m3",
        Role::System,
        3,
        vec![Part::new(
            "words",
            PartBody::Text {
                text: format!(
                    "{CLAUDE_CODE_MID_TURN_HEAD}message 3 the chunk{CLAUDE_CODE_MID_TURN_TAIL}"
                )
                .into(),
            },
        )
        .with_tag(3)],
    )
    .with_host_frame(
        HostFrame::new(
            "words",
            CLAUDE_CODE_MID_TURN,
            CLAUDE_CODE_MID_TURN_HEAD.len() as u32,
            CLAUDE_CODE_MID_TURN_TAIL.len() as u32,
        ),
        true,
    )
    .unwrap();
    entries
}

#[tokio::test]
async fn the_mid_turn_note_is_part_of_the_identity() {
    let (_dir, db) = store();
    let job = job();
    let plain = entries("the chunk");
    let framed = with_mid_turn_words(plain.clone());
    let counter = crate::count::Counter::for_model(Some("test/model"));
    let marks = |entries: &[Entry]| {
        chunk::build_with(entries, u64::MAX, chunk::Lines::PerMessage, counter)
            .unwrap()
            .marks_mid_turn
    };
    assert!(marks(&framed) && !marks(&plain));
    assert_ne!(
        identity_of(&db, &job, &plain, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &job, &framed, &prompts(), &test_model(), 32_000).await
    );
}

#[tokio::test]
async fn the_output_limit_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 16_000).await
    );
}

#[tokio::test]
async fn the_model_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(
            &db,
            &job,
            &entries,
            &prompts(),
            &ModelRef::new("test", "other"),
            32_000
        )
        .await
    );
}

/// The options a reply is validated with are not in the prompt, but an
/// answer checked under other options is not the answer that was asked for.
#[tokio::test]
async fn the_validation_options_are_part_of_the_identity() {
    let (_dir, db) = store();
    let entries = entries("the chunk");
    let mut emergency = job();
    emergency.emergency = true;
    assert_ne!(
        identity_of(&db, &job(), &entries, &prompts(), &test_model(), 32_000).await,
        identity_of(&db, &emergency, &entries, &prompts(), &test_model(), 32_000).await
    );
}

/// Two module instances opened fresh over the store a send left build the
/// identity the send recorded. (The prompt texts are cached per process, so
/// both instances share them; the restart over the real wire is the proof
/// across processes.)
#[tokio::test(start_paused = true)]
async fn two_fresh_module_instances_build_the_identity_the_send_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let (_, _, request) = records(&db).remove(0);
    assert_eq!(request["routeKey"], "test/model");
    assert_eq!(request["contextWindow"], 400_000);
    let mut sent = job.clone();
    sent.until = request["until"].as_u64().unwrap();
    let entries = runner.entries.lock().unwrap().clone();
    let output_tokens = request["outputTokens"].as_u64().unwrap();
    let mut built = Vec::new();
    for _ in 0..2 {
        let fresh = ContextDb::open(&path).unwrap();
        built.push(
            identity_of(
                &fresh,
                &sent,
                &entries,
                &prompts(),
                &test_model(),
                output_tokens,
            )
            .await,
        );
    }
    assert_eq!(built[0], built[1]);
    assert_eq!(request["sendDigest"].as_str(), Some(built[0].as_str()));
}

/// Four messages, each larger than a chunk's whole budget.
fn large_entries() -> Vec<Entry> {
    (1..=4)
        .map(|ordinal| {
            let mut part = Part::new(
                "p",
                PartBody::Text {
                    text: format!("message {ordinal} {}", "word ".repeat(60_000)).into(),
                },
            );
            part.tag = Some(ordinal);
            let role = if ordinal % 2 == 1 {
                Role::User
            } else {
                Role::Assistant
            };
            Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, vec![part])
        })
        .collect()
}

/// A chunk cut to its budget left messages out. The follower reads the
/// messages up to where the send read them, so it builds the same send and
/// uses the answer.
#[tokio::test(start_paused = true)]
async fn a_chunk_cut_to_its_budget_is_followed_over_the_messages_it_was_built_from() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.entries.lock().unwrap() = large_entries();
    let mut job = job();
    job.force_keep_last_compartment = true;
    send_and_stop(&runner, &db, &job).await;
    let (_, _, recorded) = &records(&db)[0];
    assert_eq!(recorded["hasMore"], true, "{recorded}");
    assert!(recorded["chunkEnd"].as_u64().unwrap() < 4, "{recorded}");
    let log = crate::test_log::capture();
    let request = following(&db, &job).expect("the record is followed");
    let followed = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(followed.is_some(), "{}", log.text());
    assert_eq!(runner.sends(), 1);
}

#[tokio::test]
async fn the_temperature_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let with_temperature = turn_one::Sent {
        temperature: serde_json::Number::from_f64(0.1),
        tools_removed: false,
    };
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_with(
            &with_temperature,
            &db,
            &job,
            &entries,
            &prompts(),
            &test_model(),
            32_000
        )
    );
}

/// A resend after a proven non-delivery leaves the tool list out; the
/// rebuild leaves it out for a record that says so.
#[tokio::test]
async fn the_tool_list_a_resend_left_out_is_part_of_the_identity() {
    let (_dir, db) = store();
    let (job, entries) = (job(), entries("the chunk"));
    let resent = turn_one::Sent {
        temperature: None,
        tools_removed: true,
    };
    assert_ne!(
        identity_of(&db, &job, &entries, &prompts(), &test_model(), 32_000).await,
        identity_with(
            &resent,
            &db,
            &job,
            &entries,
            &prompts(),
            &test_model(),
            32_000
        )
    );
}

/// A run is followed with the temperature it was sent with, whatever the
/// runner declares to the later process, and its answer is published. The
/// follow asks the runner nothing about it.
#[tokio::test(start_paused = true)]
async fn a_run_is_followed_with_the_temperature_it_was_sent_with() {
    for sent_with in [true, false] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        *runner.temperature.lock().unwrap() = sent_with;
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        assert_eq!(
            runner.sends.lock().unwrap()[0].1.runner_params["generation"]
                .get("temperature")
                .is_some(),
            sent_with
        );
        // The later process's runner would choose the other.
        *runner.temperature.lock().unwrap() = !sent_with;
        *runner.temperature_reads.lock().unwrap() = 0;
        let request = following(&db, &job).expect("the record is followed");
        let summarized = run::run(&runner, Some(&db), &request)
            .await
            .unwrap()
            .expect("the answer is used");
        assert_eq!(runner.sends(), 1, "{sent_with}");
        assert_eq!(*runner.temperature_reads.lock().unwrap(), 0, "{sent_with}");
        publish(&db, &job, &summarized);
        assert_eq!(states_of(&db), ["published"], "{sent_with}");
    }
}

/// A record that does not say what was sent, or what the send carried that
/// the store cannot give back, cannot be compared with what this build would
/// send: it is given up before the runner is read.
#[tokio::test(start_paused = true)]
async fn a_record_without_the_identity_of_its_send_is_given_up_unread() {
    for missing in [
        "sendDigest",
        "sentTemperature",
        "toolsRemoved",
        "wrapup",
        "floorLift",
    ] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, ?1)",
                [format!("$.{missing}")],
            )
        })
        .unwrap();
        let reads = *runner.reads.lock().unwrap();
        let log = crate::test_log::capture();
        assert!(following(&db, &job).is_none(), "{missing}");
        assert_eq!(states_of(&db), ["superseded"], "{missing}");
        assert_eq!(
            *runner.reads.lock().unwrap(),
            reads,
            "{missing}: the runner is not read"
        );
        assert!(log.text().contains("reason=record_incomplete"), "{missing}");
    }
}

/// A first send proven not delivered is repeated in the same child with the
/// creation-only tool member removed. The recorded run and an unchanged-store
/// follow should still agree on that actual send's identity.
#[tokio::test(start_paused = true)]
async fn recheck_not_delivered_resend_is_followed_over_unchanged_store() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.not_delivered_first.lock().unwrap() = true;
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    assert_eq!(runner.sends(), 2, "the proven non-delivery is resent once");
    {
        let sends = runner.sends.lock().unwrap();
        assert_eq!(sends[0].1.runner_params["tools"], json!([]));
        assert!(sends[1].1.runner_params.get("tools").is_none());
    }
    let request = following(&db, &job).expect("the record is followed");
    let log = crate::test_log::capture();
    let followed = run::run(&runner, Some(&db), &request).await.unwrap();
    assert!(
        followed.is_some(),
        "the unchanged send should be followed, not given up: {}",
        log.text()
    );
    assert_eq!(runner.sends(), 2, "the follow sends nothing");
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_supersedes_proven_non_delivery() {
    check_catalog_withdrawn_follow(false, false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_reports_paid_usage_once() {
    check_catalog_withdrawn_follow(true, false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_follow_checks_the_send_that_omitted_creation_tools() {
    check_catalog_withdrawn_follow(false, true).await;
}

async fn check_catalog_withdrawn_follow(paid: bool, tools_removed: bool) {
    use run::catalog_withdrawn_tests::vectors;
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.not_delivered_first.lock().unwrap() = tools_removed;
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let sends_before = if tools_removed { 2 } else { 1 };
    assert_eq!(runner.sends(), sends_before);
    let (child, send_id) = {
        let sends = runner.sends.lock().unwrap();
        let (child, send) = sends.last().unwrap();
        assert_eq!(send.runner_params.get("tools").is_none(), tools_removed);
        (child.clone(), send.send_id.clone())
    };
    assert_eq!(
        send_id,
        if tools_removed {
            format!("{child}:not-delivered:1")
        } else {
            child
        }
    );
    let vector = &vectors()["runs"][usize::from(paid)];
    let mut result: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
    result.run_id = format!("run-{sends_before}");
    if !paid {
        let mut receipt: SendReply = serde_json::from_value(vector["send_status"].clone()).unwrap();
        receipt.run_id = Some(result.run_id.clone());
        *runner.send_receipt.lock().unwrap() = Some((send_id.clone(), receipt));
    }
    *runner.catalog_result.lock().unwrap() = Some(result);
    let request = following(&db, &job).expect("the restarted process follows the persisted run");
    let capture = crate::test_log::capture();
    let error = run::run(&runner, Some(&db), &request).await.unwrap_err();
    let wait = match error {
        SummaryError::NeverRan(wait) if !paid => wait,
        SummaryError::PaidThenWait { wait, .. } if paid => wait,
        error => panic!("expected withdrawal wait, got {error:?}"),
    };
    assert_eq!(wait.code, "catalog_withdrawn");
    assert_eq!(wait.until_ms - wait.at_ms, 60_000);
    assert_eq!(states_of(&db), ["superseded"]);
    let log = capture.text();
    assert!(log.contains("reason=catalog_withdrawn"), "{log}");
    assert_eq!(runner.sends(), sends_before);
    assert_eq!(*runner.selects.lock().unwrap(), 1);
    let reports = runner.bodies("decision-1");
    assert_eq!(reports.len(), 1);
    if paid {
        assert!(runner.receipt_queries.lock().unwrap().is_empty());
        assert!(matches!(
            &runner.reports()[..],
            [(Outcome::Failed, Some(_))]
        ));
        assert_eq!(reports[0]["usage"]["input_tokens"], 400);
        assert_eq!(reports[0]["usage"]["cached_input_tokens"], 16_000);
        assert_eq!(reports[0]["usage"]["cache_write_tokens"], 1_000);
        assert_eq!(reports[0]["usage"]["output_tokens"], 220);
    } else {
        assert_eq!(*runner.receipt_queries.lock().unwrap(), [send_id]);
        assert_eq!(runner.reports(), [(Outcome::Cancelled, None)]);
        assert!(reports[0]["usage"].is_null());
    }
    assert!(following(&db, &job).is_none());
}

/// A follow of an active run reads no capability of the runner, and a stop
/// during it ends it within the stop's budget (five seconds in
/// `stop_session`) on the paused clock.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_follow_reads_no_capability_and_ends_within_its_budget() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.temperature_reads.lock().unwrap() = 0;
    *runner.active_reads.lock().unwrap() = None;
    let request = following(&db, &job).unwrap();
    let started = tokio::time::Instant::now();
    let result = stop_during(&runner, &db, request, StopAt::Reading).await;
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "{result:?}"
    );
    assert!(
        started.elapsed() <= std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(*runner.temperature_reads.lock().unwrap(), 0);
}

/// A first turn sent by "Summarize history" says so in its send record, and
/// every first turn keeps the floor lift it spent (ids only), so a later
/// process that follows it counts a publication for the wrap-up and gives a
/// given-up run's lift back.
#[tokio::test(start_paused = true)]
async fn a_runs_send_record_keeps_its_wrapup_and_floor_lift() {
    let lift = FloorLift {
        mark: Some((4, "m4".into())),
        lifted_before: Some("m1".into()),
    };
    for (wrapup, floor_lift) in [(true, None), (false, Some(lift.clone())), (false, None)] {
        let (_dir, db) = store();
        let runner = Runner::new(End::Completed);
        let mut job = job();
        job.trigger = wrapup.then_some("wrapup");
        job.floor_lift.clone_from(&floor_lift);
        send_and_stop(&runner, &db, &job).await;
        let (_, _, request) = &records(&db)[0];
        assert_eq!(request["wrapup"], wrapup, "{request}");
        assert!(request.get("floorLift").is_some(), "{request}");
        let follow = following(&db, &job).expect("followed").follow.unwrap();
        assert_eq!(follow.floor_lift(), floor_lift.as_ref(), "{request}");
    }
}

/// A follow's runner calls are the recorded run's status and result and the
/// transcript reads its rebuild needs: one page for this chunk. It reads no
/// capability, picks no route and sends nothing.
#[tokio::test(start_paused = true)]
async fn a_follow_reads_the_transcript_it_rebuilds_from_and_nothing_else() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_reads.lock().unwrap() = 0;
    *runner.temperature_reads.lock().unwrap() = 0;
    let request = following(&db, &job).unwrap();
    let followed = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the answer is usable");
    assert!(!followed.validated.compartments.is_empty());
    assert_eq!(*runner.transcript_reads.lock().unwrap(), 1, "one page");
    assert_eq!(
        *runner.temperature_reads.lock().unwrap(),
        0,
        "no capability"
    );
    assert_eq!(*runner.selects.lock().unwrap(), 1, "no route is picked");
    assert_eq!(runner.sends(), 1, "nothing is sent");
}

/// A transcript read that fails gives the run up, unreported.
#[tokio::test(start_paused = true)]
async fn a_transcript_read_that_fails_gives_the_run_up() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_fails.lock().unwrap() = true;
    let request = following(&db, &job).unwrap();
    let log = crate::test_log::capture();
    assert!(run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .is_none());
    assert!(log.text().contains("reason=unread"), "{}", log.text());
    crate::reads::test_support::assert_one_failure(
        &log.text(),
        "summary_chunk",
        "none",
        "no_answer",
    );
    assert_eq!(states_of(&db), ["superseded"]);
    assert!(runner.bodies("decision-1").is_empty(), "nothing reported");
    assert_eq!(runner.sends(), 1);
}

/// A stop while the follow's transcript read is held, and never let go,
/// ends the follow within the stop's five-second budget on the paused clock.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_transcript_read_does_not_wait_for_it() {
    use crate::stop_session::{Kind, Sessions};

    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.active_reads.lock().unwrap() = None;
    *runner.cancel_accepted.lock().unwrap() = true;
    *runner.status_state.lock().unwrap() = Some(states::ACTIVE);
    *runner.transcript_pause.lock().unwrap() = true;
    let request = following(&db, &job).unwrap();
    let sessions = Arc::new(Sessions::default());
    let owner = request.session.clone();
    let mut work = tokio::spawn({
        let (sessions, runner, db, owner) =
            (sessions.clone(), runner.clone(), db.clone(), owner.clone());
        async move {
            sessions
                .track(
                    &owner,
                    Kind::Summary,
                    None,
                    run::run(runner.as_ref(), Some(db.as_ref()), &request),
                )
                .await
        }
    });
    tokio::select! {
        biased;
        () = runner.transcript_started.notified() => {}
        result = &mut work => panic!("the follow ended before the transcript read: {result:?}"),
    }
    let started = tokio::time::Instant::now();
    let stop = tokio::spawn({
        let (sessions, owner) = (sessions.clone(), owner.clone());
        async move { sessions.stop(owner, "stop".into()).await }
    });
    let result = work.await.unwrap();
    stop.await.unwrap();
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "{result:?}"
    );
    assert!(started.elapsed() <= std::time::Duration::from_secs(5));
    assert_eq!(runner.sends(), 1);
    assert_eq!(states_of(&db), ["dispatched"]);
}

/// A stop admitted while a give-up's store write is paused, before it asks
/// for a stop, is a stop, as a stop during the status, transcript and result
/// reads is: the follow ends `SessionStopped`, the run is reported cancelled
/// once, and the record stays for a later process.
#[tokio::test(start_paused = true)]
async fn cut_down_stop_during_the_give_up_store_write_is_a_stop() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Failed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let started = tokio::time::Instant::now();
    let (result, reply) = gate::stop_inside_give_up(
        &request.session,
        gate::At::BeforeStopCheck,
        run::run(&runner, Some(&db), &request),
    )
    .await;
    let elapsed = started.elapsed();
    let reply = reply.expect("the give-up paused in its store write");
    let record = states_of(&db);
    let reports = runner.bodies("decision-1");
    assert!(
        matches!(result, Err(SummaryError::SessionStopped(_))),
        "a stop during the store write ended as a give-up: {result:?}; record={record:?}; reports={reports:?}; elapsed={elapsed:?}"
    );
    assert!(elapsed <= std::time::Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(record, ["dispatched"], "a stop keeps the record");
    assert_eq!(reports.len(), 1, "the stop reports cancelled once");
    assert_eq!(runner.reports().len(), 1);
    assert_eq!(runner.reports()[0].0, Outcome::Cancelled);
    // The run had ended before the stop, and the stop says so.
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].outcome, "already_finished");
    assert_eq!(reply.items[0].id.as_deref(), Some(RUN));
}

/// Where a give-up meets a stop of the chat admitted just before its write.
#[derive(Clone, Copy, Debug)]
enum GiveUpSite {
    /// Before the run is read: the memory setting changed since the send.
    MemoryChanged,
    /// While the run's messages are read: they changed since the send.
    ChunkChanged,
    /// After the result is read: the run failed.
    RunNotCompleted,
    /// After the result is read: the reply does not validate.
    ReplyInvalid,
}

/// Every give-up of a running follow asks for a stop immediately before it
/// writes, and a stop admitted by then ends the follow as a stop at that
/// point of an ordinary run ends it. Before the run is read: a stop before
/// the send, with nothing reported. While the run's state and messages are
/// read: the give-up is not written and the result wait meets the stop. Once
/// the result is read: a stop in the result wait, reported cancelled once.
/// Each keeps the record for a later process, and sends nothing.
#[tokio::test(start_paused = true)]
async fn a_stop_admitted_before_any_give_up_is_written_is_a_stop() {
    for site in [
        GiveUpSite::MemoryChanged,
        GiveUpSite::ChunkChanged,
        GiveUpSite::RunNotCompleted,
        GiveUpSite::ReplyInvalid,
    ] {
        let end = match site {
            GiveUpSite::RunNotCompleted => End::Failed,
            GiveUpSite::ReplyInvalid => End::Invalid,
            GiveUpSite::MemoryChanged | GiveUpSite::ChunkChanged => End::Completed,
        };
        let (_dir, db) = store();
        let runner = Runner::new(end);
        let job = job();
        send_and_stop(&runner, &db, &job).await;
        let mut request = following(&db, &job).unwrap();
        match site {
            GiveUpSite::MemoryChanged => request.memory_enabled = false,
            GiveUpSite::ChunkChanged => {
                *runner.entries.lock().unwrap() = entries("about the release");
            }
            GiveUpSite::RunNotCompleted | GiveUpSite::ReplyInvalid => {}
        }
        let (result, reply) = gate::stop_inside_give_up(
            &request.session,
            gate::At::BeforeStopCheck,
            run::run(&runner, Some(&db), &request),
        )
        .await;
        let reply = reply.unwrap_or_else(|| panic!("{site:?}: no give-up paused"));
        assert!(
            matches!(result, Err(SummaryError::SessionStopped(_))),
            "{site:?}: {result:?}"
        );
        assert_eq!(states_of(&db), ["dispatched"], "{site:?}");
        assert_eq!(runner.sends(), 1, "{site:?}");
        let (reported, item) = match site {
            // Nothing was read, so nothing is reported, and the stop found
            // no run to stop.
            GiveUpSite::MemoryChanged => (vec![], ("stopped", None)),
            _ => (
                vec![Outcome::Cancelled],
                ("already_finished", Some(RUN.to_owned())),
            ),
        };
        let outcomes: Vec<Outcome> = runner.reports().into_iter().map(|(o, _)| o).collect();
        assert_eq!(outcomes, reported, "{site:?}");
        assert_eq!(
            (reply.items[0].outcome.as_str(), reply.items[0].id.clone()),
            item,
            "{site:?}"
        );
    }
}

/// A stop admitted once a give-up's step is over finds the follow ended,
/// wherever it gave up: the record is given up, nothing is reported, and the
/// stop is answered at once as a stop of a run that had already finished,
/// never as one it stopped or could not stop. The chat then has no run; what
/// such a stop does to it is the ordinary stop of an idle chat (see the
/// session's test of the same name).
#[tokio::test(start_paused = true)]
async fn a_stop_admitted_after_the_give_up_asked_finds_the_follow_ended() {
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::AfterTheEnding).await;
        assert_follow_ended(site, &result, reply.as_deref(), &db, &runner);
    }
}

/// The stop question and the give-up's write are one step under the lock
/// that admits stops: a stop requested while the step runs is admitted only
/// after the record is written, and finds the follow ended, wherever it gave
/// up. No stop comes between the question and the write.
#[tokio::test(start_paused = true)]
async fn a_stop_requested_while_a_give_up_is_written_finds_the_follow_ended() {
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::InsideTheEnding).await;
        assert_follow_ended(site, &result, reply.as_deref(), &db, &runner);
    }
}

/// A stop admitted at the last point before a give-up's step, when the
/// give-up has chosen to give up and holds the store's connection, is a stop:
/// before the runner is read, while its run is read, and after its result
/// is read. The follow ends `SessionStopped`, keeps its record, and the stop
/// reply agrees with the ending, as for a stop admitted earlier.
#[tokio::test(start_paused = true)]
async fn final_stop_after_the_check_but_before_a_pre_result_give_up_write_is_a_stop() {
    let mut wrong_endings = Vec::new();
    for site in GIVE_UP_SITES {
        let (result, reply, db, runner, _dir) = stop_at(site, gate::At::BeforeStopLock).await;
        let reply = reply.unwrap_or_else(|| panic!("{site:?}: no give-up paused"));
        let record = states_of(&db);
        let reports: Vec<Outcome> = runner.reports().into_iter().map(|(o, _)| o).collect();
        let item = (reply.items[0].outcome.clone(), reply.items[0].id.clone());
        let expected = match site {
            GiveUpSite::MemoryChanged => (vec![], ("stopped".to_owned(), None)),
            _ => (
                vec![Outcome::Cancelled],
                ("already_finished".to_owned(), Some(RUN.to_owned())),
            ),
        };
        if !matches!(result, Err(SummaryError::SessionStopped(_)))
            || record != ["dispatched"]
            || (reports.clone(), item.clone()) != expected
        {
            wrong_endings.push((site, format!("{result:?}"), record, reports, item));
        }
    }
    assert!(
        wrong_endings.is_empty(),
        "stops admitted before the give-up marks were written became give-ups: {wrong_endings:?}"
    );
}

const GIVE_UP_SITES: [GiveUpSite; 4] = [
    GiveUpSite::MemoryChanged,
    GiveUpSite::ChunkChanged,
    GiveUpSite::RunNotCompleted,
    GiveUpSite::ReplyInvalid,
];

/// Follow a record that gives its run up at `site`, and admit a stop of the
/// chat while the give-up is paused `at`.
async fn stop_at(
    site: GiveUpSite,
    at: gate::At,
) -> (
    Result<Option<Summarized>, SummaryError>,
    Option<Arc<cortexkit_role_tool_provider::stop_session::StopSessionReply>>,
    ContextDb,
    Runner,
    tempfile::TempDir,
) {
    let end = match site {
        GiveUpSite::RunNotCompleted => End::Failed,
        GiveUpSite::ReplyInvalid => End::Invalid,
        GiveUpSite::MemoryChanged | GiveUpSite::ChunkChanged => End::Completed,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let runner = Runner::new(end);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let mut request = following(&db, &job).unwrap();
    match site {
        GiveUpSite::MemoryChanged => request.memory_enabled = false,
        GiveUpSite::ChunkChanged => {
            *runner.entries.lock().unwrap() = entries("about the release");
        }
        GiveUpSite::RunNotCompleted | GiveUpSite::ReplyInvalid => {}
    }
    let (result, reply) =
        gate::stop_inside_give_up(&request.session, at, run::run(&runner, Some(&db), &request))
            .await;
    (result, reply, db, runner, dir)
}

/// The follow gave its run up and a later stop found it ended.
fn assert_follow_ended(
    site: GiveUpSite,
    result: &Result<Option<Summarized>, SummaryError>,
    reply: Option<&cortexkit_role_tool_provider::stop_session::StopSessionReply>,
    db: &ContextDb,
    runner: &Runner,
) {
    let reply = reply.unwrap_or_else(|| panic!("{site:?}: the give-up never paused"));
    assert!(matches!(result, Ok(None)), "{site:?}: {result:?}");
    assert_eq!(states_of(db), ["superseded"], "{site:?}");
    assert!(runner.reports().is_empty(), "{site:?}: nothing reported");
    assert_eq!(runner.sends(), 1, "{site:?}");
    assert_eq!(
        reply.items.len(),
        1,
        "{site:?}: the stop is answered, not lost"
    );
    assert_eq!(reply.items[0].outcome, "already_finished", "{site:?}");
    assert_eq!(reply.items[0].id.as_deref(), Some(RUN), "{site:?}");
}

fn final_context_tables(db: &ContextDb) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
    db.with_connection(|conn| {
        let names = {
            let mut statement = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let mut tables = std::collections::BTreeMap::new();
        for name in names {
            let quoted = name.replace('"', "\"\"");
            let mut statement = conn.prepare(&format!("SELECT * FROM \"{quoted}\"")).unwrap();
            let columns = statement.column_count();
            let rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            let value = row.get::<_, rusqlite::types::Value>(column)?;
                            Ok::<String, rusqlite::Error>(format!("{value:?}"))
                        })
                        .collect::<Result<Vec<_>, rusqlite::Error>>()
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            tables.insert(name, rows);
        }
        tables
    })
}

/// A non-stop give-up writes its own send record and no other context.db
/// table: no compartment, memory, search, health or other store-wide state.
#[tokio::test(start_paused = true)]
async fn final_give_up_writes_no_context_table_but_its_send_record() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let runner = Arc::new(Runner::new(End::Completed));
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    let request = following(&db, &job).unwrap();
    let before = final_context_tables(&db);
    let result = run_to(&runner, &db, request, Case::Ends(End::Failed)).await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    let after = final_context_tables(&db);
    let changed: Vec<&str> = before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|name| before.get(*name) != after.get(*name))
        .map(String::as_str)
        .collect();
    assert_eq!(
        changed,
        ["memory_stage_attempts"],
        "changed tables: {changed:?}"
    );
}

/// A failed transcript read is already the reason to give up. It must not
/// wait for the result and then read the same failing transcript a second time.
#[tokio::test(start_paused = true)]
async fn final_transcript_failure_gives_up_without_a_second_transcript_read() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    let job = job();
    send_and_stop(&runner, &db, &job).await;
    *runner.transcript_fails.lock().unwrap() = true;
    *runner.transcript_reads.lock().unwrap() = 0;
    let request = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &request).await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert_eq!(states_of(&db), ["superseded"]);
    assert_eq!(*runner.transcript_reads.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_followed_run_refused_for_its_spending_placement_stops_and_books_the_hold() {
    use crate::summary::placement_tests::{
        run_result as broca_result, run_status as broca_status, thalamus_run_result,
        thalamus_run_status,
    };

    for source in [
        "broca placement",
        "broca resumed",
        "thalamus first-question",
        "thalamus after-a-pause",
    ] {
        // Through `run.status` on first read after the restart.
        {
            let (_dir, db) = store();
            let runner = Runner::new(End::Completed);
            let job = job();
            send_and_stop(&runner, &db, &job).await;
            let status = match source {
                "broca placement" => broca_status("placement"),
                "broca resumed" => broca_status("resumed"),
                "thalamus first-question" => thalamus_run_status("first-question"),
                _ => thalamus_run_status("after-a-pause"),
            };
            *runner.status_sample.lock().unwrap() = Some(status);
            let request = following(&db, &job).expect("the record is followed");
            let error = run::run(&runner, Some(&db), &request)
                .await
                .expect_err("a placement refusal is never a fresh summary");
            assert!(
                matches!(&error, SummaryError::NeverRan(wait) if wait.is_placement_changed()),
                "{source} run.status: {error:?}"
            );
            assert_eq!(runner.sends(), 1, "{source}: sends nothing again");
            assert_eq!(
                *runner.selects.lock().unwrap(),
                1,
                "{source}: picks no route"
            );
            assert!(
                runner.reports().is_empty(),
                "{source}: reports nothing against route"
            );
            assert_eq!(
                states_of(&db),
                ["superseded"],
                "{source}: old record closed"
            );
        }

        // Through `run.result` once the run is followed, after status says active.
        {
            let (_dir, db) = store();
            let runner = Runner::new(End::Completed);
            let job = job();
            send_and_stop(&runner, &db, &job).await;
            let mut result = match source {
                "broca placement" => broca_result("placement"),
                "broca resumed" => broca_result("resumed"),
                "thalamus first-question" => thalamus_run_result("first-question"),
                _ => thalamus_run_result("after-a-pause"),
            };
            result.run_id = RUN.into();
            *runner.catalog_result.lock().unwrap() = Some(result);
            *runner.status_state.lock().unwrap() = Some(states::ACTIVE);
            let request = following(&db, &job).expect("the record is followed");
            let error = run::run(&runner, Some(&db), &request)
                .await
                .expect_err("a placement refusal is never a fresh summary");
            assert!(
                matches!(&error, SummaryError::NeverRan(wait) if wait.is_placement_changed()),
                "{source} run.result: {error:?}"
            );
            assert_eq!(runner.sends(), 1, "{source}: sends nothing again");
            assert_eq!(
                *runner.selects.lock().unwrap(),
                1,
                "{source}: picks no route"
            );
            assert!(
                runner.reports().is_empty(),
                "{source}: reports nothing against route"
            );
            assert_eq!(
                states_of(&db),
                ["superseded"],
                "{source}: old record closed"
            );
        }
    }
}
