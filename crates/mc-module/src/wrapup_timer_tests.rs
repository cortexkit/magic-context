use super::*;
use crate::summary::account_wait::TEST_CLOCK;
use std::time::Duration;
use tokio::time::Instant;

const EPOCH: i64 = 1_800_000_000_000;
const MS_PER_MINUTE: i64 = 60_000;

// A retired chat's wrap-up retry, on this file's fixture.
#[path = "wrapup_retire_tests.rs"]
mod retire_tests;

// The view a harness switch's wrap-up hands over, on this file's fixture.
#[path = "wrapup_switch_view_tests.rs"]
mod switch_view_tests;

// Why a wrap-up has no model, on this file's fixture.
#[path = "wrapup_no_model_tests.rs"]
mod no_model_tests;

// A wrap-up held back by a spending limit, on this file's fixture.
#[path = "wrapup_spend_limit_tests.rs"]
mod spend_limit_tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Failed,
    Empty,
    Account,
    RouteUnavailable,
    /// Routing has no model and names no time to ask again.
    NoModel,
    /// The runner pauses each run for a spending limit that starts anew nine
    /// hours after the start.
    SpendLimit,
    Publish,
    BlockedResult,
    HoldPublication,
}

pub(super) struct Script {
    mode: Mutex<Mode>,
    at: Instant,
    sends: Mutex<Vec<i64>>,
    empty_reads: Mutex<Vec<i64>>,
    empty_read: tokio::sync::Notify,
    waits: Mutex<Vec<i64>>,
    result_entered: tokio::sync::Notify,
    result_release: tokio::sync::Semaphore,
    publication_reads: Mutex<Vec<i64>>,
    held_publication: std::sync::atomic::AtomicBool,
}

impl Script {
    pub(super) fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    pub(super) fn at_ms(&self) -> i64 {
        self.at.elapsed().as_millis() as i64
    }

    pub(super) fn record_send(&self) {
        self.sends.lock().unwrap().push(self.at_ms());
    }

    /// `run.result` of a run that a spending limit holds back.
    pub(super) fn spend_limited(&self) -> Option<RunResult> {
        (self.mode() == Mode::SpendLimit).then(|| {
            crate::summary::spend_limit_fixture::paused(EPOCH + 9 * 60 * MS_PER_MINUTE, None)
        })
    }

    pub(super) fn record_empty(&self) {
        self.empty_reads.lock().unwrap().push(self.at_ms());
        self.empty_read.notify_one();
    }

    pub(super) async fn finish_child(&self) {
        match self.mode() {
            Mode::BlockedResult => {
                self.result_entered.notify_one();
                self.result_release.acquire().await.unwrap().forget();
            }
            Mode::HoldPublication => self
                .held_publication
                .store(true, std::sync::atomic::Ordering::Relaxed),
            _ => {}
        }
    }

    pub(super) fn hold_publication_read(&self) -> bool {
        if self.mode() != Mode::HoldPublication
            || !self
                .held_publication
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        self.publication_reads.lock().unwrap().push(self.at_ms());
        true
    }

    pub(super) fn route_wait(&self) -> Option<crate::routing::RouteError> {
        let reason = match self.mode() {
            Mode::Account => "quota_or_cooldown",
            Mode::RouteUnavailable | Mode::NoModel => "no_available_model",
            _ => return None,
        };
        let mut detail = json!({"reason": reason});
        if self.mode() != Mode::NoModel {
            detail["reset_at_ms"] = json!(EPOCH + 12 * MS_PER_MINUTE);
        }
        self.waits.lock().unwrap().push(self.at_ms());
        Some(crate::routing::RouteError {
            code: "no_route".into(),
            message: "fixture wait".into(),
            detail: Some(detail),
        })
    }
}

/// The apps' principal: a command of the person.
fn person() -> subc_protocol::Principal {
    subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    }
}

struct Fixture {
    original: Session,
    route: crate::route::Route,
    setup: cortexkit_role_compaction::setup::SetupRequest,
    settings: Settings,
    script: Arc<Script>,
    trace: Arc<Trace>,
    store: crate::store::Store,
    db: std::path::PathBuf,
    _dir: tempfile::TempDir,
    _clock: std::sync::mpsc::Sender<()>,
}

