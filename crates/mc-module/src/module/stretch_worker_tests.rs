use super::*;
use crate::client::{Child, ClientError};
use crate::summary::stretch::HistoryStretch;
use crate::summary::validate::ValidatedCompartment;
use cortexkit_role_compaction::{
    notice::Conditions,
    part::{Part, PartBody},
    read::{Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{FinalMessage, RunError, RunResult, RunResultRequest, RunStatus, RunStatusRequest},
    send::{SendReply, SendRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest},
};
use std::path::PathBuf;
use tokio::sync::{Notify, Semaphore};

#[path = "personal_stretch_tests.rs"]
mod personal_stretch;

const VALID: &str = "=== P1 ===\nEarlier changes and follow-up.\n=== P2 ===\nEarlier work and follow-up.\n=== P3 ===\nEarlier work.\n=== P4 ===\nWork.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Stretch,
    Shorten,
    Ordinary,
}

#[derive(Clone, Copy, PartialEq)]
enum StretchRead {
    Normal,
    Failed,
    FailedAfterStatus,
    FailedFirstRoute,
    AccountRefused,
}

#[derive(Clone)]
struct MockRunner(Arc<Trace>);

struct Trace {
    entries: Mutex<Vec<Entry>>,
    offered: Mutex<Vec<(SessionRef, View)>>,
    sends: Mutex<Vec<(SessionRef, Turn, SendRequest)>>,
    sent: Notify,
    stretch_updated: Arc<Notify>,
    next_decision: AtomicUsize,
    route_tries: AtomicUsize,
    hold_selection: AtomicBool,
    selection_started: Notify,
    selection_release: Semaphore,
    report_started: Notify,
    report_release: Semaphore,
    hold: Mutex<Option<Turn>>,
    release: Semaphore,
    invalid: AtomicBool,
    stretch_read: Mutex<StretchRead>,
    stretch_status_read: AtomicBool,
    over_first: bool,
    host_refused: AtomicBool,
    catalog_refused: AtomicBool,
    /// How the run of a required shortening ends.
    required_shorten: Mutex<Option<RunResult>>,
    /// The context window every route reports.
    window: std::sync::atomic::AtomicU64,
    cleanup: AtomicUsize,
    app: personal_stretch::App,
}

impl MockRunner {
    fn new(hold: Option<Turn>) -> Self {
        let trace = Trace {
            entries: Mutex::default(),
            offered: Mutex::default(),
            sends: Mutex::default(),
            sent: Notify::new(),
            stretch_updated: Arc::new(Notify::new()),
            next_decision: AtomicUsize::new(0),
            route_tries: AtomicUsize::new(0),
            hold_selection: AtomicBool::new(false),
            selection_started: Notify::new(),
            selection_release: Semaphore::new(0),
            report_started: Notify::new(),
            report_release: Semaphore::new(0),
            hold: Mutex::new(hold),
            release: Semaphore::new(0),
            invalid: AtomicBool::new(false),
            stretch_read: Mutex::new(StretchRead::Normal),
            stretch_status_read: AtomicBool::new(false),
            over_first: hold == Some(Turn::Shorten),
            host_refused: AtomicBool::new(false),
            catalog_refused: AtomicBool::new(false),
            required_shorten: Mutex::new(None),
            window: std::sync::atomic::AtomicU64::new(400_000),
            cleanup: AtomicUsize::new(0),
            app: Default::default(),
        };
        let runner = Self(Arc::new(trace));
        set_entries(&runner, 30, 1);
        runner
    }

    fn latest_view(&self, session: &SessionRef) -> Option<View> {
        self.0
            .offered
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(owner, _)| owner == session)
            .map(|(_, view)| view.clone())
    }

    fn sends(&self) -> Vec<Turn> {
        self.0
            .sends
            .lock()
            .unwrap()
            .iter()
            .map(|(_, turn, _)| *turn)
            .collect()
    }

    async fn wait_for(&self, count: usize) {
        wait_for_event(async {
            while self.sends().len() < count {
                self.0.sent.notified().await;
            }
        })
        .await
        .unwrap_or_else(|| panic!("wanted {count} sends, saw {:?}", self.sends()));
    }

    async fn wait_for_stretch_update(&self, mut condition: impl FnMut() -> bool) {
        wait_for_event(async {
            while !condition() {
                self.0.stretch_updated.notified().await;
            }
        })
        .await
        .expect("the stretch store did not reach the expected state");
    }
}

impl RunnerClient for MockRunner {
    async fn own_app_call(
        &self,
        method: &str,
        params: Value,
        _: Duration,
        check: Option<crate::client::DispatchCheck>,
    ) -> Result<Value, ClientError> {
        assert!(check.is_none_or(|check| check()));
        self.0.app.call(self, method, params).await
    }

    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let entries = self.0.entries.lock().unwrap();
        let mut head = Head::new();
        head.newest = entries.last().map(cursor);
        let rows = entries
            .iter()
            .filter(|entry| match &request.select {
                Select::After { after_ordinal, .. } => entry.ordinal > after_ordinal.unwrap_or(0),
                Select::Mids { mids } => mids.contains(&entry.mid),
                _ => false,
            })
            .cloned()
            .collect();
        Ok(ReadPage::new(rows, head))
    }

    async fn apply_view(
        &self,
        session: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0
            .offered
            .lock()
            .unwrap()
            .push((session.clone(), request.view));
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, session: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        let mut result = AppliedViewAnswer::new();
        result.view = self.latest_view(session);
        result.applied_by = result.view.as_ref().map(|_| crate::MODULE_ID.to_owned());
        Ok(result)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("the owner is never sent a stretch prompt")
    }

    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        let turn = if request
            .prompt
            .as_deref()
            .is_some_and(|s| s.contains("characters; the limit is"))
        {
            Turn::Shorten
        } else if child.session.session.contains(":stretch:") {
            Turn::Stretch
        } else {
            Turn::Ordinary
        };
        let fallback = turn == Turn::Stretch
            && *self.0.stretch_read.lock().unwrap() == StretchRead::FailedFirstRoute
            && request.route_decision_id.as_deref() == Some("decision-1");
        self.0
            .sends
            .lock()
            .unwrap()
            .push((child.session.clone(), turn, request));
        self.0.sent.notify_one();
        if turn == Turn::Stretch
            && *self.0.stretch_read.lock().unwrap() == StretchRead::AccountRefused
        {
            return Err(ClientError::refused(
                cortexkit_role_llm_runner::errors::ACCOUNT_LIMIT_EXHAUSTED,
                "the selected account is at its limit",
            ));
        }
        if turn == Turn::Stretch && self.0.host_refused.load(Ordering::SeqCst) {
            return Ok(SendReply::new("not_delivered")
                .with_reason(cortexkit_role_llm_runner::send::REASON_HOST_REFUSED));
        }
        if turn == Turn::Stretch && self.0.catalog_refused.swap(false, Ordering::SeqCst) {
            return Err(crate::summary::run::catalog_withdrawn_tests::refusal(0));
        }
        let mut receipt = SendReply::new("active");
        receipt.run_id = Some(if fallback {
            "StretchFallback".into()
        } else {
            format!("{turn:?}")
        });
        Ok(receipt)
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        let turn = match request.run_id.as_str() {
            "Stretch" | "StretchFallback" => Turn::Stretch,
            "Shorten" => Turn::Shorten,
            "Ordinary" => Turn::Ordinary,
            _ => unreachable!(),
        };
        let required_shorten = self.0.required_shorten.lock().unwrap().clone();
        let too_long = required_shorten.is_some();
        if let Some(mut result) = required_shorten.filter(|_| turn == Turn::Shorten) {
            result.run_id = request.run_id;
            return Ok(result);
        }
        if turn == Turn::Stretch {
            let script = *self.0.stretch_read.lock().unwrap();
            if script != StretchRead::Normal && request.run_id != "StretchFallback" {
                if script == StretchRead::FailedAfterStatus
                    && !self.0.stretch_status_read.load(Ordering::SeqCst)
                {
                    return Ok(RunResult::new(request.run_id, "active"));
                }
                return Ok(
                    RunResult::new(request.run_id, "error").with_error(RunError::new(
                        "permanent",
                        "the stretch failed on its own",
                        "provider_error",
                    )),
                );
            }
        }
        let hold = *self.0.hold.lock().unwrap() == Some(turn);
        if hold {
            self.0.release.acquire().await.unwrap().forget();
        }
        let text = match turn {
            Turn::Stretch if self.0.invalid.load(Ordering::SeqCst) => "No valid forms".into(),
            Turn::Stretch if too_long => {
                VALID.replace("\nWork.", &format!("\n{}", "x".repeat(3_400)))
            }
            Turn::Stretch if self.0.over_first => {
                VALID.replace("Earlier changes and follow-up.", &"x".repeat(3_400))
            }
            Turn::Stretch => VALID.to_owned(),
            Turn::Shorten => "=== P1 ===\nShortened earlier work.".into(),
            Turn::Ordinary => {
                let range = regex::Regex::new(r":(\d+)-(\d+):").unwrap();
                let capture = range.captures(&child.session.session).unwrap();
                let (from, through) = (
                    capture[1].parse::<u64>().unwrap(),
                    capture[2].parse::<u64>().unwrap(),
                );
                let through = from + (through - from) / 2;
                let next = through + 1;
                mc_mock_runner::child::turn_one_reply(&format!("<output><compartments><compartment start=\"{from}\" end=\"{through}\" title=\"Earlier work\" episode_type=\"feature\" importance=\"50\"><p1>Earlier work.</p1><p2>Earlier work.</p2><p3>Work.</p3><p4 /></compartment></compartments><meta><unprocessed_from>{next}</unprocessed_from></meta></output>"))
            }
        };
        let mut result = RunResult::new(request.run_id, "completed");
        result.final_message = Some(FinalMessage {
            ordinal: 1,
            mid: "child-answer".into(),
            text,
        });
        Ok(result)
    }

    async fn cancel_child_run(&self, _: &Child, _: &str) -> Result<bool, ClientError> {
        self.0.cleanup.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        if *self.0.stretch_read.lock().unwrap() == StretchRead::FailedAfterStatus {
            self.0.stretch_status_read.store(true, Ordering::SeqCst);
            Ok(RunStatus::new("error"))
        } else {
            Err(ClientError::new("run.status unavailable"))
        }
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        _: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        self.0.cleanup.fetch_add(1, Ordering::SeqCst);
        Ok(crate::client::ChildRetract::Retracted)
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        if request["method"] != "agent.session_for_ref" {
            return None;
        }
        let name = request["params"]["ref"].as_str().unwrap();
        let binding = serde_json::json!({"result": {
            "agent_id": "agent_0000000000000101", "ref_kind": "pi-session",
            "ref": name, "harness": "pi", "session_id": name, "project_root": null,
            "incarnation": "0123456789abcdef", "runner": "thalamus-harness"
        }});
        Some(Ok(serde_json::to_vec(&binding).unwrap()))
    }

    async fn door_call(
        &self,
        method: &str,
        _: Value,
        _: Duration,
    ) -> Result<Value, crate::client::DoorRefusal> {
        assert_eq!(method, "session.offsets");
        Ok(serde_json::json!({"durableOffset": 0, "cloudOffset": 0}))
    }
}

