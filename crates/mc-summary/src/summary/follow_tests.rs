//! Following a first turn across a module restart, with a scripted runner.
//!
//! A test's "earlier module process" is a first-turn run that is dropped once
//! the runner has named its run and the module has started reading it; the
//! send record it kept is then marked as written by another process, as a
//! record a restart leaves behind is. No test waits on real time: the clock
//! is paused wherever a run polls.

#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::VecDeque;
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
use crate::routing::RouteError;
use crate::summary::reply_object::tests::Shape as ReplyShape;
use crate::summary::run::account_wait_send_tests;

/// A pause inside a give-up's store write ([`supersede`]), so a test can
/// admit a stop of the chat at an exact point of it.
#[cfg(test)]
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

pub const PROJECT: &str = "project";
pub const RUN: &str = "run-1";

/// How a run the scripted runner started ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Completed with a summary of what it was sent.
    Completed,
    /// Completed with a summary that states a fact, which a second turn
    /// then checks.
    WithFact,
    /// Completed with text that is no first-turn reply.
    Invalid,
    /// Completed without any text.
    Empty,
    Missing,
    Unknown,
    /// Completed with a reply cut off at its output limit.
    CutOff,
    /// Ended with a provider error.
    Failed,
    /// Ended refused by the host before the words reached it.
    HostRefused,
    /// Ended because the account had no room.
    AccountWait,
    ScopeEnded,
    /// Ended transient, with the runner's next try past the run's deadline.
    RetryLater,
    /// Ended transient, with a retry allowed at once: the sender retries in
    /// another child, whose run ends as `retry_end` says.
    RetryNow,
}

/// A report as routing keys it: its decision and its delivery key.
type ReportKey = (String, String);

pub struct Runner {
    entries: Mutex<Vec<Entry>>,
    reply_shapes: [Option<ReplyShape>; 2],
    /// Result reads answered `active` before the run ends; `None` holds it
    /// active for good.
    active_reads: Mutex<Option<usize>>,
    end: Mutex<End>,
    /// What `run.status` answers: `None` serves no status, as an older
    /// runner; a refusal code names a child or run the runner doesn't know.
    pub status_refusal: Mutex<Option<&'static str>>,
    pub result_refusal: Mutex<Option<&'static str>>,
    result_attempts: Mutex<usize>,
    /// A state `run.status` answers with instead.
    pub status_state: Mutex<Option<&'static str>>,
    pub status_sample: Mutex<Option<RunStatus>>,
    /// Hold the next `run.status` read until `status_release`, after
    /// signalling `status_started`.
    status_pause: Mutex<bool>,
    status_started: tokio::sync::Notify,
    status_release: tokio::sync::Notify,
    pub send_transport: Mutex<Option<SendHook>>,
    queued_send: Mutex<bool>,
    queued: tokio::sync::Notify,
    lost_receipt: Mutex<bool>,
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
    pub catalog_result: Mutex<Option<RunResult>>,
    pub payer_scope_refusal: Mutex<Option<&'static str>>,
    pub payer_unscoped_refusal: Mutex<Option<&'static str>>,
    pub unscoped_queries: Mutex<Vec<(String, String)>>,
    payer_reads: Mutex<Vec<crate::client::Payer>>,
    linked: bool,
    send_receipt: Mutex<Option<(String, SendReply)>>,
    receipt_queries: Mutex<Vec<String>>,
    /// Whether the runner declares sampling temperature.
    temperature: Mutex<bool>,
    /// How many times the runner was asked whether it takes a temperature.
    temperature_reads: Mutex<usize>,
    /// Answer the first send `not_delivered`, so the module resends it.
    not_delivered_first: Mutex<bool>,
    payer_non_delivery: Mutex<VecDeque<&'static str>>,
    /// How many transcript reads the runner answered.
    transcript_reads: Mutex<usize>,
    /// Refuse transcript reads.
    transcript_fails: Mutex<bool>,
    /// Hold the next transcript read for good, after signalling
    /// `transcript_started`.
    transcript_pause: Mutex<bool>,
    transcript_started: tokio::sync::Notify,
    pub selects: Mutex<usize>,
    /// Every report body received, in order.
    received: Mutex<Vec<Value>>,
    /// The first body of each key, as routing keeps it.
    routed: Mutex<HashMap<ReportKey, Value>>,
    /// The reports routing counted: outcome and usage run id.
    reports: Mutex<Vec<(Outcome, Option<String>)>>,
}