impl Fixture {
    async fn new(mode: Mode) -> Self {
        // Tokio otherwise jumps to its next timer when the app read or
        // search index is answering on another thread. This parked blocking
        // task keeps time paused; it does no work until the fixture drops.
        let (clock, release) = std::sync::mpsc::channel();
        let (ready, entered) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = ready.send(());
            let _ = release.recv();
        });
        entered.await.unwrap();
        let (original, _, settings) = wrapup::ready();
        let (_, _, route, mut setup, _) = fixture();
        setup.preset = "head".into();
        setup.newest = original.index.entries().last().map(cursor);
        let script = Arc::new(Script {
            mode: Mutex::new(mode),
            at: Instant::now(),
            sends: Mutex::default(),
            empty_reads: Mutex::default(),
            empty_read: Default::default(),
            waits: Mutex::default(),
            result_entered: Default::default(),
            result_release: tokio::sync::Semaphore::new(0),
            publication_reads: Mutex::default(),
            held_publication: Default::default(),
        });
        let trace = Arc::new(Trace {
            complete: true,
            retry: Some(script.clone()),
            ..Default::default()
        });
        *trace.runner.entries.lock().unwrap() = original.index.entries().to_vec();
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let db = dir.path().join("context.db");
        ContextDb::create_for_tests(&db).unwrap();
        Self {
            original,
            route,
            setup,
            settings,
            script,
            trace,
            store,
            db,
            _dir: dir,
            _clock: clock,
        }
    }

    async fn start(&self) -> crate::module::Module<SummaryClient> {
        let module = self.new_module();
        TEST_CLOCK
            .scope((EPOCH, self.script.at), async {
                module
                    .setup(self.route.clone(), self.setup.clone())
                    .unwrap();
            })
            .await;
        self.idle(&module).await;
        module.search_idle(self.key()).await.unwrap();
        module
    }

    fn new_module(&self) -> crate::module::Module<SummaryClient> {
        crate::module::Module::new(
            SummaryClient(self.trace.clone()),
            self.settings.clone(),
            Some(ContextDb::open(&self.db).unwrap()),
            Some(crate::store::Store::open(&self.store.path).unwrap()),
        )
    }

    fn key(&self) -> &SessionRef {
        &self.original.key
    }

    async fn command(&self, module: &crate::module::Module<SummaryClient>) {
        self.command_named(module, "quiet-wrapup").await;
        self.idle(module).await;
    }

    async fn preview(&self, module: &crate::module::Module<SummaryClient>) -> wire::Preview {
        let p = wrapup::request(&self.original, Some(2));
        let body = serde_json::to_vec(&json!({"method":"commands.preview", "params":p})).unwrap();
        let p = module.command_request(&person(), &body).await.unwrap();
        let p: wire::Preview = serde_json::from_value(p).unwrap();
        assert!(p.available, "{p:?}");
        p
    }

    async fn command_named(&self, module: &crate::module::Module<SummaryClient>, id: &str) {
        let p = self.preview(module).await;
        let r =
            wire::ModuleRunRequest::new(wrapup::request(&self.original, Some(2)), p.version, id);
        let body = serde_json::to_vec(&json!({"method":"commands.run", "params":r})).unwrap();
        assert_eq!(
            module.command_request(&person(), &body).await.unwrap()["outcome"],
            "scheduled"
        );
    }

    fn mode(&self, mode: Mode) {
        *self.script.mode.lock().unwrap() = mode;
    }

    async fn status(&self, module: &crate::module::Module<SummaryClient>) -> Value {
        module
            .app_request(
                "session_data.read",
                json!({"session":self.key(),"section":"summarizer"}),
            )
            .await
            .unwrap()["row"]["summarizer"]
            .clone()
    }

    fn saved(&self) -> crate::store::Durable {
        self.store.load(self.key()).unwrap()
    }

    async fn at(&self, module: &crate::module::Module<SummaryClient>, ms: i64) {
        let delay = u64::try_from(ms - self.script.at_ms()).expect("move the clock forward");
        tokio::time::advance(Duration::from_millis(delay)).await;
        self.idle(module).await;
    }

    async fn idle(&self, module: &crate::module::Module<SummaryClient>) {
        // Each barrier lets the worker and zero-latency fake runner exchange
        // jobs without advancing any of the clock under test.
        for _ in 0..32 {
            tokio::task::yield_now().await;
            if !module.retry_test_barrier(self.key()).await {
                tokio::task::yield_now().await;
                if !module.retry_test_barrier(self.key()).await {
                    return;
                }
            }
        }
        panic!("the fake runner still has a summary job");
    }

    fn sends(&self) -> Vec<i64> {
        self.script.sends.lock().unwrap().clone()
    }

    async fn stop(&self, module: &crate::module::Module<SummaryClient>) {
        let key = self.key();
        let key = cortexkit_role_tool_provider::stop_session::SessionKey::new(
            &key.runner,
            &key.harness,
            &key.session,
        );
        module.stop_session(key, "stop-wrapup".into()).await;
    }
}

async fn hang_guard<T>(message: &str, work: impl std::future::Future<Output = T>) -> T {
    // The test clock is held at the scenario's deadline. A separate
    // watchdog fails a stuck exchange without advancing any product timer.
    let (release, waiting) = std::sync::mpsc::channel::<()>();
    let watchdog =
        tokio::task::spawn_blocking(move || waiting.recv_timeout(Duration::from_secs(300)));
    tokio::select! {
        biased;
        _ = watchdog => panic!("{message}"),
        result = work => {
            drop(release);
            result
        }
    }
}