impl Router for MockRunner {
    async fn select(
        &self,
        request: SelectRequest,
    ) -> Result<SelectAnswer, crate::routing::RouteError> {
        self.0.route_tries.fetch_add(1, Ordering::SeqCst);
        if self.0.hold_selection.load(Ordering::SeqCst) {
            self.0.selection_started.notify_one();
            self.0.selection_release.acquire().await.unwrap().forget();
        }
        let fallback = request
            .exclude
            .as_ref()
            .is_some_and(|exclude| !exclude.is_empty());
        if fallback
            && *self.0.stretch_read.lock().unwrap() != StretchRead::FailedFirstRoute
            && self.0.required_shorten.lock().unwrap().is_none()
        {
            return Err(crate::routing::RouteError {
                code: "no_route".into(),
                message: "no fallback".into(),
                detail: None,
            });
        }
        let route = RouteRef::new("test", if fallback { "fallback" } else { "model" });
        let runner = RunnerRef::new(&request.runners.unwrap()[0], route.clone());
        let id = self.0.next_decision.fetch_add(1, Ordering::SeqCst);
        Ok(SelectAnswer::new(
            format!("decision-{id}"),
            route,
            runner,
            self.0.window.load(Ordering::SeqCst),
            32_000,
            u64::MAX,
            "mock",
        ))
    }
    async fn report(&self, _: ReportRequest) {
        let holds_report = *self.0.stretch_read.lock().unwrap() == StretchRead::AccountRefused
            && self.0.route_tries.load(Ordering::SeqCst) == 1;
        if holds_report {
            self.0.report_started.notify_one();
            self.0.report_release.acquire().await.unwrap().forget();
        }
    }
}

async fn wait_for_event<T>(event: impl std::future::Future<Output = T>) -> Option<T> {
    // Keep paused time fixed while the runner or the real store does work.
    // The blocking task is only a watchdog; it does not drive the event.
    let (release, waiting) = std::sync::mpsc::channel::<()>();
    let watchdog =
        tokio::task::spawn_blocking(move || waiting.recv_timeout(Duration::from_secs(300)));
    tokio::select! {
        biased;
        _ = watchdog => None,
        value = event => {
            drop(release);
            Some(value)
        }
    }
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

fn key(runner: &str, name: &str) -> SessionRef {
    SessionRef::new(runner, "mock", name)
}

fn rules() -> ProviderRules {
    ProviderRules::new(SignedParts::None, EditCost::Suffix)
}

fn set_entries(runner: &MockRunner, count: u64, repetitions: usize) {
    *runner.0.entries.lock().unwrap() = (1..=count)
        .map(|ordinal| {
            let role = if ordinal == count {
                Role::User
            } else {
                Role::Assistant
            };
            let text =
                "Specific words give the ordinary historian enough raw work. ".repeat(repetitions);
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                role,
                ordinal,
                vec![Part::new("text", PartBody::Text { text: text.into() })],
            )
        })
        .collect();
}

/// The history's share of the window at the execute threshold in these
/// fixtures: about 8,100 tokens of history. A tenth of that is what the
/// printed stretch texts may use, well over twice what the three unwritten
/// stretches a fixture holds at most are priced at (a heading, its days and
/// a one-line text each).
const HISTORY_SHARE: f64 = 0.125;

/// A title longer than the whole history budget, so the history shows none
/// of the seeded summaries, not even as a title, and every closed stretch
/// over them is due for a text.
fn long_title() -> String {
    let title = "Earlier changes ".repeat(8_000);
    assert!(mc_tokenizer::estimate_tokens(&title) > 10_000);
    title
}

fn seed_history(db: &ContextDb, session: &SessionRef, closed: usize) {
    let big = "original background and follow-up notes ".repeat(8_000);
    assert!(mc_tokenizer::estimate_tokens(&big) > 35_000);
    let rows: Vec<_> = (1..=closed.max(1))
        .map(|seq| summary(seq as u64, &big))
        .chain((closed != 0).then(|| summary(closed as u64 + 1, "closing summary")))
        .collect();
    db.append_compartments(&session.harness, &session.session, &rows, 1)
        .unwrap();
}

fn summary(sequence: u64, text: &str) -> ValidatedCompartment {
    let start_message = (sequence - 1) * 10 + 1;
    let end_message = sequence * 10;
    ValidatedCompartment {
        sequence,
        start_message,
        end_message,
        start_message_id: format!("m{start_message}"),
        end_message_id: format!("m{end_message}"),
        title: long_title(),
        content: text.into(),
        importance: Some(10),
        p1: Some(text.into()),
        p2: Some(text.into()),
        p3: None,
        p4: None,
        episode_type: None,
    }
}

/// Set the chat up as one this ck-mc served before. Without a saved state
/// its first Setup would offer a view of the seeded summaries.
fn setup(module: &Module<MockRunner>, session: &SessionRef) {
    let route = Route {
        session: session.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    setup_route(module, route);
}

fn setup_route(module: &Module<MockRunner>, route: Route) {
    let store = module.inner.store.as_ref().unwrap();
    if store.load(&route.session).is_none() {
        store.save(&route.session, &Default::default()).unwrap();
    }
    let mut request = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        100_000,
        0,
        rules(),
        vec![],
        1,
    );
    request.newest = module
        .inner
        .client
        .0
        .entries
        .lock()
        .unwrap()
        .last()
        .map(cursor);
    module.setup(route, request).unwrap();
}

fn notice(module: &Module<MockRunner>, session: &SessionRef, seq: u64, usage: u64) {
    let mut conditions = Conditions::new(ModelRef::new("test", "model"), 100_000, 0, rules());
    conditions.last_prompt_tokens = Some(usage);
    let mut notice = NoticeRequest::new(seq, conditions);
    notice.newest = module
        .inner
        .client
        .0
        .entries
        .lock()
        .unwrap()
        .last()
        .map(cursor);
    notice.applied_view = module
        .inner
        .client
        .latest_view(session)
        .as_ref()
        .map(View::applied);
    module.notice(session, notice).unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: PathBuf,
    state: PathBuf,
    runner: MockRunner,
}

impl Fixture {
    fn new(hold: Option<Turn>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("context.db");
        let state = dir.path().join("sessions.db");
        drop(ContextDb::create_for_tests(&db).unwrap());
        Self {
            _dir: dir,
            db,
            state,
            runner: MockRunner::new(hold),
        }
    }

    fn module(&self) -> Module<MockRunner> {
        let db = ContextDb::open(&self.db).unwrap();
        db.with_connection(|conn| {
            let updated = Arc::clone(&self.runner.0.stretch_updated);
            conn.update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "history_stretches" {
                        updated.notify_one();
                    }
                },
            ))
            .unwrap();
        });
        Module::with_journal(
            self.runner.clone(),
            Settings {
                history_budget_percentage: HISTORY_SHARE,
                memory_enabled: false,
                ..Settings::default()
            },
            Some(db),
            Some(Store::open(&self.state).unwrap()),
            Arc::new(crate::agent_data::Journal::in_memory()),
            true,
        )
    }
}

fn rows(module: &Module<MockRunner>, owner: &SessionRef) -> Vec<HistoryStretch> {
    crate::summary::stretch::history_stretches(
        module.inner.db.as_ref().unwrap(),
        &owner.harness,
        &owner.session,
    )
    .unwrap()
}