impl Runner {
    pub fn new(end: End) -> Self {
        Self {
            entries: Mutex::new(entries("about the build")),
            reply_shapes: [None; 2],
            active_reads: Mutex::new(Some(0)),
            end: Mutex::new(end),
            status_refusal: Mutex::new(None),
            result_refusal: Mutex::new(None),
            result_attempts: Mutex::new(0),
            status_state: Mutex::new(None),
            status_sample: Mutex::new(None),
            status_pause: Mutex::new(false),
            status_started: tokio::sync::Notify::new(),
            status_release: tokio::sync::Notify::new(),
            send_transport: Mutex::default(),
            queued_send: Mutex::new(false),
            queued: tokio::sync::Notify::new(),
            lost_receipt: Mutex::new(false),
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
            payer_scope_refusal: Mutex::default(),
            payer_unscoped_refusal: Mutex::default(),
            unscoped_queries: Mutex::default(),
            payer_reads: Mutex::default(),
            linked: false,
            send_receipt: Mutex::default(),
            receipt_queries: Mutex::default(),
            temperature: Mutex::new(false),
            temperature_reads: Mutex::new(0),
            not_delivered_first: Mutex::new(false),
            payer_non_delivery: Mutex::default(),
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

    pub fn sends(&self) -> usize {
        self.sends.lock().unwrap().len()
    }

    pub fn set_entries(&self, entries: &[Entry]) {
        *self.entries.lock().unwrap() = entries.to_vec();
    }

    /// The reports routing counted.
    pub fn reports(&self) -> Vec<(Outcome, Option<String>)> {
        self.reports.lock().unwrap().clone()
    }

    /// Every report body received for `decision`, counted or not.
    #[cfg(test)]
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
pub(super) fn entries(topic: &str) -> Vec<Entry> {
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
            transport(child.clone(), request.clone()).await?;
        }
        let mut sends = self.sends.lock().unwrap();
        sends.push((child.session.session.clone(), request));
        if std::mem::take(&mut *self.queued_send.lock().unwrap()) {
            self.queued.notify_one();
            return Ok(SendReply::new("pending").with_submission_id("queued-summary"));
        }
        if let Some(reason) = self.payer_non_delivery.lock().unwrap().pop_front() {
            let mut reply = SendReply::new(cortexkit_role_llm_runner::send::states::NOT_DELIVERED);
            reply.reason = Some(reason.into());
            return Ok(reply);
        }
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
        if let Some(code) = *self.payer_scope_refusal.lock().unwrap() {
            return Err(ClientError::refused(
                code,
                "the mock scoped route refused the read",
            ));
        }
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
        if *self.lost_receipt.lock().unwrap() {
            return Some(Err(ClientError::refused(
                crate::client::OUTCOME_UNKNOWN,
                "the receipt was lost",
            )));
        }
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

    async fn retract_child_send(
        &self,
        _: &Child,
        submission: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        assert_eq!(submission, "queued-summary");
        Ok(crate::client::ChildRetract::AlreadyStarted)
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        *self.result_attempts.lock().unwrap() += 1;
        self.payer_reads.lock().unwrap().push(child.payer.clone());
        if let Some(code) = *self.result_refusal.lock().unwrap() {
            return Err(ClientError::refused(
                code,
                "the mock could not read the result",
            ));
        }
        if let Some(code) = *self.payer_scope_refusal.lock().unwrap() {
            return Err(ClientError::refused(
                code,
                "the mock scoped route refused the result",
            ));
        }
        self.result(child, request).await
    }
    async fn child_result_unscoped(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.unscoped_queries
            .lock()
            .unwrap()
            .push((child.session.session.clone(), request.run_id.clone()));
        if let Some(code) = *self.payer_unscoped_refusal.lock().unwrap() {
            return Err(ClientError::refused(
                code,
                "the mock unscoped route refused the result",
            ));
        }
        self.result(child, request).await
    }
    async fn child_send_status_unscoped(
        &self,
        child: &Child,
        request: SendStatusRequest,
    ) -> Result<SendReply, ClientError> {
        self.child_send_status(child, request)
            .await
            .unwrap_or_else(|| Err(ClientError::refused("unsupported", "no receipt")))
    }
    async fn child_is_linked(&self, _: &Child) -> bool {
        self.linked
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

impl Runner {
    async fn result(&self, _: &Child, request: RunResultRequest) -> Result<RunResult, ClientError> {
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
            End::ScopeEnded => failed("permanent", "scope_ended"),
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
            End::Unknown => RunResult::new(request.run_id.clone(), "unknown"),
            End::Missing => RunResult::new(request.run_id.clone(), states::COMPLETED),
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

pub fn job() -> Request {
    let mut job = account_wait_send_tests::job();
    job.project = Some(PROJECT.into());
    job.memory_enabled = true;
    job.auto_promote = true;
    job
}

pub fn store() -> (tempfile::TempDir, ContextDb) {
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
pub async fn send_and_stop(runner: &Runner, db: &ContextDb, job: &Request) {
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
pub(super) fn as_earlier_process(db: &ContextDb) {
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

pub fn states_of(db: &ContextDb) -> Vec<String> {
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
pub fn following(db: &ContextDb, job: &Request) -> Option<Request> {
    let follow = follow_of(db, job, job.from, None, pack().as_deref())?;
    let mut request = job.clone();
    let (_, last) = follow.chunk();
    request.until = last + 1;
    request.follow = Some(follow);
    Some(request)
}

pub fn publish(db: &ContextDb, job: &Request, summarized: &Summarized) {
    db.publish_summaries_with_receipt(
        &job.session.harness,
        &job.session.session,
        &summarized.validated.compartments,
        summarized.publication.as_ref(),
        &crate::context_db::Recall::default(),
        crate::context_db::Obsolete::default(),
        None,
        10,
    )
    .unwrap();
}

pub type SendHook = Arc<
    dyn Fn(
            Child,
            SendRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SendReply, ClientError>> + Send>,
        > + Send
        + Sync,
>;

/// When a stop reaches a run in [`stop_during`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub(super) enum StopAt {
    /// While a follow's first read of the run's state is held.
    Status,
    /// Once the module waits for the run's result.
    Reading,
}

/// Run `request` as a session's summary run and stop the session at `at`.
#[cfg(test)]
pub(super) async fn stop_during(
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

/// How a run ends in the tables below.
#[derive(Clone, Copy, Debug)]
pub(super) enum Case {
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
    #[cfg(test)]
    Stopped {
        cancelled: bool,
    },
}

/// Run `request` to the end `case` names on `runner`.
pub(super) async fn run_to(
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
        #[cfg(test)]
        Case::Stopped { cancelled } => {
            *runner.active_reads.lock().unwrap() = None;
            *runner.cancel_accepted.lock().unwrap() = cancelled;
            stop_during(runner, db, request, StopAt::Reading).await
        }
    }
}

/// Every end of a followed run but a usable answer or a stop.
pub(super) const GIVE_UP_ENDS: [Case; 11] = [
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
pub async fn given_up_results() -> Vec<(String, Result<Option<Summarized>, SummaryError>)> {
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

#[cfg(test)]
#[path = "follow_case_tests.rs"]
mod cases;

#[path = "payer_follow_tests.rs"]
#[cfg(test)]
mod payer_follow_tests;

#[cfg(test)]
#[path = "summary_only_follow_tests.rs"]
mod summary_only_follow_tests;

#[cfg(test)]
#[path = "summary_only_payer_follow_tests.rs"]
mod summary_only_payer_follow_tests;