async fn retry_hold(mode: Mode, delay: i64) {
    let f = Fixture::new(mode).await;
    let module = f.start().await;
    f.command(&module).await;
    let before = f.sends();
    match mode {
        Mode::Failed => assert!(!before.is_empty()),
        Mode::Empty => assert_eq!(*f.script.empty_reads.lock().unwrap(), [0]),
        Mode::Account | Mode::RouteUnavailable => assert_eq!(*f.script.waits.lock().unwrap(), [0]),
        Mode::NoModel
        | Mode::SpendLimit
        | Mode::Publish
        | Mode::BlockedResult
        | Mode::HoldPublication => unreachable!(),
    }
    assert!(before.iter().all(|at| *at == 0));
    let deadline = f.saved().wrapup_retry.unwrap().next().unwrap();
    assert_eq!(deadline.at_ms, EPOCH + delay);
    f.mode(Mode::Publish);
    f.at(&module, delay - 1).await;
    assert_eq!(f.sends(), before, "did not start before the deadline");
    f.at(&module, delay).await;
    assert_eq!(&f.sends()[before.len()..], &[delay]);
    let status = f.status(&module).await;
    assert_eq!(status["wrapup"]["ended"], "finished");
    assert_eq!(status["wrapup"]["runs_done"], 1);
    assert!(f.saved().wrapup_retry.is_none());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_retries_failed_run_by_wall_time() {
    retry_hold(Mode::Failed, MS_PER_MINUTE).await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_preview_and_status_recover_after_a_timer_publication() {
    let f = Fixture::new(Mode::Failed).await;
    let module = f.start().await;
    f.command(&module).await;
    let caller = subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    };
    // The completed wrap-up leaves two messages raw, so a fresh preview
    // with keep=0 still has a Summarizer fact to compare with the app's status.
    let params = wrapup::request(&f.original, Some(0));
    let body = serde_json::to_vec(&json!({"method":"commands.preview", "params":params})).unwrap();
    let preview_state = || async {
        let preview: wire::Preview =
            serde_json::from_value(module.command_request(&caller, &body).await.unwrap()).unwrap();
        preview
            .facts
            .expect("raw history remains")
            .into_iter()
            .find(|fact| fact.label == "Summarizer")
            .unwrap()
            .data
            .state
            .unwrap()
    };
    assert_eq!(preview_state().await, "paused");
    let status = f.status(&module).await;
    assert_eq!(status["state"], "paused");
    assert_eq!(status["until_ms"], EPOCH + MS_PER_MINUTE);
    f.mode(Mode::Publish);
    f.at(&module, MS_PER_MINUTE).await;
    let status = f.status(&module).await;
    assert_eq!(status["wrapup"]["ended"], "finished");
    let preview = preview_state().await;
    assert!(
        matches!(preview.as_str(), "building" | "ready"),
        "preview {preview}, status {status}"
    );
    assert_eq!(
        status["state"],
        if preview == "building" {
            "running"
        } else {
            "idle"
        }
    );
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_retries_empty_result_without_new_history() {
    retry_hold(Mode::Empty, MS_PER_MINUTE).await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_retries_account_wait_at_reset_without_being_freed() {
    retry_hold(Mode::Account, 12 * MS_PER_MINUTE).await;
}

#[tokio::test(start_paused = true)]
async fn summary_route_retry_keeps_wrapup_backoff_and_expiry() {
    let f = Fixture::new(Mode::RouteUnavailable).await;
    let module = f.start().await;
    f.command(&module).await;
    let before = f.saved().wrapup_retry.unwrap();
    assert_eq!(before.next().unwrap().at_ms, EPOCH + 12 * MS_PER_MINUTE);
    f.mode(Mode::Publish);
    f.at(&module, 1_000).await;
    TEST_CLOCK
        .scope((EPOCH, f.script.at), async {
            module.retry_summary_routes(EPOCH + 1_000);
        })
        .await;
    f.idle(&module).await;
    let after = f.saved().wrapup_retry.unwrap();
    assert_eq!(after.next().unwrap().at_ms, EPOCH + MS_PER_MINUTE);
    let before = before.pause_details(EPOCH).unwrap();
    let after = after.pause_details(EPOCH).unwrap();
    assert_eq!(after.expires_ms, before.expires_ms);
    assert_eq!(after.tries, before.tries);
    f.at(&module, MS_PER_MINUTE - 1).await;
    assert!(f.sends().is_empty());
    f.at(&module, MS_PER_MINUTE).await;
    assert_eq!(f.sends(), [MS_PER_MINUTE]);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

#[tokio::test(start_paused = true)]
async fn a_discarded_summary_dispatches_its_replacement_without_another_chat_message() {
    let mut f = Fixture::new(Mode::Publish).await;
    let db = Arc::new(set_up_summary_deletion(&mut f, &[1, 2]));
    // Both deletions happen after their sends reach the runner, but before
    // it answers, so neither refusal can count as wrap-up progress.
    for id in [1, 2] {
        let db = db.clone();
        f.trace
            .before_child_send_answers
            .lock()
            .unwrap()
            .push_back(Box::new(move || delete_summary_input(&db, id)));
    }
    let module = f.start().await;
    f.command(&module).await;
    assert_eq!(
        f.sends(),
        [0, 0, 0],
        "each deletion restarts the summary once, without a notice or timer"
    );
    assert_no_deleted_summary(&db);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

const DELETED_PROJECT: &str = "pj-summary-deleted";
const DELETED_ANSWER: &str = "The Zephyr pilot account is tied to the mint environment.";

fn set_up_summary_deletion(f: &mut Fixture, ids: &[i64]) -> ContextDb {
    f.route.project = Some(crate::route::Project {
        id: DELETED_PROJECT.into(),
        root: f._dir.path().to_str().unwrap().into(),
    });
    let trace = Arc::get_mut(&mut f.trace).unwrap();
    trace.telemetry = Some(TelemetryCase::Stored);
    trace.deleted_first_answer = Some(DELETED_ANSWER);
    let db = ContextDb::open(&f.db).unwrap();
    db.with_connection(|conn| {
        for id in ids {
            conn.execute("INSERT INTO primers(id,project_path,question,answer,created_at,updated_at,last_observed_at)
                 VALUES(?1,?2,?3,?4,1,1,1)", rusqlite::params![id,DELETED_PROJECT,format!("What is pilot rule {id}?"),DELETED_ANSWER]).unwrap();
        }
    });
    db
}

fn delete_summary_input(db: &ContextDb, id: i64) {
    use mc_db::side_chats::{self, Scope};
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        assert_eq!(
            tx.execute(
                "DELETE FROM primers WHERE id=?1 AND answer=?2",
                rusqlite::params![id, DELETED_ANSWER]
            )
            .unwrap(),
            1
        );
        side_chats::deleted(
            &tx,
            &[Scope::Project(DELETED_PROJECT)],
            crate::memory_writes::now_ms(),
        )
        .unwrap();
        tx.commit().unwrap();
    });
}

fn assert_no_deleted_summary(db: &ContextDb) {
    db.with_connection(|conn| {
        let stored: i64 = conn
            .query_row(
                "SELECT count(*) FROM compartments WHERE instr(COALESCE(p1, ''), ?1) > 0",
                [DELETED_ANSWER],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            stored, 0,
            "discard the stale answer before offering its replacement"
        );
    });
}

#[tokio::test(start_paused = true)]
async fn an_automatic_summary_discarded_at_publication_is_replaced_without_another_notice() {
    use cortexkit_role_compaction::{
        notice::{Conditions, NoticeRequest},
        tokens::PartTokens,
    };
    let mut f = Fixture::new(Mode::BlockedResult).await;
    let db = set_up_summary_deletion(&mut f, &[1]);
    f.setup.context_window = 10_000;
    f.setup.output_reserve = 0;
    for entry in f.trace.runner.entries.lock().unwrap().iter_mut() {
        entry.parts[0].tokens = Some(PartTokens::count(450));
    }
    let module = f.start().await;
    let mut conditions = Conditions::new(
        f.setup.model.clone(),
        f.setup.context_window,
        f.setup.output_reserve,
        f.setup.rules.clone(),
    );
    conditions.last_prompt_tokens = Some(9_800);
    let mut notice = NoticeRequest::new(1, conditions);
    notice.newest.clone_from(&f.setup.newest);
    module.notice(f.key(), notice).unwrap();
    hang_guard(
        "the automatic summary did not reach its held result",
        f.script.result_entered.notified(),
    )
    .await;
    assert_eq!(f.sends(), [0]);
    delete_summary_input(&db, 1);
    f.mode(Mode::Publish);
    f.script.result_release.add_permits(1);
    f.idle(&module).await;
    assert_eq!(
        f.sends(),
        [0, 0],
        "a discarded publication must trigger one fresh run"
    );
    assert_no_deleted_summary(&db);
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_replacement_keeps_a_timer_after_the_old_run_publishes() {
    let mut f = Fixture::new(Mode::Failed).await;
    f.setup.context_window = 1000;
    f.setup.output_reserve = 0;
    let module = f.start().await;
    f.command(&module).await;
    f.mode(Mode::BlockedResult);
    tokio::time::advance(Duration::from_millis(MS_PER_MINUTE as u64)).await;
    f.script.result_entered.notified().await;
    f.command_named(&module, "replace-while-running").await;
    f.mode(Mode::Publish);
    f.script.result_release.add_permits(1);
    f.idle(&module).await;

    let progress = f.status(&module).await["wrapup"].clone();
    assert!(progress["done_messages"].as_u64().unwrap() > 0);
    assert_eq!(progress["runs_done"], 0);
    assert!(progress.get("ended").is_none());
    assert_eq!(
        f.saved().wrapup_retry.unwrap().next().unwrap().at_ms,
        EPOCH + 2 * MS_PER_MINUTE
    );
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_retries_a_held_publication_without_another_model_run() {
    let f = Fixture::new(Mode::HoldPublication).await;
    let module = f.start().await;
    f.command(&module).await;
    assert_eq!(f.sends(), [0]);
    assert_eq!(*f.script.publication_reads.lock().unwrap(), [0]);
    assert_eq!(
        f.saved().wrapup_retry.unwrap().next().unwrap().at_ms,
        EPOCH + MS_PER_MINUTE
    );
    f.at(&module, MS_PER_MINUTE).await;
    assert_eq!(
        *f.script.publication_reads.lock().unwrap(),
        [0, MS_PER_MINUTE]
    );
    assert_eq!(
        f.saved().wrapup_retry.unwrap().next().unwrap().at_ms,
        EPOCH + 6 * MS_PER_MINUTE
    );
    f.mode(Mode::Publish);
    f.at(&module, 6 * MS_PER_MINUTE).await;
    assert_eq!(f.sends(), [0]);
    let row = f.status(&module).await;
    assert_eq!(row["wrapup"]["ended"], "finished");
    assert_eq!(row["wrapup"]["runs_done"], 1);
    assert!(f.saved().wrapup_retry.is_none());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_timer_allows_stretch_rest_and_only_the_result_wakes_it() {
    let f = Fixture::new(Mode::Account).await;
    let module = f.start().await;
    f.command(&module).await;
    f.mode(Mode::BlockedResult);
    tokio::time::advance(Duration::from_secs(10 * 60)).await;
    hang_guard("the armed deadline keeps only the session live", async {
        // A worker barrier is itself activity and would wake the writer.
        while !module.stretches_quiet_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    tokio::time::advance(Duration::from_secs(2 * 60)).await;
    hang_guard(
        "the retry did not reach its held result",
        f.script.result_entered.notified(),
    )
    .await;
    assert!(
        module.stretches_quiet_for_test(),
        "dispatch is not chat activity"
    );
    f.mode(Mode::Publish);
    f.script.result_release.add_permits(1);
    hang_guard("a finished run must wake the writer", async {
        while module.stretches_quiet_for_test() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_spends_six_tries_then_waits_for_a_notice() {
    let capture = crate::test_log::capture();
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let times = [1, 6, 21, 51, 111, 171].map(|minutes| minutes * MS_PER_MINUTE);
    let first = f.status(&module).await;
    assert_eq!(first["state"], "paused");
    assert_eq!(first["until_ms"], EPOCH + times[0]);
    assert_eq!(first["wrapup"]["done_messages"], 0);
    assert!(first["wrapup"].get("ended").is_none());
    for (i, time) in times.into_iter().enumerate() {
        f.at(&module, time - 1).await;
        assert_eq!(f.script.empty_reads.lock().unwrap().len(), i + 1);
        f.at(&module, time).await;
        assert_eq!(&f.script.empty_reads.lock().unwrap()[1..], &times[..=i]);
    }
    let status = f.status(&module).await;
    assert_eq!(status["state"], "paused");
    assert!(status.get("until_ms").is_none());
    assert_eq!(status["wrapup"]["runs_done"], 0);
    assert!(status["wrapup"].get("ended").is_none());
    assert!(f.saved().wrapup_retry.unwrap().next().is_none());
    assert_eq!(capture.count("ck-mc: wrap-up retry started"), 6);
    assert_eq!(capture.count("ck-mc: wrap-up retry tries spent"), 1);
    assert!(capture
        .text()
        .lines()
        .any(|line| line.contains("wrap-up retry tries spent")
            && line.contains("try_number=6")
            && line.contains("empty")));
    f.mode(Mode::Publish);
    f.at(&module, 180 * MS_PER_MINUTE).await;
    assert!(f.sends().is_empty(), "no seventh timer retry");
    let mut entry = text(25, "new history");
    entry.written_at = 120_000;
    f.trace.runner.entries.lock().unwrap().push(entry.clone());
    let mut wake = notice(&f.original, 1, Some(cursor(&entry)));
    wake.entries.push(entry);
    module.notice(f.key(), wake).unwrap();
    f.idle(&module).await;
    assert_eq!(f.sends().len(), 1, "an eligible notice still starts a run");
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

async fn publish_after_checkpoint(f: &Fixture) -> crate::store::Durable {
    let module = f.start().await;
    f.command(&module).await;
    let mut checkpoint = f.saved();
    // The timer saves its charged try and consumes the deadline before the
    // model starts. The only omitted write is the one after publication.
    let mut retry = serde_json::to_value(checkpoint.wrapup_retry).unwrap();
    retry["tries"] = json!(1);
    retry["next"] = Value::Null;
    checkpoint.wrapup_retry = serde_json::from_value(retry).unwrap();
    f.mode(Mode::Publish);
    f.at(&module, MS_PER_MINUTE).await;
    let row = f.status(&module).await;
    assert_eq!(row["wrapup"]["runs_done"], 1);
    assert_eq!(row["wrapup"]["through_message_id"], "m22");
    checkpoint
}

#[tokio::test(start_paused = true)]
async fn summarizer_next_setup_reconciles_committed_coverage_and_hints() {
    use futures_util::FutureExt;

    let f = Fixture::new(Mode::Empty).await;
    let checkpoint = publish_after_checkpoint(&f).await;
    // Keep the committed context.db summaries but restore the sessions.db
    // checkpoint from before the publication.
    f.store.save(f.key(), &checkpoint).unwrap();
    let module = f.new_module();
    let mut watch = module
        .app_watch("desktop".into(), json!({"sessions":[f.key()]}))
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let before = f.status(&module).await;
    assert_eq!(before["wrapup"]["done_messages"], 0);
    assert!(before["wrapup"].get("ended").is_none());

    TEST_CLOCK
        .scope((EPOCH, f.script.at), async {
            module.setup(f.route.clone(), f.setup.clone()).unwrap();
        })
        .await;
    f.idle(&module).await;
    let after = f.status(&module).await;
    assert_eq!(
        after["wrapup"]["started_ms"],
        before["wrapup"]["started_ms"]
    );
    assert_eq!(after["wrapup"]["total_messages"], 22);
    assert_eq!(after["wrapup"]["done_messages"], 22);
    assert_eq!(after["wrapup"]["runs_done"], 0);
    assert_eq!(after["wrapup"]["ended"], "finished");
    assert_eq!(after["wrapup"]["through_message_id"], "m22");
    assert!(f.saved().wrapup_target.is_none());
    let hint = watch
        .recv()
        .now_or_never()
        .expect("Setup change hint")
        .unwrap()
        .unwrap();
    assert_eq!(hint["sessions"], json!([f.key()]));
}

#[tokio::test(start_paused = true)]
async fn summarizer_setup_recovers_a_legacy_target_from_remaining_work() {
    for (until, last_mid, remaining) in [(25, "m24", 2), (23, "m22", 0)] {
        let f = Fixture::new(Mode::Empty).await;
        let mut checkpoint = publish_after_checkpoint(&f).await;
        checkpoint.summarizer_status = None;
        checkpoint.wrapup_retry = None;
        checkpoint.wrapup_target = Some(crate::session::wrapup::Target {
            until,
            last_mid: last_mid.into(),
            switch: false,
            host: false,
        });
        f.store.save(f.key(), &checkpoint).unwrap();

        let module = f.start().await;
        let row = f.status(&module).await;
        let wrapup = &row["wrapup"];
        assert_eq!(wrapup["started_ms"], EPOCH + MS_PER_MINUTE);
        assert_eq!(wrapup["total_messages"], remaining);
        assert_eq!(wrapup["done_messages"], 0);
        assert_eq!(wrapup["runs_done"], 0);
        let saved = f.saved();
        if remaining == 0 {
            assert_eq!(wrapup["ended"], "finished");
            assert_eq!(wrapup["through_message_id"], "m22");
            assert!(saved.wrapup_target.is_none());
            assert!(saved.wrapup_retry.is_none());
        } else {
            assert!(wrapup.get("ended").is_none());
            assert_eq!(row["state"], "paused");
            assert!(row.get("until_ms").is_none());
            assert!(saved.wrapup_retry.as_ref().unwrap().stopped());
            assert_eq!(saved.summarizer_status.unwrap().wrapup.unwrap().from, 23);
            f.at(&module, 2 * MS_PER_MINUTE).await;
            assert_eq!(
                f.sends().len(),
                1,
                "legacy Setup does not start another run"
            );
            let mut entry = text(25, "new history");
            entry.written_at = 120_000;
            f.trace.runner.entries.lock().unwrap().push(entry.clone());
            let mut wake = notice(&f.original, 1, Some(cursor(&entry)));
            wake.entries.push(entry);
            module.notice(f.key(), wake).unwrap();
            f.idle(&module).await;
            let finished = f.status(&module).await;
            assert_eq!(finished["wrapup"]["done_messages"], 2);
            assert_eq!(finished["wrapup"]["runs_done"], 1);
            assert_eq!(finished["wrapup"]["through_message_id"], "m24");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_legacy_checkpoint_without_retry_state_waits_for_chat_activity() {
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    f.stop(&module).await;
    let mut legacy = f.saved();
    assert!(legacy.wrapup_retry.as_ref().unwrap().stopped());
    legacy.wrapup_retry = None;
    let next = Fixture::new(Mode::Publish).await;
    next.store.save(next.key(), &legacy).unwrap();
    let restarted = next.start().await;
    next.at(&restarted, MS_PER_MINUTE).await;
    assert!(next.sends().is_empty());
    let saved = next.saved().wrapup_retry.unwrap();
    assert!(saved.stopped());
    assert!(saved.next().is_none());
    assert_eq!(next.status(&restarted).await["state"], "paused");
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_cold_read_omits_a_retry_time_until_setup() {
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let saved = f.saved();
    f.stop(&module).await;
    let next = Fixture::new(Mode::Publish).await;
    next.store.save(next.key(), &saved).unwrap();
    let restarted = next.new_module();
    let row = next.status(&restarted).await;
    assert_eq!(row["state"], "paused");
    assert!(
        row.get("until_ms").is_none(),
        "the worker has no timer before Setup"
    );
    TEST_CLOCK
        .scope((EPOCH, next.script.at), async {
            restarted
                .setup(next.route.clone(), next.setup.clone())
                .unwrap();
        })
        .await;
    next.idle(&restarted).await;
    assert_eq!(
        next.status(&restarted).await["until_ms"],
        EPOCH + MS_PER_MINUTE
    );
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_stop_answers_before_a_parked_worker_can_checkpoint() {
    use crate::agent_data::journal::{Cut, Moving, MovingState};
    use crate::agent_data::{Host, Park};
    use cortexkit_role_agent_data::step::Step;

    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let key = f.key();
    let Park::Parked(parked) = module.park(key, Duration::from_secs(30)).await else {
        panic!("the move must have parked the live worker");
    };
    module
        .journal()
        .change(|contents| {
            contents.cuts.insert(
                "parked".into(),
                Cut {
                    step: Step::Prepared,
                    ..Cut::default()
                },
            );
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = Some(Moving {
                cut: "parked".into(),
                state: MovingState::Frozen,
            });
        })
        .unwrap();
    hang_guard(
        "stop waited for the parked worker to checkpoint",
        f.stop(&module),
    )
    .await;
    assert!(!f.saved().wrapup_retry.unwrap().stopped());
    module
        .journal()
        .change(|contents| {
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = None;
        })
        .unwrap();
    drop(parked);
    f.idle(&module).await;
    assert!(f.saved().wrapup_retry.unwrap().stopped());
}

#[tokio::test(start_paused = true)]
async fn summarizer_cold_stop_keeps_a_saved_person_wait_without_a_hint() {
    use futures_util::FutureExt;

    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let mut saved = f.saved();
    f.stop(&module).await;
    let mut retry = serde_json::to_value(saved.wrapup_retry).unwrap();
    retry["wait"] = json!(["person", EPOCH + MS_PER_MINUTE]);
    saved.wrapup_retry = serde_json::from_value(retry).unwrap();

    let cold = Fixture::new(Mode::Publish).await;
    cold.store.save(cold.key(), &saved).unwrap();
    let module = cold.new_module();
    let mut watch = module
        .app_watch("desktop".into(), json!({"sessions":[cold.key()]}))
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
    let before = cold.status(&module).await;
    assert_eq!(before["on"], "person");
    cold.stop(&module).await;
    assert_eq!(cold.status(&module).await, before);
    assert!(cold.saved().wrapup_retry.unwrap().stopped());
    assert!(watch.recv().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_cold_stop_checks_only_the_saved_target() {
    use crate::agent_data::Host;

    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let saved = f.saved();
    f.stop(&module).await;

    let cold = Fixture::new(Mode::Publish).await;
    cold.store.save(cold.key(), &saved).unwrap();
    // Unknown or unreadable data elsewhere in a checkpoint must not make the
    // dispatcher decode it just to decide whether to enqueue a stop.
    let conn = rusqlite::Connection::open(&cold.store.path).unwrap();
    conn.execute(
        "UPDATE sessions SET state=json_set(state,'$.version',json('[]'))",
        [],
    )
    .unwrap();
    assert!(cold.store.read_state(cold.key()).is_err());
    let module = cold.new_module();
    assert!(!module.active(cold.key()));
    cold.stop(&module).await;
    assert!(
        module.active(cold.key()),
        "the dispatcher sees the saved target without decoding the rest"
    );
    // The worker goes on with what can be read, the stop included, and keeps
    // the text of the row that it replaces.
    cold.idle(&module).await;
    assert!(cold.saved().wrapup_retry.unwrap().stopped());
    let kept: String = conn
        .query_row(
            "SELECT CAST(content AS TEXT) FROM unreadable_states WHERE item = 'state'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(kept.contains("\"version\":[]"), "{kept}");
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_stop_for_a_cold_moving_chat_answers_and_applies_on_abort() {
    use crate::agent_data::journal::{Cut, Moving, MovingState};
    use cortexkit_role_agent_data::step::Step;

    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let saved = f.saved();
    f.stop(&module).await;
    let next = Fixture::new(Mode::Publish).await;
    next.store.save(next.key(), &saved).unwrap();
    let cold = next.new_module();
    let key = next.key();
    cold.journal()
        .change(|contents| {
            contents.cuts.insert(
                "quiet-retry".into(),
                Cut {
                    step: Step::Prepared,
                    ..Cut::default()
                },
            );
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = Some(Moving {
                cut: "quiet-retry".into(),
                state: MovingState::Frozen,
            });
        })
        .unwrap();
    hang_guard("stop waited for the cold move to finish", next.stop(&cold)).await;
    assert!(
        !next.saved().wrapup_retry.unwrap().stopped(),
        "no state writes under the hold"
    );
    cold.journal()
        .change(|contents| {
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = None;
        })
        .unwrap();
    cold.resume(key);
    next.idle(&cold).await;
    assert!(next.saved().wrapup_retry.unwrap().stopped());
}

#[tokio::test(start_paused = true)]
async fn summarizer_setup_stops_wrapup_when_the_preset_has_no_summarizer() {
    let mut f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    assert!(f.saved().wrapup_retry.unwrap().next().is_some());
    f.setup.preset = "worker".into();
    TEST_CLOCK
        .scope((EPOCH, f.script.at), async {
            module.setup(f.route.clone(), f.setup.clone()).unwrap();
        })
        .await;
    f.idle(&module).await;
    let row = f.status(&module).await;
    assert_eq!(row["state"], "idle");
    assert_eq!(row["wrapup"]["ended"], "stopped");
    assert_eq!(row["wrapup"]["reason"], "summarizer_off");
    assert_eq!(row["wrapup"]["ended_ms"], EPOCH);
    assert!(row["wrapup"].get("through_message_id").is_none());
    let saved = f.saved();
    assert!(saved.wrapup_target.is_none());
    assert!(saved.wrapup_retry.is_none());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_stop_disarms_and_survives_setup() {
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    assert!(f.saved().wrapup_retry.unwrap().next().is_some());
    f.stop(&module).await;
    let stopped = f.saved();
    assert!(stopped.wrapup_retry.as_ref().unwrap().next().is_none());
    assert!(stopped.wrapup_target.is_some());
    let status = f.status(&module).await;
    assert_eq!(status["state"], "paused");
    assert!(status.get("until_ms").is_none());
    f.mode(Mode::Publish);
    let restarted = f.start().await;
    f.at(&restarted, 10 * MS_PER_MINUTE).await;
    assert!(f.sends().is_empty());
    assert_eq!(f.saved().wrapup_retry, stopped.wrapup_retry);
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_stop_before_setup_disarms_the_saved_target() {
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    let saved = f.saved();
    f.stop(&module).await;
    let restarted = Fixture::new(Mode::Publish).await;
    restarted.store.save(restarted.key(), &saved).unwrap();
    let module = restarted.new_module();
    restarted.stop(&module).await;
    assert!(restarted.saved().wrapup_retry.unwrap().next().is_none());
    TEST_CLOCK
        .scope((EPOCH, restarted.script.at), async {
            module
                .setup(restarted.route.clone(), restarted.setup.clone())
                .unwrap();
        })
        .await;
    restarted.at(&module, 10 * MS_PER_MINUTE).await;
    assert!(restarted.sends().is_empty());
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_restart_keeps_saved_try_and_fires_past_deadline_once() {
    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    f.at(&module, MS_PER_MINUTE).await;
    let saved = f.saved();
    assert_eq!(
        saved.wrapup_retry.as_ref().unwrap().next().unwrap().at_ms,
        EPOCH + 6 * MS_PER_MINUTE
    );
    // Take the checkpoint as a crashed process left it, then shut down the
    // original schedule without writing into the restarted process's store.
    f.stop(&module).await;
    for pause in [0, 7 * MS_PER_MINUTE] {
        let next = Fixture::new(Mode::Empty).await;
        next.store.save(next.key(), &saved).unwrap();
        tokio::time::advance(Duration::from_millis(pause as u64)).await;
        let restarted = next.start().await;
        if pause == 0 {
            next.at(&restarted, 6 * MS_PER_MINUTE - 1).await;
            assert!(next.script.empty_reads.lock().unwrap().is_empty());
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        hang_guard("the restored retry did not finish", async {
            next.script.empty_read.notified().await;
            // The read marks dispatch, not completion. The run stays
            // counted until the worker handles its result.
            while restarted.retry_test_barrier(next.key()).await {}
        })
        .await;
        assert_eq!(
            *next.script.empty_reads.lock().unwrap(),
            [pause.max(6 * MS_PER_MINUTE)]
        );
        assert_eq!(
            next.saved().wrapup_retry.unwrap().next().unwrap().at_ms,
            EPOCH + pause.max(6 * MS_PER_MINUTE) + 15 * MS_PER_MINUTE
        );
        next.stop(&restarted).await;
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_wrapup_move_holds_the_due_job_until_the_gate_opens() {
    use crate::agent_data::journal::{Cut, Moving, MovingState};
    use cortexkit_role_agent_data::step::Step;

    let f = Fixture::new(Mode::Empty).await;
    let module = f.start().await;
    f.command(&module).await;
    f.mode(Mode::Publish);
    let key = f.key();
    module
        .journal()
        .change(|contents| {
            contents.cuts.insert(
                "quiet-retry".into(),
                Cut {
                    step: Step::Prepared,
                    ..Cut::default()
                },
            );
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = Some(Moving {
                cut: "quiet-retry".into(),
                state: MovingState::Frozen,
            });
        })
        .unwrap();
    f.at(&module, 2 * MS_PER_MINUTE).await;
    assert!(f.sends().is_empty());
    assert_eq!(
        f.saved().wrapup_retry.unwrap().next().unwrap().at_ms,
        EPOCH + MS_PER_MINUTE
    );
    module
        .journal()
        .change(|contents| {
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = None;
        })
        .unwrap();
    module.resume(key);
    tokio::task::yield_now().await;
    f.idle(&module).await;
    assert_eq!(f.sends(), [2 * MS_PER_MINUTE]);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

/// A wrap-up waiting on its retry deadline, then a harness switch's move of
/// that chat. The test runs `move.run`'s own steps around the mover, in its
/// order (`harness_switch::hold`, `quiesce_for_move`, `after_mover`), and in
/// place of the mover writes the records the mover leaves when it has moved
/// a chat. It does not run the mover's row rewrite; the harness switch's
/// service tests run the real mover on the recorded list. Before, during and
/// after the move the old name's retry job never runs and no summary is sent;
/// after the release its worker, with any job it held, is gone; and the new
/// name's first Setup starts with no wrap-up.
#[tokio::test(start_paused = true)]
async fn quiet_wrapup_a_harness_switch_move_drops_the_waiting_retry() {
    use crate::agent_data::gate::SwitchKind;
    use crate::harness_switch::{after_mover, hold, quiesce_for_move, Chat, ListRef, MoveParams};

    let f = Fixture::new(Mode::Failed).await;
    let module = f.start().await;
    f.command(&module).await;
    let sent = f.sends();
    assert!(!sent.is_empty(), "the first run failed and was sent");
    let deadline = f.saved().wrapup_retry.unwrap().next().unwrap();
    assert_eq!(deadline.at_ms, EPOCH + MS_PER_MINUTE);
    f.mode(Mode::Publish);
    let old = f.key().clone();
    let new = SessionRef::new("broca", "claude-code", "cc-moved");
    let chat = |key: &SessionRef| Chat {
        harness: key.harness.clone(),
        session: key.session.clone(),
        runner: key.runner.clone(),
    };
    let params = MoveParams {
        switch_id: "s1".into(),
        source: chat(&old),
        destination: chat(&new),
        list: serde_json::from_value::<ListRef>(json!({
            "id": "unused", "bytes": 1, "sha256": "0".repeat(64),
            "messages": 0, "served_by": "source",
        }))
        .unwrap(),
    };

    // No work of the service owns this hold (its works are numbered from 1).
    let held = hold(&module, &params, SwitchKind::Check, 0).await.unwrap();
    quiesce_for_move(&module, &params, &held).await.unwrap();
    // The old name has no worker now, so the clock moves without the
    // fixture's worker barrier.
    let script = f.script.clone();
    let to = |ms: i64| {
        let script = script.clone();
        async move {
            let delay = u64::try_from(ms - script.at_ms()).unwrap();
            tokio::time::advance(Duration::from_millis(delay)).await;
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
        }
    };
    // During the move the deadline passes.
    to(2 * MS_PER_MINUTE).await;
    assert_eq!(f.sends(), sent);
    assert!(module.wrapup_retries_run().is_empty());
    assert!(!module.has_worker(&old.harness, &old.session));

    // The records the mover leaves for a finished move: the old name's
    // outgoing record and the new name's incoming one.
    let record = json!({
        "state": "moved", "source_runner_entries": true,
        "runner": new.runner, "harness": new.harness, "session": new.session,
        "source_harness": old.harness, "source_session": old.session,
    })
    .to_string();
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    for key in [&old, &new] {
        conn.execute(
            "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                crate::move_in::fence_key(&key.harness, &key.session),
                record
            ],
        )
        .unwrap();
    }
    assert!(after_mover(&module, &params, held).await.unwrap());

    // After the release, long past the deadline: nothing runs for the old
    // name, which has no worker and answers that it moved.
    to(10 * MS_PER_MINUTE).await;
    assert_eq!(f.sends(), sent);
    assert!(module.wrapup_retries_run().is_empty());
    assert!(!module.has_worker(&old.harness, &old.session));
    let gated = module.journal().gate().check(&old).unwrap_err();
    assert_eq!(gated.code, crate::agent_data::SESSION_MOVED);
    let read = module
        .app_request(
            "session_data.read",
            json!({"session": old, "section": "summarizer"}),
        )
        .await
        .unwrap_err();
    assert_eq!(read.code, crate::agent_data::SESSION_MOVED);

    // The new name's first Setup starts with no wrap-up.
    let route = crate::route::Route {
        session: new.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    module.setup(route, f.setup.clone()).unwrap();
    module.idle(&new).await.unwrap();
    let state = f.store.load(&new);
    assert!(state
        .as_ref()
        .is_none_or(|state| state.wrapup_target.is_none()));
    assert!(state.is_none_or(|state| state.wrapup_retry.is_none()));
    assert!(module.wrapup_retries_run().is_empty());
}

/// The control for the test above: without a move, the same waiting retry's
/// job runs at its deadline, and the counter the test reads records it.
#[tokio::test(start_paused = true)]
async fn quiet_wrapup_retry_job_runs_at_its_deadline_without_a_move() {
    let f = Fixture::new(Mode::Failed).await;
    let module = f.start().await;
    f.command(&module).await;
    f.mode(Mode::Publish);
    assert!(module.wrapup_retries_run().is_empty());
    f.at(&module, MS_PER_MINUTE).await;
    assert_eq!(module.wrapup_retries_run(), [f.key().clone()]);
}