#[tokio::test]
async fn ordinary_publication_closes_one_stretch_and_writer_does_not_publish() {
    let f = Fixture::new(Some(Turn::Ordinary));
    let module = f.module();
    let owner = key("runner", "publishes");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 0);
    set_entries(&f.runner, 60, 30);
    setup(&module, &owner);
    notice(&module, &owner, 2, 80_000);
    f.runner.wait_for(1).await;
    assert_eq!(f.runner.sends(), [Turn::Ordinary]);
    assert!(rows(&module, &owner).is_empty());
    // The ordinary run started at execute pressure. It finishes after the
    // owner reported a much smaller request, so a stretch can start then.
    notice(&module, &owner, 3, 1_000);
    module.barrier(&owner).unwrap().await.unwrap();
    let views = f.runner.0.offered.lock().unwrap().len();
    f.runner.0.release.add_permits(1);
    module.idle_foreground(&owner).await.unwrap();
    assert_eq!(
        module
            .inner
            .db
            .as_ref()
            .unwrap()
            .compartments(&owner.harness, &owner.session)
            .unwrap()
            .len(),
        2
    );
    f.runner.wait_for(2).await;
    f.runner
        .wait_for_stretch_update(|| {
            rows(&module, &owner)
                .first()
                .is_some_and(HistoryStretch::has_text)
        })
        .await;
    assert_eq!(f.runner.sends(), [Turn::Ordinary, Turn::Stretch]);
    let saved = rows(&module, &owner);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].forms.iter().all(Option::is_some));
    assert!(saved[0].form_tokens.iter().all(Option::is_some));
    assert_eq!(saved[0].model.as_deref(), Some("test/model"));
    assert_eq!(f.runner.0.offered.lock().unwrap().len(), views);
    assert_eq!(module.historian_idle().await, Some(Ok(())));
    let db = module.inner.db.as_ref().unwrap();
    assert_eq!(
        db.with_connection(|conn| conn
            .query_row(
                "SELECT count(*) FROM historian_runs WHERE run_kind = 'stretch'",
                [],
                |row| mc_base::storage_values::read_unsigned::<u64>(row, 0)
            )
            .unwrap()),
        1
    );
}

#[tokio::test]
async fn ordinary_run_starts_and_publishes_while_the_stretch_is_shortening() {
    let f = Fixture::new(Some(Turn::Shorten));
    let module = f.module();
    let owner = key("runner", "overlap");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 1);
    setup(&module, &owner);
    f.runner.wait_for(2).await;
    assert_eq!(f.runner.sends(), [Turn::Stretch, Turn::Shorten]);
    assert!(!rows(&module, &owner)[0].has_text());
    set_entries(&f.runner, 60, 150);
    notice(&module, &owner, 2, 80_000);
    f.runner.wait_for(3).await;
    module.idle_foreground(&owner).await.unwrap();
    assert_eq!(
        f.runner.sends(),
        [Turn::Stretch, Turn::Shorten, Turn::Ordinary]
    );
    assert_eq!(
        db.compartments(&owner.harness, &owner.session)
            .unwrap()
            .len(),
        3
    );
    assert!(!rows(&module, &owner)[0].has_text());
    f.runner.0.release.add_permits(1);
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
        .await;
    assert_eq!(
        rows(&module, &owner)[0].forms[0].as_deref(),
        Some("Shortened earlier work.")
    );
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
}

/// Neither a withdrawn model list nor spending limits that nobody could check
/// get better with another model.
#[tokio::test(start_paused = true)]
async fn a_required_day_shorten_that_is_held_does_not_try_another_model() {
    let withdrawn =
        crate::summary::run::catalog_withdrawn_tests::vectors()["runs"][1]["result"].to_string();
    let unchecked = include_str!("../../testdata/broca-spend-check-v1/unstarted.run.result.json");
    for (name, ended) in [("withdrawn", withdrawn.as_str()), ("unchecked", unchecked)] {
        let f = Fixture::new(None);
        *f.runner.0.required_shorten.lock().unwrap() = Some(serde_json::from_str(ended).unwrap());
        let module = f.module();
        let owner = key("runner", "held-during-shorten");
        let db = module.inner.db.as_ref().unwrap();
        seed_history(db, &owner, 1);
        setup(&module, &owner);
        f.runner.wait_for(2).await;
        f.runner
            .wait_for_stretch_update(|| {
                rows(&module, &owner)
                    .first()
                    .is_some_and(|row| row.next_attempt_at.is_some())
            })
            .await;
        assert_eq!(f.runner.sends(), [Turn::Stretch, Turn::Shorten], "{name}");
        assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 1, "{name}");
        let row = rows(&module, &owner).remove(0);
        assert!(!row.has_text(), "{name}: the overlong P4 is required");
        assert_eq!(row.attempts, 1, "{name}: the first response used the model");
        assert_eq!(
            row.next_attempt_at,
            Some(module.inner.stretch_clock.now() + 300_000),
            "{name}"
        );
    }
}

#[tokio::test]
async fn shared_key_and_module_cap_hold_without_blocking_a_foreground_job() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let db = module.inner.db.as_ref().unwrap();
    let a = key("runner-a", "a");
    let same = key("runner-b", "a");
    let b = key("runner-a", "b");
    let c = key("runner-a", "c");
    for owner in [&a, &b, &c] {
        seed_history(db, owner, 1);
    }
    setup(&module, &a);
    f.runner.wait_for(1).await;
    setup(&module, &same);
    setup(&module, &b);
    f.runner.wait_for(2).await;
    setup(&module, &c);
    module.barrier(&c).unwrap().await.unwrap();
    assert_eq!(f.runner.sends(), [Turn::Stretch, Turn::Stretch]);
    f.runner.0.release.add_permits(1);
    f.runner.wait_for(3).await;
    {
        let sends = f.runner.0.sends.lock().unwrap();
        let ids: Vec<_> = sends.iter().map(|(s, _, _)| s.session.as_str()).collect();
        assert!(ids[0].starts_with("a:"), "{ids:?}");
        assert!(ids[1].starts_with("b:"), "{ids:?}");
        assert!(ids[2].starts_with("c:"), "{ids:?}");
    }
    f.runner.0.release.add_permits(2);
    f.runner
        .wait_for_stretch_update(|| {
            [&a, &b, &c]
                .into_iter()
                .all(|owner| rows(&module, owner)[0].has_text())
        })
        .await;
    assert_eq!(f.runner.sends().len(), 3);
}

#[tokio::test]
async fn restart_abandons_both_accepted_turns_without_recording_an_attempt() {
    for turn in [Turn::Stretch, Turn::Shorten] {
        let f = Fixture::new(Some(turn));
        let owner = key("runner", "restarts");
        let module = f.module();
        seed_history(module.inner.db.as_ref().unwrap(), &owner, 1);
        setup(&module, &owner);
        let sent = if turn == Turn::Stretch { 1 } else { 2 };
        f.runner.wait_for(sent).await;
        assert!(!rows(&module, &owner)[0].has_text());
        let queue = module.inner.stretch_queue.clone();
        let queue::Admission::Wait(released) = queue.key(&owner) else {
            panic!("the accepted turn holds the key");
        };
        drop(module);
        wait_for_event(released)
            .await
            .expect("the old worker did not release its key")
            .unwrap();
        let module = f.module();
        let before = rows(&module, &owner).remove(0);
        assert!(!before.has_text());
        assert_eq!((before.attempts, before.next_attempt_at), (0, None));
        assert_eq!(f.runner.sends().len(), sent);
        assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
        assert!(f
            .runner
            .0
            .sends
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, request)| !request.runner_params.contains_key("on_restart")));
        *f.runner.0.hold.lock().unwrap() = None;
        setup(&module, &owner);
        f.runner.wait_for(2 * sent).await;
        f.runner
            .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_stretch_writer_and_its_rewrite_follow_deadline_bookkeeping() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    for turn in [Turn::Stretch, Turn::Shorten] {
        for stop in [false, true] {
            let f = Fixture::new(Some(turn));
            let owner = key("runner", "stretches");
            let module = f.module();
            seed_history(module.inner.db.as_ref().unwrap(), &owner, 1);
            setup(&module, &owner);
            let sent = if turn == Turn::Stretch { 1 } else { 2 };
            f.runner.wait_for(sent).await;
            if stop {
                let reply = module
                    .stop_session(
                        SessionKey::new(&owner.runner, &owner.harness, &owner.session),
                        "stop-stretch".into(),
                    )
                    .await;
                assert_eq!(reply.items.len(), 1);
                assert_eq!(reply.items[0].kind, "super_summary");
                assert_eq!(
                    reply.items[0].id.as_deref(),
                    Some(if turn == Turn::Stretch {
                        "Stretch"
                    } else {
                        "Shorten"
                    })
                );
                assert_eq!(reply.items[0].outcome, "stopped");
            } else {
                tokio::time::advance(crate::summary::run::RUN_TIMEOUT).await;
            }
            f.runner
                .wait_for_stretch_update(|| {
                    let row = &rows(&module, &owner)[0];
                    row.has_text() || row.next_attempt_at.is_some()
                })
                .await;
            let row = rows(&module, &owner).remove(0);
            assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 1);
            assert_eq!(
                f.runner.0.route_tries.load(Ordering::SeqCst),
                1,
                "no new model is selected in this write after cancellation"
            );
            assert_eq!(f.runner.sends().len(), sent);
            if turn == Turn::Stretch {
                assert!(!row.has_text());
                assert_eq!(row.attempts, 1);
                assert!(row.next_attempt_at.unwrap() > module.inner.stretch_clock.now());
            } else {
                assert_eq!(
                    row.forms[0], None,
                    "keep only the in-limit forms from the first result"
                );
                assert!(row.forms[1..].iter().all(Option::is_some));
                assert_eq!((row.attempts, row.next_attempt_at), (0, None));
            }
            if stop {
                use rusqlite::OptionalExtension;
                let db = module.inner.db.as_ref().unwrap();
                let report = || {
                    db.with_connection(|conn| {
                    conn.query_row("SELECT status, failure_reason FROM historian_runs WHERE session_id = ?1 AND run_kind = 'stretch'", [&owner.session], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))).optional()
                }).unwrap()
                };
                drain_historian(&module).await;
                let expected = if turn == Turn::Stretch {
                    "stopped"
                } else {
                    "success"
                };
                assert_eq!(report(), Some((expected.into(), None)));
                db.with_connection(|conn| {
                    let aborted: i64 = conn.query_row("SELECT COUNT(*) FROM subagent_invocations WHERE session_id = ?1 AND status = 'aborted' AND error IS NULL", [&owner.session], |row| row.get(0))?;
                    let failures: i64 = conn.query_row("SELECT COUNT(*) FROM subagent_invocations WHERE session_id = ?1 AND status IN ('failed', 'timed_out')", [&owner.session], |row| row.get(0))?;
                    assert_eq!((aborted, failures), (1, 0));
                    Ok::<(), rusqlite::Error>(())
                }).unwrap();
            }
        }
    }
}

