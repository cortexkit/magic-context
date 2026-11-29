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
    run::{FinalMessage, RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest},
};
use std::path::PathBuf;
use tokio::sync::Semaphore;

const VALID: &str = "=== P1 ===\nEarlier changes and follow-up.\n=== P2 ===\nEarlier work and follow-up.\n=== P3 ===\nEarlier work.\n=== P4 ===\nWork.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Stretch,
    Shorten,
    Ordinary,
}

#[derive(Clone)]
struct MockRunner(Arc<Trace>);

struct Trace {
    entries: Mutex<Vec<Entry>>,
    offered: Mutex<Vec<(SessionRef, View)>>,
    sends: Mutex<Vec<(SessionRef, Turn, SendRequest)>>,
    next_decision: AtomicUsize,
    hold: Mutex<Option<Turn>>,
    release: Semaphore,
    invalid: AtomicBool,
    over_first: bool,
    host_refused: AtomicBool,
    cleanup: AtomicUsize,
}

impl MockRunner {
    fn new(hold: Option<Turn>) -> Self {
        let trace = Trace {
            entries: Mutex::default(),
            offered: Mutex::default(),
            sends: Mutex::default(),
            next_decision: AtomicUsize::new(0),
            hold: Mutex::new(hold),
            release: Semaphore::new(0),
            invalid: AtomicBool::new(false),
            over_first: hold == Some(Turn::Shorten),
            host_refused: AtomicBool::new(false),
            cleanup: AtomicUsize::new(0),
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
        let limit = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let turns = self.sends();
            if turns.len() >= count {
                return;
            }
            assert!(
                std::time::Instant::now() < limit,
                "wanted {count} sends, saw {turns:?}"
            );
            tokio::task::yield_now().await;
        }
    }
}

impl RunnerClient for MockRunner {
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
        self.0
            .sends
            .lock()
            .unwrap()
            .push((child.session.clone(), turn, request));
        if turn == Turn::Stretch && self.0.host_refused.load(Ordering::SeqCst) {
            return Ok(SendReply::new("not_delivered")
                .with_reason(cortexkit_role_llm_runner::send::REASON_HOST_REFUSED));
        }
        let mut receipt = SendReply::new("active");
        receipt.run_id = Some(format!("{turn:?}"));
        Ok(receipt)
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        let turn = match request.run_id.as_str() {
            "Stretch" => Turn::Stretch,
            "Shorten" => Turn::Shorten,
            "Ordinary" => Turn::Ordinary,
            _ => unreachable!(),
        };
        let hold = *self.0.hold.lock().unwrap() == Some(turn);
        if hold {
            self.0.release.acquire().await.unwrap().forget();
        }
        let text = match turn {
            Turn::Stretch if self.0.invalid.load(Ordering::SeqCst) => "No valid forms".into(),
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

    async fn retract_child_send(&self, _: &Child, _: &str) -> Result<bool, ClientError> {
        self.0.cleanup.fetch_add(1, Ordering::SeqCst);
        Ok(true)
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
        if request
            .exclude
            .as_ref()
            .is_some_and(|exclude| !exclude.is_empty())
        {
            return Err(crate::routing::RouteError {
                code: "no_route".into(),
                message: "no fallback".into(),
                detail: None,
            });
        }
        let route = RouteRef::new("test", "model");
        let runner = RunnerRef::new(&request.runners.unwrap()[0], route.clone());
        let id = self.0.next_decision.fetch_add(1, Ordering::SeqCst);
        Ok(SelectAnswer::new(
            format!("decision-{id}"),
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "mock",
        ))
    }
    async fn report(&self, _: ReportRequest) {}
}

async fn spin_until(mut condition: impl FnMut() -> bool) {
    // Keep the task runnable while a blocking store job works. In tests with
    // paused time this prevents the retry clock from ticking on its own.
    let limit = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(
            std::time::Instant::now() < limit,
            "the worker did not reach the expected state"
        );
        tokio::task::yield_now().await;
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
        title: "Earlier changes".into(),
        content: text.into(),
        importance: Some(10),
        p1: Some(text.into()),
        p2: Some(text.into()),
        p3: None,
        p4: None,
        episode_type: None,
    }
}