fn stretch_outcome(db: &ContextDb, owner: &SessionRef) -> Option<(String, Option<String>)> {
    use rusqlite::OptionalExtension;
    db.with_connection(|conn| conn.query_row(
        "SELECT status, failure_reason FROM historian_runs WHERE session_id = ?1 AND run_kind = 'stretch'",
        [&owner.session], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()).unwrap()
}

async fn drain_historian(module: &Module<MockRunner>) {
    assert_eq!(
        wait_for_event(module.historian_idle()).await,
        Some(Some(Ok(()))),
        "historian writes did not drain"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_stretch_deadline_is_pinned_without_a_stop() {
    for turn in [Turn::Stretch, Turn::Shorten] {
        let capture = crate::test_log::capture();
        let f = Fixture::new(Some(turn));
        let owner = key("runner", "deadline-stretch");
        let module = f.module();
        let db = module.inner.db.as_ref().unwrap();
        seed_history(db, &owner, 1);
        setup(&module, &owner);
        let first = turn == Turn::Stretch;
        f.runner.wait_for(if first { 1 } else { 2 }).await;
        tokio::time::advance(crate::summary::run::RUN_TIMEOUT).await;
        f.runner
            .wait_for_stretch_update(|| {
                let row = &rows(&module, &owner)[0];
                row.has_text() || row.next_attempt_at.is_some()
            })
            .await;
        drain_historian(&module).await;
        let row = rows(&module, &owner).remove(0);
        assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 1);
        assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 1);
        assert!(capture
            .text()
            .contains("a child run no longer has a reader; cancelled it"));
        if first {
            assert_eq!(row.attempts, 1);
            assert_eq!(
                row.next_attempt_at
                    .map(|at| at - module.inner.stretch_clock.now()),
                Some(300_000)
            );
            assert!(!row.has_text());
            assert_eq!(
                stretch_outcome(db, &owner),
                Some(("failed".into(), Some("send_failed".into())))
            );
        } else {
            assert_eq!((row.attempts, row.next_attempt_at), (0, None));
            assert_eq!(
                row.forms.each_ref().map(Option::is_some),
                [false, true, true, true]
            );
            assert_eq!(stretch_outcome(db, &owner), Some(("success".into(), None)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_stretch_failure_read_from_runner_keeps_its_label_and_log() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    for stop in [false, true] {
        let capture = crate::test_log::capture();
        let f = Fixture::new(None);
        *f.runner.0.stretch_read.lock().unwrap() = if stop {
            StretchRead::FailedAfterStatus
        } else {
            StretchRead::Failed
        };
        let module = f.module();
        let owner = key("runner", "failing-stretch");
        let db = module.inner.db.as_ref().unwrap();
        seed_history(db, &owner, 1);
        setup(&module, &owner);
        f.runner.wait_for(1).await;
        if stop {
            let reply = module
                .stop_session(
                    SessionKey::new(&owner.runner, &owner.harness, &owner.session),
                    "stop-failing-stretch".into(),
                )
                .await;
            assert_eq!(reply.items.len(), 1);
            assert_eq!(reply.items[0].outcome, "already_finished");
            assert_eq!(reply.items[0].id.as_deref(), Some("Stretch"));
        }
        f.runner
            .wait_for_stretch_update(|| rows(&module, &owner)[0].attempts != 0)
            .await;
        drain_historian(&module).await;
        assert_eq!(
            stretch_outcome(db, &owner),
            Some(("failed".into(), Some("send_failed".into())))
        );
        let invocation: (String, String) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT status, error FROM subagent_invocations WHERE session_id = ?1",
                    [&owner.session],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!(invocation, ("failed".into(), "permanent".into()));
        assert_eq!(rows(&module, &owner)[0].attempts, 1);
        assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
        assert_eq!(
            f.runner.0.route_tries.load(Ordering::SeqCst),
            if stop { 1 } else { 2 }
        );
        let log = capture.text();
        assert!(
            log.lines().any(|line| line
                .contains("ck-mc: stretch model did not produce usable text")
                && line.contains("send_failed")),
            "{log}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_stretch_live_fallback_preserves_the_failed_first_route() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    let mut traces = Vec::new();
    for stop in [false, true] {
        let capture = crate::test_log::capture();
        let f = Fixture::new(Some(Turn::Stretch));
        *f.runner.0.stretch_read.lock().unwrap() = StretchRead::FailedFirstRoute;
        let module = f.module();
        let owner = key("runner", "stretch-fallback");
        let db = module.inner.db.as_ref().unwrap();
        seed_history(db, &owner, 1);
        setup(&module, &owner);
        f.runner.wait_for(2).await;

        if stop {
            let reply = module
                .stop_session(
                    SessionKey::new(&owner.runner, &owner.harness, &owner.session),
                    "stop-live-fallback".into(),
                )
                .await;
            assert_eq!(reply.items.len(), 1);
            assert_eq!(reply.items[0].kind, "super_summary");
            assert_eq!(reply.items[0].id.as_deref(), Some("StretchFallback"));
            assert_eq!(reply.items[0].outcome, "stopped");
        } else {
            f.runner.0.release.add_permits(1);
        }

        f.runner
            .wait_for_stretch_update(|| {
                let row = &rows(&module, &owner)[0];
                row.has_text() || row.next_attempt_at.is_some()
            })
            .await;
        drain_historian(&module).await;
        assert_eq!(
            stretch_outcome(db, &owner),
            Some((if stop { "stopped" } else { "success" }.into(), None)),
        );
        let row = rows(&module, &owner).remove(0);
        assert_eq!(row.attempts, i64::from(stop));
        assert_eq!(row.has_text(), !stop);
        assert_eq!(
            row.next_attempt_at
                .map(|at| at - module.inner.stretch_clock.now()),
            stop.then_some(300_000)
        );
        assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), usize::from(stop));
        assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 2);
        assert_eq!(f.runner.sends(), [Turn::Stretch, Turn::Stretch]);

        let first = crate::summary::telemetry::first_invocation(db, &owner);
        assert_eq!(first["task"], "stretch");
        assert_eq!(first["provider_id"], "test");
        assert_eq!(first["model_id"], "model");
        assert_eq!(first["status"], "failed");
        assert_eq!(first["error"], "permanent");
        let log = capture.text();
        let failure_lines: Vec<_> = log
            .lines()
            .filter(|line| line.contains("ck-mc: stretch model did not produce usable text"))
            .collect();
        assert_eq!(failure_lines.len(), 1, "{log}");
        let line = failure_lines[0];
        assert!(
            line.contains("model=\"test/model\"") && line.contains("cause=\"send_failed\""),
            "{line}"
        );
        traces.push((first, line.to_owned()));
    }
    assert_eq!(traces[0], traces[1]);
}

#[tokio::test(start_paused = true)]
async fn stop_session_g13_stretch_does_not_reselect_after_account_refusal() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    let f = Fixture::new(None);
    *f.runner.0.stretch_read.lock().unwrap() = StretchRead::AccountRefused;
    let module = f.module();
    let owner = key("runner", "stretch-refused");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 1);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    wait_for_event(f.runner.0.report_started.notified())
        .await
        .expect("the first route reported its refusal");
    let reply = module
        .stop_session(
            SessionKey::new(&owner.runner, &owner.harness, &owner.session),
            "stop-refused".into(),
        )
        .await;
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].kind, "super_summary");
    assert!(reply.items[0].id.is_none());
    assert_eq!(reply.items[0].outcome, "stopped");
    f.runner.0.report_release.add_permits(1);
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_some())
        .await;
    drain_historian(&module).await;
    assert!(stretch_outcome(db, &owner).is_some());
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    assert_eq!(
        f.runner.0.route_tries.load(Ordering::SeqCst),
        1,
        "the stopped write must not acquire another routing decision"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_module_tracks_the_live_ordinary_summary_only_for_its_chat() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    let f = Fixture::new(Some(Turn::Ordinary));
    let module = f.module();
    let owner = key("runner", "summarizes");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 0);
    set_entries(&f.runner, 60, 30);
    setup(&module, &owner);
    notice(&module, &owner, 2, 80_000);
    f.runner.wait_for(1).await;
    assert_eq!(f.runner.sends(), [Turn::Ordinary]);
    assert!(module
        .stop_session(
            SessionKey::new("runner", &owner.harness, "different"),
            "same".into()
        )
        .await
        .items
        .is_empty());
    let answer = module
        .stop_session(
            SessionKey::new(&owner.runner, &owner.harness, &owner.session),
            "same".into(),
        )
        .await;
    assert_eq!(answer.items.len(), 1);
    assert_eq!(answer.items[0].kind, "summary");
    assert_eq!(answer.items[0].id.as_deref(), Some("Ordinary"));
    assert_eq!(answer.items[0].outcome, "stopped");
    module.idle_foreground(&owner).await.unwrap();
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 1);
    assert_eq!(f.runner.sends(), [Turn::Ordinary]);
    assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 1);
    module
        .inner
        .search
        .as_ref()
        .unwrap()
        .historian_idle()
        .await
        .unwrap()
        .unwrap();
    let db = module.inner.db.as_ref().unwrap();
    let (run_status, reason, child_status, child_error): (String, Option<String>, String, Option<String>) = db.with_connection(|conn| conn.query_row(
        "SELECT r.status, r.failure_reason, i.status, i.error FROM historian_runs r JOIN subagent_invocations i ON i.id = r.subagent_invocation_id WHERE r.session_id = ?1",
        [&owner.session], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )).unwrap();
    assert_eq!(
        (
            run_status.as_str(),
            reason,
            child_status.as_str(),
            child_error.as_deref()
        ),
        ("stopped", None, "aborted", None)
    );
}

#[tokio::test(start_paused = true)]
async fn stop_session_module_lists_summary_while_route_selection_is_waiting() {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    let f = Fixture::new(None);
    f.runner.0.hold_selection.store(true, Ordering::SeqCst);
    let module = f.module();
    let owner = key("runner", "selecting");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 0);
    set_entries(&f.runner, 60, 30);
    setup(&module, &owner);
    notice(&module, &owner, 2, 80_000);
    f.runner.0.selection_started.notified().await;
    let reply = module
        .stop_session(
            SessionKey::new(&owner.runner, &owner.harness, &owner.session),
            "stop-selection".into(),
        )
        .await;
    assert_eq!(reply.items.len(), 1);
    assert_eq!(reply.items[0].kind, "summary");
    assert_eq!(reply.items[0].outcome, "stopped");
    assert!(reply.items[0].id.is_none());
    f.runner.0.hold_selection.store(false, Ordering::SeqCst);
    f.runner.0.selection_release.add_permits(1);
    module.idle_foreground(&owner).await.unwrap();
    assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 1);
    assert!(f.runner.sends().is_empty());
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn an_active_refused_write_waits_five_minutes_and_retries_oldest_first() {
    check_refused_write_retry(false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_day_summary_retries_on_its_normal_schedule() {
    check_refused_write_retry(true).await;
}

async fn check_refused_write_retry(catalog: bool) {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "retries");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    f.runner.0.host_refused.store(!catalog, Ordering::SeqCst);
    f.runner.0.catalog_refused.store(catalog, Ordering::SeqCst);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_some())
        .await;
    let saved = rows(&module, &owner);
    assert_eq!(saved[0].attempts, 0);
    assert!(saved[0].next_attempt_at.unwrap() >= module.inner.stretch_clock.now() + 299_900);
    assert!(saved[1].next_attempt_at.is_none());
    assert_eq!(f.runner.0.route_tries.load(Ordering::SeqCst), 1);
    f.runner.0.host_refused.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(299)).await;
    assert_eq!(f.runner.sends().len(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    f.runner.wait_for(2).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner).iter().all(HistoryStretch::has_text))
        .await;
    let sends = f.runner.0.sends.lock().unwrap();
    let prompts: Vec<_> = sends
        .iter()
        .map(|(_, _, r)| r.prompt.as_deref().unwrap())
        .collect();
    assert!(prompts[0].starts_with("## 1-10"));
    assert!(prompts[1].starts_with("## 1-10"));
    assert!(prompts[2].starts_with("## 11-20"));
}

async fn drain_quiet_prerequisites(module: &Module<MockRunner>, owner: &SessionRef) {
    wait_for_event(async {
        module.search_idle(owner).await.unwrap();
        module.flush_app_snapshots().await;
    })
    .await
    .expect("quiet prerequisites did not drain");
}