fn setup(module: &Module<MockRunner>, session: &SessionRef) {
    let route = Route {
        session: session.clone(),
        project: None,
        workdir: None,
        agent_id: None,
    };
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
        Module::with_journal(
            self.runner.clone(),
            Settings {
                history_budget_percentage: 0.00002,
                memory_enabled: false,
                ..Settings::default()
            },
            Some(ContextDb::open(&self.db).unwrap()),
            Some(Store::open(&self.state).unwrap()),
            Arc::new(crate::agent_data::Journal::in_memory()),
            true,
        )
    }
}

fn rows(module: &Module<MockRunner>, owner: &SessionRef) -> Vec<HistoryStretch> {
    module
        .inner
        .db
        .as_ref()
        .unwrap()
        .history_stretches(&owner.harness, &owner.session)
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
    spin_until(|| {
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
                |row| crate::store::read_unsigned::<u64>(row, 0)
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
    spin_until(|| rows(&module, &owner)[0].has_text()).await;
    assert_eq!(
        rows(&module, &owner)[0].forms[0].as_deref(),
        Some("Shortened earlier work.")
    );
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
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
    spin_until(|| {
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
        drop(module);
        spin_until(|| !queue.holds(&owner)).await;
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
        spin_until(|| rows(&module, &owner)[0].has_text()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_active_refused_write_waits_five_minutes_and_retries_oldest_first() {
    let f = Fixture::new(None);
    let module = f.module();
    let owner = key("runner", "retries");
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    f.runner.0.host_refused.store(true, Ordering::SeqCst);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    spin_until(|| rows(&module, &owner)[0].next_attempt_at.is_some()).await;
    let saved = rows(&module, &owner);
    assert_eq!(saved[0].attempts, 0);
    assert!(saved[0].next_attempt_at.unwrap() >= module.inner.stretch_clock.now() + 299_900);
    assert!(saved[1].next_attempt_at.is_none());
    f.runner.0.host_refused.store(false, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(299)).await;
    assert_eq!(f.runner.sends().len(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    f.runner.wait_for(2).await;
    spin_until(|| rows(&module, &owner).iter().all(HistoryStretch::has_text)).await;
    let sends = f.runner.0.sends.lock().unwrap();
    let prompts: Vec<_> = sends
        .iter()
        .map(|(_, _, r)| r.prompt.as_deref().unwrap())
        .collect();
    assert!(prompts[0].starts_with("## 1-10"));
    assert!(prompts[1].starts_with("## 1-10"));
    assert!(prompts[2].starts_with("## 11-20"));
}

async fn let_go_quiet(module: &Module<MockRunner>, owner: &SessionRef) {
    module.search_idle(owner).await.unwrap();
    module.flush_app_snapshots().await;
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
        spin_until(|| rows(&module, &owner)[0].attempts == 10).await;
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
        let until = module.inner.stretch_clock.deadline(next);
        tokio::time::advance(
            until.saturating_duration_since(tokio::time::Instant::now()) + Duration::from_secs(1),
        )
        .await;
        assert!(matches!(
            module.inner.workers.lock().unwrap().get(&owner),
            Some(Slot::Quiet(_))
        ));
        assert_eq!(f.runner.sends().len(), 1);
        f.runner.0.invalid.store(false, Ordering::SeqCst);
        notice(&module, &owner, 4, 1_000);
        f.runner.wait_for(2).await;
        spin_until(|| rows(&module, &owner)[0].has_text()).await;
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
    spin_until(|| module.inner.stretch_queue.key_waiters(&b) == 1).await;
    assert!(f.runner.sends().is_empty());
    assert!(rows(&module, &b).is_empty());
    drop(empty_owner);
    f.runner.wait_for(1).await;
    spin_until(|| rows(&module, &b)[0].has_text()).await;
    assert_eq!(f.runner.0.sends.lock().unwrap()[0].0.runner, b.runner);
    assert!(f.runner.0.offered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_move_parks_without_waiting_for_the_stretch_and_drops_its_result() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let owner = SessionRef::new("thalamus-harness", "pi", "moving");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &owner, 2);
    setup(&module, &owner);
    f.runner.wait_for(1).await;
    assert!(module.inner.stretch_queue.holds(&owner));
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
    assert!(module.inner.journal.gate().check(&owner).is_err());
    f.runner.0.release.add_permits(1);
    spin_until(|| !module.inner.stretch_queue.holds(&owner)).await;
    module.barrier(&owner).unwrap().await.unwrap();
    assert_eq!(f.runner.sends(), [Turn::Stretch]);
    assert_eq!(f.runner.0.cleanup.load(Ordering::SeqCst), 0);
    let saved = rows(&module, &owner);
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().all(|row| !row.has_text() && row.attempts == 0));
}