async fn let_go_quiet(module: &Module<MockRunner>, owner: &SessionRef) {
    drain_quiet_prerequisites(module, owner).await;
    let running = match module.inner.workers.lock().unwrap().get(owner) {
        Some(Slot::Running(sender)) => Some(sender.clone()),
        Some(Slot::Quiet(_)) => None,
        None => panic!("worker not found"),
    };
    if let Some(running) = running {
        tokio::time::timeout(QUIET_AFTER + Duration::from_secs(1), running.closed())
            .await
            .expect("worker did not go quiet");
    }
    assert!(matches!(
        module.inner.workers.lock().unwrap().get(owner),
        Some(Slot::Quiet(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn six_hour_backoff_does_not_warm_quiet_or_restarted_sessions() {
    for restart in [false, true] {
        let f = Fixture::new(None);
        f.runner.0.invalid.store(true, Ordering::SeqCst);
        let owner = key("runner", "six-hours");
        let mut module = f.module();
        let db = module.inner.db.as_ref().unwrap();
        seed_history(db, &owner, 1);
        crate::summary::stretch::cut_history_stretches(db, &owner.harness, &owner.session, 1)
            .unwrap();
        db.with_connection(|conn| {
            conn.execute("UPDATE history_stretches SET attempts = 9", [])
                .unwrap()
        });
        setup(&module, &owner);
        f.runner.wait_for(1).await;
        f.runner
            .wait_for_stretch_update(|| rows(&module, &owner)[0].attempts == 10)
            .await;
        let next = rows(&module, &owner)[0].next_attempt_at.unwrap();
        assert!(next >= module.inner.stretch_clock.now() + (6 * 3600 - 1) * 1_000);
        if restart {
            drop(module);
            module = f.module();
        } else {
            let_go_quiet(&module, &owner).await;
        }
        // Reopening before the deadline must still respect the stored row.
        if restart {
            setup(&module, &owner);
        } else {
            notice(&module, &owner, 2, 1_000);
        }
        module.barrier(&owner).unwrap().await.unwrap();
        assert_eq!(f.runner.sends().len(), 1);
        // Confirm any view sent by the notice before waiting for eviction.
        if !restart {
            notice(&module, &owner, 3, 1_000);
            module.barrier(&owner).unwrap().await.unwrap();
        }
        let_go_quiet(&module, &owner).await;
        let left = (next - module.inner.stretch_clock.now()).max(0) as u64;
        tokio::time::advance(Duration::from_millis(left) + Duration::from_secs(1)).await;
        assert!(matches!(
            module.inner.workers.lock().unwrap().get(&owner),
            Some(Slot::Quiet(_))
        ));
        assert_eq!(f.runner.sends().len(), 1);
        f.runner.0.invalid.store(false, Ordering::SeqCst);
        notice(&module, &owner, 4, 1_000);
        f.runner.wait_for(2).await;
        f.runner
            .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
            .await;
    }
}

#[tokio::test]
async fn an_owner_refused_by_the_stored_key_checks_on_release_without_publication() {
    let f = Fixture::new(None);
    let module = f.module();
    let a = key("runner-a", "shared");
    let b = key("runner-b", "shared");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &b, 1);
    // An owner that found nothing to write still releases the key, so the
    // other owner's check can use its own model and history budget.
    let queue::Admission::Ready(empty_owner) = module.inner.stretch_queue.key(&a) else {
        panic!("first owner holds the key")
    };
    setup(&module, &b);
    wait_for_event(async {
        while module.inner.stretch_queue.key_waiters(&b) != 1 {
            assert!(
                f.runner.sends().is_empty(),
                "the second owner bypassed the held key"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second owner never joined the held key's queue");
    assert!(f.runner.sends().is_empty());
    assert!(rows(&module, &b).is_empty());
    drop(empty_owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &b)[0].has_text())
        .await;
    assert_eq!(f.runner.0.sends.lock().unwrap()[0].0.runner, b.runner);
    assert!(f.runner.0.offered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_move_parks_without_waiting_for_the_stretch_and_drops_its_result() {
    frozen_stretch(false).await;
}

#[tokio::test]
async fn stop_session_frozen_chat_does_not_change_its_abandoned_stretch() {
    for stop in [false, true] {
        frozen_stretch(stop).await;
    }
}

async fn frozen_stretch(stop: bool) {
    use cortexkit_role_tool_provider::stop_session::SessionKey;

    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let owner = SessionRef::new("thalamus-harness", "pi", "moving");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 2);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    let queue::Admission::Wait(released) = module.inner.stretch_queue.key(&owner) else {
        panic!("the accepted turn holds the key");
    };
    assert!(rows(&module, &owner).iter().all(|row| !row.has_text()));
    let prepare = serde_json::json!({
        "method": "agent_data.prepare", "params": {
            "cutId":"0123456789abcdef0123456789abcdef",
            "refs":[{"ref_kind":"pi-session","ref":"moving"}]
        }
    });
    let result = module
        .agent_data(
            "reserved:entorhinal",
            &serde_json::to_vec(&prepare).unwrap(),
        )
        .await
        .expect("the stretch does not make the move busy");
    let result: Value = serde_json::from_slice(&result).unwrap();
    assert_eq!(result["items"][0]["ref"], "moving");
    let gate = || module.inner.journal.gate().check(&owner).unwrap_err().code;
    assert_eq!(gate(), "session_moving");
    if stop {
        let reply = module
            .stop_session(
                SessionKey::new(&owner.runner, &owner.harness, &owner.session),
                "stop-frozen".into(),
            )
            .await;
        assert!(reply.items.is_empty() && reply.more.is_none());
        assert_eq!(gate(), "session_moving");
    } else {
        f.runner.0.release.add_permits(1);
    }
    wait_for_event(released)
        .await
        .expect("the move did not release its key")
        .unwrap();
    module.barrier(&owner).unwrap().await.unwrap();
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
    let saved = rows(&module, &owner);
    assert_eq!(saved.len(), 2);
    assert!(saved
        .iter()
        .all(|row| !row.has_text() && row.attempts == 0 && row.next_attempt_at.is_none()));
    assert_eq!(module.historian_idle().await, Some(Ok(())));
    assert_eq!(
        stretch_outcome(db, &owner),
        Some(("failed".into(), Some("stretch_abandoned".into())))
    );
    let invocations: i64 = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM subagent_invocations WHERE session_id = ?1",
                [&owner.session],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(invocations, 0);
}

fn is_quiet(module: &Module<MockRunner>, owner: &SessionRef) -> bool {
    matches!(
        module.inner.workers.lock().unwrap().get(owner),
        Some(Slot::Quiet(_))
    )
}

fn is_running(module: &Module<MockRunner>, owner: &SessionRef) -> bool {
    matches!(
        module.inner.workers.lock().unwrap().get(owner),
        Some(Slot::Running(_))
    )
}

/// Keep a session active, as its owner's requests would, while `minutes`
/// minutes pass: one worker job every four minutes moves its quiet time.
async fn stay_active(module: &Module<MockRunner>, owner: &SessionRef, minutes: u64) {
    for minute in 1..=minutes {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if minute % 4 == 0 {
            module.barrier(owner).unwrap().await.unwrap();
        }
    }
}

/// A write the runner never delivers (an account refusal with no other
/// account, no route, a host refusal) is retried. The retries are not
/// session activity, so the idle session is still freed after its quiet
/// time like any other idle session.
#[tokio::test(start_paused = true)]
async fn undelivered_retries_do_not_keep_an_idle_session_open() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "pinned");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    f.runner.0.host_refused.store(true, Ordering::SeqCst);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_some())
        .await;
    module.search_idle(&owner).await.unwrap();
    module.flush_app_snapshots().await;
    // One hour with nothing but the retries.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    let sends = f.runner.sends().len();
    assert!(
        is_quiet(&module, &owner),
        "after one idle hour the worker is still running; {sends} stretch sends so far"
    );
    // The five-minute retry ran once before the quiet time freed the
    // session, and its timer went with the session.
    assert_eq!(sends, 2);
}

/// Control for the test above: the same session with a deliverable write
/// goes quiet once its texts are written.
#[tokio::test(start_paused = true)]
async fn a_written_session_goes_quiet() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "control");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    setup(&module, &owner);
    f.runner.wait_for(2).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner).iter().all(HistoryStretch::has_text))
        .await;
    module.search_idle(&owner).await.unwrap();
    module.flush_app_snapshots().await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(is_quiet(&module, &owner));
}

#[tokio::test(start_paused = true)]
async fn a_marked_text_does_not_wake_a_quiet_session_and_writes_on_activity() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "quiet-rewrite");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 1);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
        .await;
    module.search_idle(&owner).await.unwrap();
    module.flush_app_snapshots().await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(is_quiet(&module, &owner));
    db.with_connection(|conn| {
        conn.execute("UPDATE history_stretches SET p4='Old line'", [])
            .unwrap();
    });
    assert_eq!(
        crate::summary::mark_stretch_rewrites(db, module.inner.stretch_clock.now()).unwrap(),
        1
    );
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(is_quiet(&module, &owner));
    assert_eq!(f.runner.sends(), [Turn::Stretch]);

    *f.runner.0.hold.lock().unwrap() = Some(Turn::Stretch);
    let capture = crate::test_log::capture();
    notice(&module, &owner, 2, 1_000);
    f.runner.wait_for(2).await;
    module.barrier(&owner).unwrap().await.unwrap();
    let before_view = f.runner.latest_view(&owner);
    let before_count = f.runner.0.offered.lock().unwrap().len();
    let before_baseline = module
        .inner
        .store
        .as_ref()
        .unwrap()
        .load(&owner)
        .unwrap()
        .baseline;
    assert_eq!(
        rows(&module, &owner)[0].forms[3].as_deref(),
        Some("Old line")
    );
    assert_eq!(capture.count("ck-mc: history stretch text rewritten"), 0);
    f.runner.0.release.add_permits(1);
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_none())
        .await;
    assert_eq!(f.runner.0.offered.lock().unwrap().len(), before_count);
    assert_eq!(f.runner.latest_view(&owner), before_view);
    assert_eq!(
        module
            .inner
            .store
            .as_ref()
            .unwrap()
            .load(&owner)
            .unwrap()
            .baseline,
        before_baseline
    );
    let saved = rows(&module, &owner).remove(0);
    assert_eq!(saved.forms[3].as_deref(), Some("Work."));
    let logs = capture.text();
    let line = "ck-mc: history stretch text rewritten";
    assert_eq!(capture.count(line), 1, "{logs}");
    let rewritten = logs.lines().find(|entry| entry.contains(line)).unwrap();
    for field in [
        "session=quiet-rewrite",
        "harness=mock",
        "stretch_index=1",
        "model=test/model",
        "rewrite=true",
    ] {
        assert!(rewritten.contains(field), "{rewritten}");
    }
    assert_eq!(module.historian_idle().await, Some(Ok(())));
    assert_eq!(stretch_run_counters(db, &owner)["rewrite"], true);
}

#[tokio::test]
async fn a_rewrite_landing_on_an_identical_recut_is_recorded_as_a_first_write() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let owner = key("runner", "recut-rewrite");
    let db = module.inner.db.as_ref().unwrap();
    let cut = || {
        crate::summary::stretch::cut_history_stretches(db, &owner.harness, &owner.session, 1)
            .unwrap()
    };
    seed_history(db, &owner, 1);
    cut();
    assert!(crate::summary::stretch::write::store::commit(
        db,
        &owner.harness,
        &owner.session,
        &rows(&module, &owner)[0],
        &text(),
        1
    )
    .unwrap());
    assert_eq!(
        crate::summary::mark_stretch_rewrites(db, module.inner.stretch_clock.now()).unwrap(),
        1
    );
    let log = crate::test_log::capture();
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    let sent = rows(&module, &owner).remove(0);
    assert!(sent.rewrite_pending());
    db.with_connection(|conn| conn.execute("DELETE FROM history_stretches", []).unwrap());
    cut();
    let recut = rows(&module, &owner).remove(0);
    assert_eq!(recut.input_fingerprint, sent.input_fingerprint);
    assert!(!recut.has_text());
    f.runner.0.release.add_permits(1);
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
        .await;
    assert_eq!(rows(&module, &owner)[0].forms[3].as_deref(), Some("Work."));
    assert_eq!(module.historian_idle().await, Some(Ok(())));
    assert_eq!(stretch_run_counters(db, &owner).get("rewrite"), None);
    assert_eq!(
        log.count("ck-mc: history stretch text rewritten"),
        0,
        "{}",
        log.text()
    );
}

#[tokio::test]
async fn giving_up_after_a_failed_rewrite_still_counts_as_a_saved_rewrite() {
    let f = Fixture::new(None);
    f.runner.0.invalid.store(true, Ordering::SeqCst);
    let module = f.module();
    let owner = key("runner", "last-rewrite");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 1);
    crate::summary::stretch::cut_history_stretches(db, &owner.harness, &owner.session, 1).unwrap();
    assert!(crate::summary::stretch::write::store::commit(
        db,
        &owner.harness,
        &owner.session,
        &rows(&module, &owner)[0],
        &text(),
        1
    )
    .unwrap());
    let old = rows(&module, &owner).remove(0);
    assert_eq!(
        crate::summary::mark_stretch_rewrites(db, module.inner.stretch_clock.now()).unwrap(),
        1
    );
    db.with_connection(|conn| {
        conn.execute("UPDATE history_stretches SET attempts=5", [])
            .unwrap()
    });
    let log = crate::test_log::capture();
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_none())
        .await;
    assert_eq!(rows(&module, &owner), [old]);
    assert_eq!(module.historian_idle().await, Some(Ok(())));
    assert_eq!(stretch_run_counters(db, &owner)["rewrite"], true);
    assert_eq!(
        log.count("ck-mc: history stretch rewrite gave up; keeping the old text"),
        1
    );
    assert_eq!(log.count("ck-mc: history stretch text rewritten"), 0);
}

fn stretch_run_counters(db: &ContextDb, owner: &SessionRef) -> serde_json::Value {
    let recorded: String = db.with_connection(|conn| conn.query_row(
        "SELECT facts_by_category_json FROM historian_runs WHERE session_id=?1 AND run_kind='stretch' ORDER BY id DESC LIMIT 1",
        [&owner.session], |row| row.get(0)).unwrap());
    serde_json::from_str(&recorded).unwrap()
}

/// A write still in flight when the session's quiet time ends. The run
/// limit (20 minutes) is longer than the quiet time (10 minutes). The reply
/// the model was paid for is stored, the session is freed after it, and no
/// write of the next stretch starts after the quiet time.
#[tokio::test(start_paused = true)]
async fn a_write_in_flight_at_the_quiet_time_is_still_stored() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let owner = key("runner", "slow");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    drain_quiet_prerequisites(&module, &owner).await;
    let worker = match module.inner.workers.lock().unwrap().get(&owner) {
        Some(Slot::Running(worker)) => worker.clone(),
        _ => panic!("the held write keeps its worker"),
    };
    tokio::time::sleep(QUIET_AFTER + Duration::from_secs(5)).await;
    let freed_mid_write = is_quiet(&module, &owner);
    // The model now answers.
    f.runner.0.release.add_permits(1);
    wait_for_event(worker.closed())
        .await
        .expect("the worker kept running after the write");
    let stored = rows(&module, &owner)[0].has_text();
    assert!(
        stored,
        "freed while the write was in flight: {freed_mid_write}; reply stored: {stored}; attempts {}",
        rows(&module, &owner)[0].attempts
    );
    assert!(!freed_mid_write);
    assert!(is_quiet(&module, &owner));
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    assert!(!rows(&module, &owner)[1].has_text());
}

/// Past its quiet time, a session that waits for a write in flight, and
/// then for a counted run it cannot be freed during, waits for those
/// events: its loop does not spin on a quiet time that is already past.
/// The write's own 20-minute run limit ends the first wait.
#[tokio::test(start_paused = true)]
async fn a_session_held_past_its_quiet_time_does_not_spin() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let owner = key("runner", "held");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    drain_quiet_prerequisites(&module, &owner).await;
    let passes = || module.inner.worker_passes.load(Ordering::Relaxed);
    // A counted run keeps the session from being freed once the write ends.
    let run = module.inner.runs.start(&owner);
    let before = passes();
    let mid_write = Duration::from_secs(15 * 60);
    // Drive the timer explicitly so a spinning worker cannot prevent the
    // clock from advancing to the next event.
    tokio::time::advance(mid_write).await;
    wait_for_event(async {
        while !module.stretches_quiet_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker did not reach its quiet deadline");
    assert!(is_running(&module, &owner));
    assert_eq!(rows(&module, &owner)[0].attempts, 0);
    let hour = Duration::from_secs(3600);
    tokio::time::advance(hour - mid_write).await;
    // The write met its run limit after an accepted send: one failed
    // attempt, stored.
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].attempts == 1)
        .await;
    // A lab read acknowledges a worker turn without waking stretches or
    // starting a new quiet period, unlike the usual worker barrier.
    let (reply, seen) = oneshot::channel();
    module
        .send(
            &owner,
            Job::SummaryLab {
                from: 1,
                until: 1,
                reply,
            },
        )
        .unwrap();
    wait_for_event(seen)
        .await
        .expect("the counted worker did not answer the read")
        .unwrap()
        .unwrap();
    let during = passes() - before;
    assert!(during < 40, "{during} worker loop passes in an idle hour");
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    assert!(is_running(&module, &owner));
    drop(run);
    tokio::time::sleep(QUIET_AFTER + Duration::from_secs(1)).await;
    assert!(is_quiet(&module, &owner));
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
}

/// A write that never reaches a model is retried after 5 minutes, then 10,
/// 20, 40 and 60, and stays at 60 while that lasts. The first delivered
/// send resets the wait.
#[tokio::test(start_paused = true)]
async fn undelivered_retries_back_off_to_an_hour_and_a_delivered_send_resets_them() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "backoff");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 1);
    f.runner.0.host_refused.store(true, Ordering::SeqCst);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at.is_some())
        .await;
    let first = rows(&module, &owner)[0].next_attempt_at.unwrap();
    assert_eq!(first - module.inner.stretch_clock.now(), 5 * 60_000);
    let mut stored = vec![first];
    for sends in 2..=8 {
        if sends == 7 {
            // Delivered, but the reply is unusable: a failed attempt.
            f.runner.0.host_refused.store(false, Ordering::SeqCst);
            f.runner.0.invalid.store(true, Ordering::SeqCst);
        } else if sends == 8 {
            f.runner.0.host_refused.store(true, Ordering::SeqCst);
        }
        while f.runner.sends().len() < sends {
            stay_active(&module, &owner, 1).await;
            module.barrier(&owner).unwrap().await.unwrap();
        }
        let previous = *stored.last().unwrap();
        f.runner
            .wait_for_stretch_update(|| rows(&module, &owner)[0].next_attempt_at > Some(previous))
            .await;
        stored.push(rows(&module, &owner)[0].next_attempt_at.unwrap());
    }
    // Each retry runs when the previous wait ends, so the stored times are
    // apart by each wait in turn.
    let minutes: Vec<_> = stored.windows(2).map(|w| (w[1] - w[0]) / 60_000).collect();
    assert_eq!(minutes, [10, 20, 40, 60, 60, 5, 5]);
    assert_eq!(rows(&module, &owner)[0].attempts, 1);
    assert_eq!(f.runner.sends().len(), 8);
}

/// A prompt over the window of every route is not a passing condition:
/// it counts as a failed attempt and takes the stored backoff.
#[tokio::test(start_paused = true)]
async fn a_prompt_over_every_window_is_a_failed_attempt() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "too-long");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 1);
    f.runner.0.window.store(2_000, Ordering::SeqCst);
    setup(&module, &owner);
    f.runner
        .wait_for_stretch_update(|| {
            rows(&module, &owner)
                .first()
                .is_some_and(|row| row.attempts == 1)
        })
        .await;
    let first = rows(&module, &owner)[0].next_attempt_at.unwrap();
    assert_eq!(first - module.inner.stretch_clock.now(), 5 * 60_000);
    stay_active(&module, &owner, 6).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].attempts == 2)
        .await;
    let second = rows(&module, &owner)[0].next_attempt_at.unwrap();
    assert_eq!((second - first) / 60_000, 10);
    assert!(f.runner.sends().is_empty());
}

/// A save the store refuses because the stretch changed during the write
/// asks for nothing at once: the next check comes from the usual triggers.
#[tokio::test(start_paused = true)]
async fn a_refused_save_asks_for_no_write_at_once() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "recut");
    let settings = direct_settings();
    let mut session = direct_session(&module, &owner, true);
    let db = module.inner.db.as_ref().unwrap();
    let sent = rows(&module, &owner).remove(0);
    // The stretch is cut again over other input while its text is written.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET input_fingerprint = 'changed' WHERE stretch_index = 1",
            [],
        )
        .unwrap()
    });
    let lease = ready(module.inner.stretch_queue.key(&owner));
    let permit = ready(module.inner.stretch_queue.permit());
    let event = stretch_worker::Event::completed(lease, permit, sent, text());
    let mut worker = stretch_worker::Worker::default();
    worker.handle(&module.inner, &mut session, &settings, event);
    // Poll the worker's next decision, rather than giving another write
    // time to reach the runner. A requested check is immediately ready.
    assert_eq!(worker.phase_name(), "idle");
    let mut next = std::pin::pin!(worker.next());
    assert!(futures_util::poll!(&mut next).is_pending());
    let row = rows(&module, &owner).remove(0);
    assert!(!row.has_text());
    assert_eq!((row.attempts, row.next_attempt_at), (0, None));
}

/// A row with a one-line form but no longer form has no text the renderer
/// can print. The writer picks it and the save takes its result, so it is
/// written once instead of being sent again and again.
#[tokio::test(start_paused = true)]
async fn a_row_with_only_a_one_line_form_is_written_once() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "one-line");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 1);
    crate::summary::stretch::cut_history_stretches(db, &owner.harness, &owner.session, 1).unwrap();
    db.with_connection(|conn| {
        conn.execute("UPDATE history_stretches SET p4 = 'Line'", [])
            .unwrap()
    });
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    f.runner
        .wait_for_stretch_update(|| rows(&module, &owner)[0].has_text())
        .await;
    let_go_quiet(&module, &owner).await;
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    let row = rows(&module, &owner).remove(0);
    assert!(row.has_text());
    assert_eq!(row.forms[3].as_deref(), Some("Work."));
}

fn ready<T, W>(admission: queue::Admission<T, W>) -> T {
    match admission {
        queue::Admission::Ready(value) => value,
        queue::Admission::Wait(_) => panic!("nothing else holds the key or the permits"),
    }
}

fn direct_settings() -> Settings {
    Settings {
        history_budget_percentage: HISTORY_SHARE,
        memory_enabled: false,
        ..Settings::default()
    }
}

/// A session of its own, with two closed stretches stored, for tests that
/// drive the stretch worker's `handle` directly instead of through the
/// session's worker.
fn direct_session(module: &Module<MockRunner>, owner: &SessionRef, summarizer: bool) -> Session {
    let route = Route {
        session: owner.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    direct_session_with_history(module, &route, summarizer, 2)
}

fn direct_session_with_history(
    module: &Module<MockRunner>,
    route: &Route,
    summarizer: bool,
    stretches: usize,
) -> Session {
    let db = module.inner.db.as_ref().unwrap();
    let owner = &route.session;
    seed_history(db, owner, stretches);
    crate::summary::stretch::cut_history_stretches(db, &owner.harness, &owner.session, 1).unwrap();
    let request = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        100_000,
        0,
        rules(),
        vec![],
        1,
    );
    let mut features = crate::preset::features("head").unwrap();
    features.summarizer = summarizer;
    let mut session = Session::new(route, &request, features, module.inner.db.clone());
    if route.personal() {
        // A live Setup installs the scope after construction. A direct worker
        // fixture can load that stamp as a resumed session would.
        session.restore(crate::store::Durable {
            chat_scope: route.chat_scope.as_deref().cloned(),
            ..session.durable()
        });
    }
    assert_eq!(session.personal(), route.personal());
    assert_eq!(session.supports_stretch_writes(), summarizer);
    session
}

fn text() -> crate::summary::stretch::write::child::WriteOutcome {
    use crate::summary::stretch::write::child::{Text, WriteOutcome};
    WriteOutcome::Written(Text {
        forms: ["Longest", "Lighter", "Short", "Line"].map(|form| Some(form.to_owned())),
        form_tokens: [Some(4), Some(3), Some(2), Some(1)],
        model: "test/model".into(),
        child: None,
    })
}

fn due(module: &Module<MockRunner>, owner: &SessionRef) -> Result<schedule::Checked, String> {
    Ok(schedule::Checked::Due {
        stretch: Box::new(rows(module, owner).remove(0)),
        input: "## 1-10 · importance 10 · Earlier changes\nWork.".into(),
        deletion_fence: module
            .inner
            .db
            .as_ref()
            .unwrap()
            .with_connection(|conn| mc_db::side_chats::Fence::capture(conn, &[]))
            .unwrap(),
    })
}

/// An ordinary run or its second turn, counted for the session, holds a
/// write both at its check and again just before the model call.
#[tokio::test]
async fn a_counted_ordinary_run_holds_the_check_and_the_call() {
    ordinary_run_holds_the_check_and_call(false).await;
}

#[tokio::test]
async fn a_counted_ordinary_run_holds_a_rewrite_at_check_and_call() {
    ordinary_run_holds_the_check_and_call(true).await;
}

async fn ordinary_run_holds_the_check_and_call(rewrite: bool) {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "counted");
    let settings = direct_settings();
    let mut session = direct_session(&module, &owner, true);
    if rewrite {
        let db = module.inner.db.as_ref().unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE history_stretches SET p1='Old text', p4='Old line', next_attempt_at=1",
                [],
            )
            .unwrap();
        });
    }
    assert!(session.stretch_write_admitted(&settings));
    let mut worker = stretch_worker::Worker::default();
    let run = module.inner.runs.start(&owner);
    let event = stretch_worker::Event::Check(None);
    worker.handle(&module.inner, &mut session, &settings, event);
    assert_eq!(worker.phase_name(), "blocked");
    assert!(!module.inner.stretch_queue.holds(&owner));
    // A run counted after the check: the fresh check before the call holds.
    let lease = ready(module.inner.stretch_queue.key(&owner));
    let plan = session.stretch_plan(&settings);
    let event = stretch_worker::Event::prepared(lease, plan, due(&module, &owner));
    worker.handle(&module.inner, &mut session, &settings, event);
    assert_eq!(worker.phase_name(), "blocked");
    assert!(!module.inner.stretch_queue.holds(&owner));
    // Control: without the counted run the same write starts.
    drop(run);
    let lease = ready(module.inner.stretch_queue.key(&owner));
    let plan = session.stretch_plan(&settings);
    let event = stretch_worker::Event::prepared(lease, plan, due(&module, &owner));
    worker.handle(&module.inner, &mut session, &settings, event);
    assert_eq!(worker.phase_name(), "running");
    f.runner.wait_for(1).await;
}

/// A check prepared under another model, history budget or set of
/// summaries is not sent: the worker checks again instead.
#[tokio::test]
async fn a_check_prepared_under_an_old_plan_is_checked_again() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "stale-plan");
    let settings = direct_settings();
    let mut session = direct_session(&module, &owner, true);
    let mut worker = stretch_worker::Worker::default();
    for change in ["model", "budget", "revision"] {
        let mut plan = session.stretch_plan(&settings);
        match change {
            "model" => plan.model = "test/other".into(),
            "budget" => plan.budget += 1,
            _ => plan.summaries.replace(Vec::new()),
        }
        assert_ne!(
            plan.summaries.revision() == session.stretch_plan(&settings).summaries.revision(),
            change == "revision",
            "the revision differs only in its own case"
        );
        let lease = ready(module.inner.stretch_queue.key(&owner));
        let event = stretch_worker::Event::prepared(lease, plan, due(&module, &owner));
        worker.handle(&module.inner, &mut session, &settings, event);
        assert_eq!(worker.phase_name(), "requested", "{change}");
        assert!(!module.inner.stretch_queue.holds(&owner), "{change}");
    }
    assert!(f.runner.sends().is_empty());
}

/// Once the module stops, the worker starts no stretch work.
#[tokio::test]
async fn a_stopped_module_starts_no_stretch_check() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "stopped");
    let settings = direct_settings();
    let mut session = direct_session(&module, &owner, true);
    let inner = Arc::clone(&module.inner);
    drop(module);
    let mut worker = stretch_worker::Worker::default();
    worker.handle(
        &inner,
        &mut session,
        &settings,
        stretch_worker::Event::Check(None),
    );
    assert_eq!(worker.phase_name(), "idle");
    assert!(!inner.stretch_queue.holds(&owner));
}

/// A finished text the model was paid for is stored even when the session
/// no longer writes texts.
#[tokio::test]
async fn a_finished_text_is_stored_after_the_session_stops_writing() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "no-longer");
    let settings = direct_settings();
    let mut session = direct_session(&module, &owner, false);
    let mut worker = stretch_worker::Worker::default();
    let lease = ready(module.inner.stretch_queue.key(&owner));
    let permit = ready(module.inner.stretch_queue.permit());
    let stretch = rows(&module, &owner).remove(0);
    let event = stretch_worker::Event::completed(lease, permit, stretch, text());
    worker.handle(&module.inner, &mut session, &settings, event);
    assert!(rows(&module, &owner)[0].has_text());
    assert!(!module.inner.stretch_queue.holds(&owner));
}

/// A save that fails with a storage error is tried again each second, up
/// to three times. One that never succeeds gives the text up and checks
/// again after five minutes.
#[tokio::test(start_paused = true)]
async fn a_failed_save_is_tried_again_each_second_then_waits_five_minutes() {
    for heals in [true, false] {
        let f = Fixture::new(None);
        let module = f.module();
        let owner = key("runner", "store-fails");
        let settings = direct_settings();
        let mut session = direct_session(&module, &owner, true);
        let db = module.inner.db.as_ref().unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER refuse_saves BEFORE UPDATE ON history_stretches
                 BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;",
            )
            .unwrap()
        });
        let mut worker = stretch_worker::Worker::default();
        let lease = ready(module.inner.stretch_queue.key(&owner));
        let permit = ready(module.inner.stretch_queue.permit());
        let stretch = rows(&module, &owner).remove(0);
        let started = tokio::time::Instant::now();
        let event = stretch_worker::Event::completed(lease, permit, stretch, text());
        worker.handle(&module.inner, &mut session, &settings, event);
        assert_eq!(worker.phase_name(), "saving");
        // The key stays held while the result waits to be saved.
        assert!(module.inner.stretch_queue.holds(&owner));
        if heals {
            db.with_connection(|conn| conn.execute_batch("DROP TRIGGER refuse_saves").unwrap());
        }
        let mut retries = 0;
        while worker.phase_name() == "saving" {
            let event = worker.next().await;
            retries += 1;
            assert!(matches!(event, stretch_worker::Event::Completed(_)));
            assert_eq!(started.elapsed(), Duration::from_secs(retries));
            worker.handle(&module.inner, &mut session, &settings, event);
        }
        assert!(!module.inner.stretch_queue.holds(&owner));
        if heals {
            assert_eq!(retries, 1);
            assert!(rows(&module, &owner)[0].has_text());
            assert_eq!(worker.phase_name(), "requested");
        } else {
            assert_eq!(retries, 3);
            assert!(!rows(&module, &owner)[0].has_text());
            assert_eq!(worker.phase_name(), "timer");
            let event = worker.next().await;
            assert!(matches!(event, stretch_worker::Event::Check(None)));
            assert_eq!(
                started.elapsed(),
                Duration::from_secs(3) + Duration::from_secs(5 * 60)
            );
        }
    }
}
