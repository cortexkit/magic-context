//! `move.check` and `move.run` against real stores and a fake runner that
//! serves the move list: every answer and refusal, repeat safety, the
//! `running` answer and attaching, the gate against other movers, a crash
//! after the mover's first write, and a restart.
//!
//! The chat is the synthetic one the `ck-mc move-in` tests move
//! (`testdata/harness-change-move/forward.json`): `opencode2/oc-synthetic`
//! with one summary, moving to `claude-code/cc-synthetic`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine;
use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::*;
use crate::client::{Child, ClientError};

#[path = "broca_tests.rs"]
mod broca_tests;
#[path = "closing_look_tests.rs"]
mod closing_look_tests;
#[path = "cold_wrapup_command_tests.rs"]
mod cold_wrapup_command_tests;
#[path = "first_call_tests.rs"]
mod first_call_tests;
#[path = "holds_and_cleanup_tests.rs"]
mod holds_and_cleanup_tests;
#[path = "idle_send_tests.rs"]
mod idle_send_tests;
#[path = "owner_end_tests.rs"]
mod owner_end_tests;
#[path = "retire_tests.rs"]
mod retire_tests;
#[path = "setup_tests.rs"]
mod setup_tests;
#[path = "thalamus_tests.rs"]
mod thalamus_tests;
#[path = "watch_gate_tests.rs"]
mod watch_gate_tests;
#[path = "wrapup_guard_tests.rs"]
mod wrapup_guard_tests;
#[path = "wrapup_samples_tests.rs"]
mod wrapup_samples_tests;
#[path = "wrapup_service_tests.rs"]
mod wrapup_service_tests;
#[path = "wrapup_start_tests.rs"]
mod wrapup_start_tests;
use setup_tests::setup_request;

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
/// The same chats, with a message the store does not know: the mover
/// refuses it before any write (`ordinal_mismatch`).
const REFUSE: &str = include_str!("../../testdata/harness-change-move/refuse.json");

/// One test at a time: the store work's hook is process-wide, and a test
/// that blocks the work must not catch another test's.
pub(super) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The runner both chats live on, as far as the list is concerned: it
/// serves the lists it holds in one page each, and holds every page request
/// while `open` is false.
struct Lists {
    lists: Mutex<HashMap<String, Vec<u8>>>,
    pages: AtomicUsize,
    open: watch::Sender<bool>,
    page_requested: tokio::sync::Notify,
    /// Every view a chat's worker offered, and the one the runner reports
    /// as applied (none unless a test sets it).
    offered: Mutex<Vec<cortexkit_role_compaction::view::View>>,
    applied: Mutex<Option<cortexkit_role_compaction::view::View>>,
    /// Transcript reads of a chat's worker, and whether they answer now.
    reads: AtomicUsize,
    reads_open: watch::Sender<bool>,
    /// The chat's transcript as the runner serves it, whole, after the
    /// ordinal a read asks from (empty unless a test sets it).
    transcript: Mutex<Option<ReadPage>>,
    /// Answers the next transcript reads get, one each, before the
    /// transcript is served.
    read_answers: Mutex<std::collections::VecDeque<Result<ReadPage, ClientError>>>,
    /// Every transcript read's request, in order.
    read_requests: Mutex<Vec<ReadRequest>>,
    /// The refusal `session.applied_view` gets while set.
    applied_refusal: Mutex<Option<ClientError>>,
    /// How many `session.applied_view` reads were made.
    applied_reads: AtomicUsize,
    /// How many sends (a turn or a summary run) were asked for.
    sends: AtomicUsize,
    /// How many summary models were asked for: one per summary run started.
    selects: AtomicUsize,
    /// Whether the summary model question answers now; while false the run
    /// that asked waits, in flight.
    selects_open: watch::Sender<bool>,
    /// When installed, let the summary reach the child send and report its scope.
    child_scope: Mutex<Option<tokio::sync::oneshot::Sender<Result<String, ClientError>>>>,
    fleet: Mutex<Option<Value>>,
    idle_sends: Mutex<idle_send_tests::Recorded>,
}

impl Default for Lists {
    fn default() -> Self {
        Self {
            lists: Mutex::default(),
            pages: AtomicUsize::new(0),
            open: watch::channel(true).0,
            page_requested: tokio::sync::Notify::new(),
            offered: Mutex::default(),
            applied: Mutex::default(),
            reads: AtomicUsize::new(0),
            reads_open: watch::channel(true).0,
            transcript: Mutex::default(),
            read_answers: Mutex::default(),
            read_requests: Mutex::default(),
            applied_refusal: Mutex::default(),
            applied_reads: AtomicUsize::new(0),
            sends: AtomicUsize::new(0),
            selects: AtomicUsize::new(0),
            selects_open: watch::channel(true).0,
            child_scope: Mutex::default(),
            fleet: Mutex::default(),
            idle_sends: Mutex::default(),
        }
    }
}

struct Runner(Arc<Lists>);

impl RunnerClient for Runner {
    async fn send_status_available(&self, _: &SessionRef) -> Option<bool> {
        Some(self.0.idle_sends.lock().unwrap().enabled)
    }

    async fn send_status(
        &self,
        key: &SessionRef,
        request: cortexkit_role_llm_runner::send_status::SendStatusRequest,
    ) -> Result<SendReply, ClientError> {
        self.0.idle_sends.lock().unwrap().status(key, request)
    }

    async fn retract_own_send(
        &self,
        key: &SessionRef,
        request: cortexkit_role_llm_runner::retract::RetractRequest,
    ) -> Result<cortexkit_role_llm_runner::retract::RetractReply, ClientError> {
        self.0.idle_sends.lock().unwrap().retract(key, request)
    }

    async fn harness_move_list_page(
        &self,
        chat: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let mut open = self.0.open.subscribe();
        if !*open.borrow() {
            self.0.page_requested.notify_one();
        }
        let _ = open.wait_for(|open| *open).await;
        self.0.pages.fetch_add(1, Ordering::SeqCst);
        let id = request["list_id"].as_str().unwrap();
        let refused = |code: &str| Err(ClientError::refused(code, "refused"));
        match id {
            "list-forbidden" => return refused("compaction_not_permitted"),
            "list-caller-forbidden" => return refused("caller_forbidden"),
            "list-served-by-destination" => return refused("harness_move_served_by_destination"),
            "list-unknown-method" => return refused("unknown_method"),
            // As a runner answers for a new chat that has not started.
            "list-on-the-old-chat" if *chat == destination() => {
                return refused("compaction_not_permitted")
            }
            _ => {}
        }
        let Some(list) = self.0.lists.lock().unwrap().get(id).cloned() else {
            return Err(ClientError::refused(list::RUNNER_LIST_GONE, "no such list"));
        };
        let offset = request["offset"].as_u64().unwrap() as usize;
        let page = json!({
            "list_id": id,
            "offset": offset,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&list[offset..]),
            "next_offset": null,
        });
        // Each reply body goes through the real client's decoder, as on the
        // wire; `list-enveloped` wraps its page as another route would.
        let body = if id == "list-enveloped" {
            json!({ "result": page })
        } else {
            page
        };
        crate::transport::decode_list_page(&serde_json::to_vec(&body).unwrap())
    }

    // A chat's own runner calls, for a worker of the chats: the transcript
    // a test set (empty by default), every view taken.
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        self.0.reads.fetch_add(1, Ordering::SeqCst);
        let mut open = self.0.reads_open.subscribe();
        let _ = open.wait_for(|open| *open).await;
        self.0.read_requests.lock().unwrap().push(request.clone());
        if let Some(answer) = self.0.read_answers.lock().unwrap().pop_front() {
            return answer;
        }
        let Some(whole) = self.0.transcript.lock().unwrap().clone() else {
            return Ok(ReadPage::new(
                vec![],
                cortexkit_role_compaction::read::Head::new(),
            ));
        };
        let after = match &request.select {
            cortexkit_role_compaction::read::Select::After { after_ordinal, .. } => {
                after_ordinal.unwrap_or(0)
            }
            _ => u64::MAX,
        };
        let mut page = whole;
        page.entries.retain(|entry| entry.ordinal > after);
        page.next_after = None;
        Ok(page)
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0.offered.lock().unwrap().push(request.view);
        Ok(ApplyViewAnswer::Accepted)
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        self.0.applied_reads.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = self.0.applied_refusal.lock().unwrap().clone() {
            return Err(refusal);
        }
        let mut answer = AppliedViewAnswer::default();
        answer.view = self.0.applied.lock().unwrap().clone();
        answer.applied_by = answer.view.as_ref().map(|_| crate::MODULE_ID.to_owned());
        Ok(answer)
    }
    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        if request["method"] != "agent.fleet_identity" {
            return None;
        }
        let fleet = self.0.fleet.lock().unwrap();
        Some(Ok(serde_json::to_vec(fleet.as_ref()?).unwrap()))
    }
    // A summary run a wrap-up starts fails at once: the tests here follow
    // what the service answers, not the run.
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        self.0.sends.fetch_add(1, Ordering::SeqCst);
        Err(ClientError::new("the test runner sends nothing"))
    }
    async fn send_child(&self, child: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        self.0.sends.fetch_add(1, Ordering::SeqCst);
        if let Some(report) = self.0.child_scope.lock().unwrap().take() {
            let _ = report.send(child.project_root.clone().ok_or_else(|| {
                ClientError::new(
                    "the session has no project folder, so its summarizer has no child scope",
                )
            }));
        }
        Err(ClientError::new("the test runner sends nothing"))
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("the test runner has no child"))
    }
}

impl Router for Runner {
    async fn select(
        &self,
        request: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        // No summary model: a summary run a wrap-up starts ends at once.
        self.0.selects.fetch_add(1, Ordering::SeqCst);
        let mut open = self.0.selects_open.subscribe();
        let _ = open.wait_for(|open| *open).await;
        if self.0.child_scope.lock().unwrap().is_some() {
            use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer};
            let route = RouteRef::new("test", "summary-model");
            let runner =
                RunnerRef::new(request.runners.as_ref().unwrap()[0].clone(), route.clone());
            return Ok(SelectAnswer::new(
                "summary-decision",
                route,
                runner,
                400_000,
                32_000,
                u64::MAX,
                "test",
            ));
        }
        Err(crate::routing::RouteError {
            code: "routing_unavailable".into(),
            message: "the test runner routes nothing".into(),
            detail: None,
        })
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

fn source() -> SessionRef {
    SessionRef::new("thalamus", "opencode2", "oc-synthetic")
}

fn destination() -> SessionRef {
    SessionRef::new("thalamus-harness", "claude-code", "cc-synthetic")
}

/// A request's params for `switch_id`, naming list `id` with `bytes`.
fn params(switch_id: &str, id: &str, bytes: &[u8]) -> Value {
    json!({
        "switch_id": switch_id,
        "source": {"harness": "opencode2", "session": "oc-synthetic", "runner": "thalamus"},
        "destination": {"harness": "claude-code", "session": "cc-synthetic", "runner": "thalamus-harness"},
        "list": {
            "id": id,
            "bytes": bytes.len(),
            "sha256": format!("{:x}", Sha256::digest(bytes)),
            "messages": 6,
            "served_by": "source",
        },
    })
}

fn forward(switch_id: &str) -> Value {
    params(switch_id, "list-forward", FORWARD.as_bytes())
}

struct Fixture {
    dir: tempfile::TempDir,
    lists: Arc<Lists>,
    module: Module<Runner>,
}

impl Fixture {
    /// The source chat with its one summary, and the runner holding the
    /// forward list and the list the mover refuses.
    fn new() -> Self {
        Self::with_summary(true)
    }

    fn with_summary(summary: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        if summary {
            crate::context_db::open_connection(&dir.path().join("context.db"), Default::default()).unwrap().execute_batch(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
                 VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);",
            ).unwrap();
            // The module's saved state of the old chat: what makes it known.
            crate::store::Store::open(&dir.path().join("sessions.db"))
                .unwrap()
                .save(&source(), &crate::store::Durable::default())
                .unwrap();
        }
        let lists = Arc::new(Lists::default());
        lists.lists.lock().unwrap().extend([
            ("list-forward".to_owned(), FORWARD.as_bytes().to_vec()),
            ("list-refuse".to_owned(), REFUSE.as_bytes().to_vec()),
        ]);
        let module = Self::start(dir.path(), &lists);
        Self { dir, lists, module }
    }

    fn start(dir: &Path, lists: &Arc<Lists>) -> Module<Runner> {
        Module::with_journal(
            Runner(Arc::clone(lists)),
            crate::pass::Settings::default(),
            Some(crate::context_db::ContextDb::open(&dir.join("context.db")).unwrap()),
            Some(crate::store::Store::open(&dir.join("sessions.db")).unwrap()),
            Arc::new(crate::agent_data::Journal::in_memory()),
            false,
        )
    }

    /// A new module process on the same stores: nothing in memory survives.
    fn restart(&mut self) {
        self.module = Self::start(self.dir.path(), &self.lists);
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    async fn call(&self, method: &str, params: &Value) -> Result<Value, Refusal> {
        handle(&self.module, &wire::encode(method, params)).await
    }

    async fn settle(&self, method: &str, params: &Value) -> Outcome {
        settle_module(&self.module, method, params).await
    }

    async fn outcome(&self, method: &str, params: &Value) -> Outcome {
        outcome_module(&self.module, method, params).await
    }

    /// Every row of both stores, table by table, read on a connection of
    /// the test's own.
    fn dump(&self) -> Vec<String> {
        ["context.db", "sessions.db"]
            .into_iter()
            .flat_map(|name| dump(&self.path(name)))
            .collect()
    }

    fn pages(&self) -> usize {
        self.lists.pages.load(Ordering::SeqCst)
    }

    fn gate(&self) -> &crate::agent_data::Gate {
        self.module.journal().gate()
    }
}

fn dump(path: &Path) -> Vec<String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut lines = Vec::new();
    for table in tables {
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let values: Vec<String> = (0..columns)
                .map(|index| format!("{:?}", row.get_ref(index).unwrap()))
                .collect();
            lines.push(format!("{table}: {}", values.join(" | ")));
        }
    }
    lines
}

fn ok_check() -> Value {
    json!({"state": "done", "ok": true, "messages": 6, "summaries": 1, "hidden_unsummarized": 0})
}

/// Stop the store work of the next check or move where it holds both
/// names, until the returned sender sends; `reached` fires when it gets
/// there.
fn stop_store_work() -> (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (arrived, reached) = tokio::sync::oneshot::channel();
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(move || {
        let _ = arrived.send(());
        let _ = wait.recv();
    }));
    (release, reached)
}

#[tokio::test]
async fn a_check_answers_ok_and_writes_nothing() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let before = fixture.dump();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(fixture.dump(), before);
    assert_eq!(fixture.pages(), 1);
    // The check held nothing after it ended, and never held the chat from
    // being served.
    assert_eq!(fixture.gate().check(&source()), Ok(()));
    assert!(!fixture.gate().switch_held("opencode2", "oc-synthetic"));
}

#[tokio::test]
async fn a_check_reports_every_obstacle_and_writes_nothing() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let before = fixture.dump();
    let answer = fixture
        .outcome(MOVE_CHECK, &params("s1", "list-refuse", REFUSE.as_bytes()))
        .await
        .unwrap();
    assert_eq!(answer["state"], "done");
    assert_eq!(answer["ok"], false);
    let obstacles = answer["obstacles"].as_array().unwrap();
    assert!(
        obstacles
            .iter()
            .any(|obstacle| obstacle["code"] == "ordinal_mismatch"
                && obstacle["count"].as_u64() > Some(0)),
        "{answer}"
    );
    assert_eq!(fixture.dump(), before);
}

#[tokio::test]
async fn a_check_of_a_chat_this_module_does_not_know_is_refused() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::with_summary(false);
    let refusal = fixture
        .outcome(MOVE_CHECK, &forward("s1"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, SESSION_UNKNOWN, "{refusal:?}");
}

#[tokio::test]
async fn a_check_refuses_a_list_it_cannot_have() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-bad".into(), b"not a move list".to_vec());
    let before = fixture.dump();
    let gone = params("s1", "list-nowhere", FORWARD.as_bytes());
    let mut mismatch = forward("s2");
    mismatch["list"]["sha256"] = format!("{:x}", Sha256::digest(b"another list")).into();
    let unreadable = params("s3", "list-bad", b"not a move list");
    for (request, code) in [
        (gone, list::LIST_GONE),
        (mismatch, list::LIST_MISMATCH),
        (unreadable, list::LIST_UNREADABLE),
    ] {
        let refusal = fixture.outcome(MOVE_CHECK, &request).await.unwrap_err();
        assert_eq!(refusal.code, code, "{refusal:?}");
    }
    assert_eq!(fixture.dump(), before);
}

#[tokio::test]
async fn a_request_is_checked_before_anything_runs() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let refusal = fixture
        .call("move.abort", &forward("s1"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, wire::codes::UNKNOWN_METHOD);
    let mut bad_sum = forward("s1");
    bad_sum["list"]["sha256"] = "ABC".into();
    let mut unknown_field = forward("s1");
    unknown_field["list"]["extra"] = true.into();
    let mut no_switch = forward("s1");
    no_switch.as_object_mut().unwrap().remove("switch_id");
    let mut empty_switch = forward("s1");
    empty_switch["switch_id"] = "".into();
    for request in [bad_sum, unknown_field, no_switch, empty_switch] {
        for method in [MOVE_CHECK, MOVE_RUN] {
            let refusal = fixture.call(method, &request).await.unwrap_err();
            assert_eq!(
                refusal.code,
                wire::codes::INVALID_PARAMS,
                "{request}: {refusal:?}"
            );
        }
    }
    assert_eq!(fixture.pages(), 0);
}

#[tokio::test]
async fn an_identical_check_answers_again_and_a_different_one_conflicts() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let first = fixture.settle(MOVE_CHECK, &forward("s1")).await.unwrap();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap(),
        first
    );
    assert_eq!(fixture.pages(), 1, "the identical check did not run again");
    let mut other = forward("s1");
    other["list"]["messages"] = 7.into();
    let refusal = fixture.call(MOVE_CHECK, &other).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);
    // Another switch id is another piece of work.
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s2")).await.unwrap(),
        first
    );
    assert_eq!(fixture.pages(), 2);
}

#[tokio::test]
async fn a_refusal_is_not_remembered() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let request = params("s1", "list-later", FORWARD.as_bytes());
    assert_eq!(
        fixture
            .outcome(MOVE_CHECK, &request)
            .await
            .unwrap_err()
            .code,
        list::LIST_GONE
    );
    // The identical request runs again.
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-later".into(), FORWARD.as_bytes().to_vec());
    assert_eq!(fixture.settle(MOVE_CHECK, &request).await, Ok(ok_check()));
    // After a refusal, a different request under the same switch id runs
    // too: nothing was remembered to conflict with.
    let gone = params("s2", "list-nowhere", FORWARD.as_bytes());
    assert_eq!(
        fixture.outcome(MOVE_CHECK, &gone).await.unwrap_err().code,
        list::LIST_GONE
    );
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s2")).await,
        Ok(ok_check())
    );
}

#[tokio::test]
async fn a_run_needs_a_successful_check_of_the_same_list_in_this_process() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    let before = fixture.dump();
    // Never checked.
    let refusal = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, NOT_CHECKED);
    // Checked with obstacles.
    let refuse = params("s2", "list-refuse", REFUSE.as_bytes());
    assert_eq!(
        fixture.outcome(MOVE_CHECK, &refuse).await.unwrap()["ok"],
        false
    );
    let refusal = fixture.call(MOVE_RUN, &refuse).await.unwrap_err();
    assert_eq!(refusal.code, NOT_CHECKED);
    // Checked under another switch id.
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s3")).await,
        Ok(ok_check())
    );
    let refusal = fixture.call(MOVE_RUN, &forward("s4")).await.unwrap_err();
    assert_eq!(refusal.code, NOT_CHECKED);
    // Checked, then the module restarted.
    fixture.restart();
    let refusal = fixture.call(MOVE_RUN, &forward("s3")).await.unwrap_err();
    assert_eq!(refusal.code, NOT_CHECKED);
    assert_eq!(fixture.dump(), before);
    // Not refused for the wrong reason: checked again here, it moves.
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s3")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s3")).await.unwrap()["state"],
        "done"
    );
}

#[tokio::test]
async fn harness_switch_leaves_pi_settled_at_rows_at_the_source_id() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let conn = Connection::open(fixture.path("context.db")).unwrap();
    let expected = seed_pi_settled_at(&conn, &source().session);
    assert_ne!(source().session, destination().session);
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert!(moved.get("late_source_rows").is_none());
    assert_eq!(pi_settled_at_rows(&conn), expected);
}

#[tokio::test]
async fn switch_logs_one_private_timing_breakdown_for_each_operation() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let request = forward("trace-switch-id");
    let refused_check = params("refused-check-id", "list-nowhere", FORWARD.as_bytes());
    let refused_run = forward("refused-run-id");
    assert_eq!(
        fixture.settle(MOVE_CHECK, &refused_run).await,
        Ok(ok_check())
    );
    let bytes = fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .remove("list-forward")
        .unwrap();
    let mut refused_log = crate::test_log::capture();
    for (method, refused) in [(MOVE_CHECK, &refused_check), (MOVE_RUN, &refused_run)] {
        let error = fixture.outcome(method, refused).await.unwrap_err();
        assert_eq!(error.code, list::LIST_GONE);
    }
    refused_log.stop();
    let refused_log = refused_log.text();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-forward".into(), bytes);
    let log = crate::test_log::capture();
    assert_eq!(fixture.settle(MOVE_CHECK, &request).await, Ok(ok_check()));
    assert_eq!(
        fixture.settle(MOVE_RUN, &request).await.unwrap()["state"],
        "done"
    );
    let log = log.text();
    for (operation, is_write) in [("move.check", false), ("move.run", true)] {
        let marker = format!("ck-mc: harness switch: {operation} timings");
        let refused_lines: Vec<_> = refused_log
            .lines()
            .filter(|line| line.contains(&marker))
            .collect();
        assert_eq!(refused_lines.len(), 1, "{refused_log}");
        let refused_id = if is_write {
            "refused-run-id"
        } else {
            "refused-check-id"
        };
        assert!(refused_lines[0].contains(&format!("switch_id={refused_id}")));
        assert!(refused_lines[0].contains(" ok=false"));
        let lines: Vec<_> = log.lines().filter(|line| line.contains(&marker)).collect();
        assert_eq!(lines.len(), 1, "{log}");
        let line = lines[0];
        for field in [
            "elapsed_ms",
            "plan_read_ms",
            "plan_save_ms",
            "write_ms",
            "slowest_tables_ms",
            "pause_ms",
            "checkpoint_ms",
            "lock_wait_ms",
            "first_view_ms",
        ] {
            assert!(line.contains(&format!(" {field}=")), "{line}");
        }
        assert_eq!(line.contains("slowest_tables_ms=[]"), !is_write, "{line}");
        assert!(line.contains("switch_id=trace-switch-id"));
        assert!(!line.contains(&source().session));
        assert!(!line.contains(&destination().session));
    }
    let conn = Connection::open(fixture.path("context.db")).unwrap();
    crate::move_in::tests::summary_word_integrity(&conn);
}

#[tokio::test]
async fn a_run_moves_and_a_repeat_answers_the_same_bytes_writing_nothing() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert_eq!(moved["tag_checkpoint"], 42);
    assert!(moved["view"]["edits"].is_array(), "{moved}");
    assert!(moved.get("source_advanced").is_none());
    let bytes = result_bytes(&moved);
    // The move's records hold the old name and serve the new one.
    assert_eq!(
        fixture.gate().check(&source()).unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
    assert_eq!(fixture.gate().check(&destination()), Ok(()));
    assert!(!fixture.gate().switch_held("opencode2", "oc-synthetic"));

    let before = fixture.dump();
    let pages = fixture.pages();
    // For the check that an older build opens a store this one wrote: keep
    // a copy of both stores and the answer.
    if let Some(out) = std::env::var_os("MC_HARNESS_SWITCH_STORE_OUT") {
        let out = PathBuf::from(out);
        std::fs::create_dir_all(&out).unwrap();
        for name in ["context.db", "sessions.db"] {
            let copy = out.join(name);
            let _ = std::fs::remove_file(&copy);
            Connection::open(fixture.path(name))
                .unwrap()
                .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
                .unwrap();
        }
        std::fs::write(out.join("moved.json"), &bytes).unwrap();
    }
    let again = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(result_bytes(&again), bytes);
    // The store answers the repeat: no page of the list is asked for.
    assert_eq!(fixture.pages(), pages, "the repeat read no list page");
    assert_eq!(fixture.dump(), before);
    // A different request under the same key: a finished move is held by
    // the store alone, which refuses a request naming another list.
    let other_list = changed_list("tag_floor");
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-other".into(), other_list.clone());
    let other = params("s1", "list-other", &other_list);
    assert_eq!(
        fixture.call(MOVE_RUN, &other).await.unwrap_err().code,
        REQUEST_CONFLICT
    );

    // After a restart the store's records answer: the identical request
    // gets the saved reply, byte for byte, writes nothing and reads no
    // page of the list, as in the same process.
    fixture.restart();
    let pages = fixture.pages();
    let restarted = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(result_bytes(&restarted), bytes);
    assert_eq!(fixture.pages(), pages, "the repeat read no list page");
    assert_eq!(fixture.dump(), before);
}

#[tokio::test(start_paused = true)]
async fn move_run_offers_the_workspace_heads_own_memories_in_the_first_view() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let agent = "agent_0000000000000002";
    let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
    let mut state = store.load(&source()).unwrap();
    state.setup_scope = Some(crate::store::SetupScope {
        workdir: None,
        project: None,
        agent_id: Some(agent.into()),
    });
    store.save(&source(), &state).unwrap();
    let mut context = crate::memory_profile::visibility_tests::coding_context();
    context.project_id = None;
    context.workspace_id = None;
    assert!(store.write_project_context(&source(), &context));
    *fixture.lists.fleet.lock().unwrap() = Some(json!({"result":{"agents":[{
        "agentId":agent,"role":"workspace_head","workspace":{"id":"workspace-1"}
    }]}}));
    crate::context_db::ContextDb::open(&fixture.path("context.db")).unwrap().with_connection(|conn| conn.execute_batch(
        "WITH m(owner,content) AS (VALUES
            ('agent_0000000000000002','The agent reviews deployments.'),
            ('other-agent','Someone else owns this note.'))
         INSERT INTO memories(level,owner_id,category,origin_category,content,status,normalized_hash,
            first_seen_at,created_at,updated_at,last_seen_at)
         SELECT 'agent',owner,'swe:architecture','ARCHITECTURE',content,'active',owner,1,1,1,1 FROM m;"
    )).unwrap();

    let params = forward("workspace-head-move");
    assert_eq!(fixture.settle(MOVE_CHECK, &params).await, Ok(ok_check()));
    let moved = fixture.settle(MOVE_RUN, &params).await.unwrap();
    assert_eq!(moved["state"], "done");
    let first_view = moved["view"].to_string();
    assert!(
        first_view.contains("The agent reviews deployments."),
        "first view lost the source chat's memory: {first_view}"
    );
    assert!(!first_view.contains("Someone else owns this note."));
}

/// Two identical calls while the work runs start one piece of work; each
/// answers `running` after five seconds (on the paused clock) and the
/// identical call after the work ends gets its answer.
#[tokio::test(start_paused = true)]
async fn identical_calls_while_running_attach_to_one_work() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let running = json!({"state": "running", "retry_after_ms": RETRY_AFTER_MS});
    for (method, switch_id) in [(MOVE_CHECK, "s1"), (MOVE_RUN, "s1")] {
        fixture.lists.open.send_replace(false);
        let pages = fixture.pages();
        let started = tokio::time::Instant::now();
        assert_eq!(
            fixture.call(method, &forward(switch_id)).await,
            Ok(running.clone())
        );
        if !zero_wait() {
            assert_eq!(started.elapsed(), WAIT);
        }
        assert_eq!(
            fixture.call(method, &forward(switch_id)).await,
            Ok(running.clone())
        );
        fixture.lists.open.send_replace(true);
        let answer = fixture.settle(method, &forward(switch_id)).await.unwrap();
        assert_eq!(answer["state"], "done", "{answer}");
        assert_eq!(fixture.pages(), pages + 1, "{method} ran once");
    }
}

/// While a move holds the chats, a second move, a check and an agent-data
/// freeze or install of the same chats are refused before anything is
/// written, and nothing serves either name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_holds_out_every_other_mover_and_stops_serving_both_names() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    for switch_id in ["first", "second"] {
        assert_eq!(
            fixture.settle(MOVE_CHECK, &forward(switch_id)).await,
            Ok(ok_check())
        );
    }
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let first =
        tokio::spawn(async move { outcome_module(&module, MOVE_RUN, &forward("first")).await });
    reached.await.unwrap();
    let before = fixture.dump();
    let refusal = fixture
        .call(MOVE_RUN, &forward("second"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    let refusal = fixture
        .call(MOVE_CHECK, &forward("third"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    for chat in [source(), destination()] {
        let held = crate::agent_data::source::switch_refusal(
            fixture.gate(),
            &cortexkit_role_agent_data::refs::Ref::new("broca-session", "ref"),
            &chat,
        )
        .unwrap_err();
        assert_eq!(held.code.as_str(), "busy");
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING
        );
        // Every runner of the name: the rows belong to all of them.
        assert!(fixture
            .gate()
            .check_any_runner(&chat.harness, &chat.session)
            .is_err());
    }
    assert_eq!(fixture.dump(), before);
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap().unwrap()["state"], "done");
    assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
}

/// While a check holds the chats, another switch and an agent-data move
/// are refused, but the chat is still served: a check writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_holds_out_other_movers_but_keeps_serving_the_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("checked")).await,
        Ok(ok_check())
    );
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let first =
        tokio::spawn(async move { outcome_module(&module, MOVE_CHECK, &forward("first")).await });
    reached.await.unwrap();
    let before = fixture.dump();
    for (method, switch_id) in [(MOVE_CHECK, "second"), (MOVE_RUN, "checked")] {
        let refusal = fixture.call(method, &forward(switch_id)).await.unwrap_err();
        assert_eq!(refusal.code, CHAT_HELD, "{method}: {refusal:?}");
    }
    for chat in [source(), destination()] {
        assert!(crate::agent_data::source::switch_refusal(
            fixture.gate(),
            &cortexkit_role_agent_data::refs::Ref::new("broca-session", "ref"),
            &chat,
        )
        .is_err());
        assert_eq!(fixture.gate().check(&chat), Ok(()));
    }
    assert_eq!(fixture.dump(), before);
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap(), Ok(ok_check()));
    // The hold ended with the check, so the refused run goes now.
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("checked")).await.unwrap()["state"],
        "done"
    );
}

/// An agent-data move in flight on either name refuses a check and a run.
#[tokio::test]
async fn a_switch_is_refused_while_an_agent_data_move_holds_a_chat() {
    let _serial = SERIAL.lock().await;
    for chat in [source(), destination()] {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.settle(MOVE_CHECK, &forward("checked")).await,
            Ok(ok_check())
        );
        fixture
            .module
            .journal()
            .change(|contents| {
                // Another runner of the same name: the rows are shared.
                contents
                    .session_mut("broca", &chat.harness, &chat.session)
                    .moving = Some(crate::agent_data::journal::Moving {
                    cut: "0123456789abcdef0123456789abcdef".into(),
                    state: crate::agent_data::journal::MovingState::Frozen,
                });
            })
            .unwrap();
        let before = fixture.dump();
        for (method, switch_id) in [(MOVE_CHECK, "other"), (MOVE_RUN, "checked")] {
            let refusal = fixture.call(method, &forward(switch_id)).await.unwrap_err();
            assert_eq!(refusal.code, CHAT_HELD, "{chat:?} {method}: {refusal:?}");
        }
        assert_eq!(fixture.dump(), before);
    }
}

/// A move that stops after the mover's first write answers
/// `move_incomplete` with `rerun: true`; the chat is then refused
/// `session_moving` everywhere, and the identical `move.run` finishes it.
#[tokio::test]
async fn a_move_stopped_after_its_first_write_is_finished_by_the_identical_run() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("runner/state_save")
    }));
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"rerun": true})));
    for chat in [source(), destination()] {
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING,
            "{chat:?}"
        );
    }
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert_eq!(
        fixture.gate().check(&source()).unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
    assert_eq!(fixture.gate().check(&destination()), Ok(()));
}

/// A refusal before the mover's first write names the mover's own code and
/// leaves both stores as they were.
#[tokio::test]
async fn a_mover_refusal_before_any_write_names_its_code() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    let before = fixture.dump();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "target_exists", "{refusal:?}");
    assert_eq!(fixture.dump(), before);
    assert_eq!(fixture.gate().check(&source()), Ok(()));
}

/// As `ck-mc move-in` does, a move is refused before any write when the
/// move journal on disk holds either name; an unreadable journal holds every
/// name.
#[tokio::test]
async fn a_run_is_refused_when_the_move_journal_on_disk_holds_the_chats() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let journal = crate::agent_data::journal::path(&fixture.path("context.db"));
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, "not a readable journal").unwrap();
    let before = fixture.dump();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(
        refusal.code,
        crate::agent_data::SESSION_MOVING,
        "{refusal:?}"
    );
    assert_eq!(fixture.dump(), before);
}

#[test]
fn a_mover_error_line_becomes_its_refusal() {
    let incomplete = mover_refusal(format!(
        "{} The chat is held. Rerun the same move request to finish it. state_save_failed: busy",
        crate::move_in::MOVE_INCOMPLETE
    ));
    assert_eq!(incomplete.code, MOVE_INCOMPLETE);
    assert_eq!(incomplete.detail, Some(json!({"rerun": true})));
    assert!(incomplete.message.starts_with("The chat is held."));
    let coded = mover_refusal("session_id_kept: keeping the session id requires".into());
    assert_eq!(coded.code, "session_id_kept");
    assert_eq!(coded.message, "keeping the session id requires");
    let uncoded = mover_refusal("unknown preset `x`".into());
    assert_eq!(uncoded.code, MOVE_FAILED);
    assert_eq!(uncoded.message, "unknown preset `x`");
    // A word before a colon is a code only if the mover emits it.
    let wordy = mover_refusal("database_locked: the store is busy".into());
    assert_eq!(wordy.code, MOVE_FAILED);
    assert_eq!(wordy.message, "database_locked: the store is busy");
    let gated = mover_refusal("session_moving: cut abc: held".into());
    assert_eq!(gated.code, "session_moving");
}

/// The folder of recorded samples prefrontal decodes before it ships.
const SAMPLES: &str = "mc-harness-switch-samples-v1";

/// Every request, answer and refusal of the service, recorded from the real
/// code into `testdata/mc-harness-switch-samples-v1/`. With
/// `MC_WRITE_HARNESS_SWITCH_SAMPLES` set the files are written; otherwise
/// they must match byte for byte, with `SHA256SUMS` over them and the
/// README.
#[tokio::test(start_paused = true)]
async fn the_recorded_samples_are_what_the_code_answers() {
    let _serial = SERIAL.lock().await;
    let mut samples: Vec<(&str, Value)> = Vec::new();
    let request = |method: &str, params: &Value| -> Value {
        serde_json::from_slice(&wire::encode(method, params)).unwrap()
    };
    let answered = |method: &str, params: &Value, answer: &Value| {
        json!({
            "request": request(method, params),
            "reply": serde_json::from_slice::<Value>(&result_bytes(answer)).unwrap(),
        })
    };
    let refused = |method: &str, params: &Value, refusal: &Refusal| json!({"request": request(method, params), "refusal": refusal});
    let running = json!({"state": "running", "retry_after_ms": RETRY_AFTER_MS});
    let fixture = Fixture::new();
    // The list page request ck-mc sends the runner, and the reply shape it reads.
    let check = forward("switch-1");
    fixture.lists.open.send_replace(false);
    let answer = fixture.call(MOVE_CHECK, &check).await.unwrap();
    assert_eq!(answer, running);
    samples.push((
        "move-check-running.json",
        answered(MOVE_CHECK, &check, &answer),
    ));
    fixture.lists.open.send_replace(true);
    let answer = settle(&fixture, MOVE_CHECK, &check).await.unwrap();
    assert_eq!(answer, ok_check());
    samples.push(("move-check-ok.json", answered(MOVE_CHECK, &check, &answer)));
    let list_page = json!({"list_id": "list-forward", "offset": 0, "limit": list::PAGE_LIMIT});
    samples.push((
        "list-page.json",
        json!({
            "request": serde_json::from_slice::<Value>(&wire::encode(list::LIST_PAGE, &list_page)).unwrap(),
            "reply": serde_json::from_slice::<Value>(
                &Runner(Arc::clone(&fixture.lists))
                    .harness_move_list_page(&source(), list_page.clone())
                    .await
                    .unwrap(),
            )
            .unwrap(),
            "refusal_when_gone": {"code": list::RUNNER_LIST_GONE, "message": "no such list"},
        }),
    ));

    let obstacles = params("switch-2", "list-refuse", REFUSE.as_bytes());
    let answer = fixture.outcome(MOVE_CHECK, &obstacles).await.unwrap();
    assert_eq!(answer["ok"], false);
    samples.push((
        "move-check-obstacles.json",
        answered(MOVE_CHECK, &obstacles, &answer),
    ));

    let run = forward("switch-1");
    fixture.lists.open.send_replace(false);
    let answer = fixture.call(MOVE_RUN, &run).await.unwrap();
    assert_eq!(answer, running);
    samples.push(("move-run-running.json", answered(MOVE_RUN, &run, &answer)));
    // A different request under the same key while the move runs. (A
    // finished move is remembered by the store alone, which refuses only a
    // request naming another list; that sample follows.)
    let mut conflict = forward("switch-1");
    conflict["list"]["messages"] = 7.into();
    let refusal = fixture.call(MOVE_RUN, &conflict).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);
    samples.push((
        "refusal-request-conflict.json",
        refused(MOVE_RUN, &conflict, &refusal),
    ));
    fixture.lists.open.send_replace(true);
    let answer = settle(&fixture, MOVE_RUN, &run).await.unwrap();
    assert_eq!(answer["state"], "done");
    samples.push(("move-run-done.json", answered(MOVE_RUN, &run, &answer)));

    // The store holds this move for another list (here: another tag floor).
    let changed = changed_list("tag_floor");
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-changed".into(), changed.clone());
    let another = params("switch-2", "list-changed", &changed);
    let refusal = fixture.outcome(MOVE_RUN, &another).await.unwrap_err();
    assert_eq!(refusal.detail, Some(json!({"cause": "another_list"})));
    samples.push((
        "refusal-another-list.json",
        refused(MOVE_RUN, &another, &refusal),
    ));

    // Refusals on a fresh pair of stores.
    let fixture = Fixture::new();
    let mut kept: Value = serde_json::from_str(FORWARD).unwrap();
    kept["session"] =
        json!({"runner": "thalamus", "harness": "opencode2", "session": "oc-synthetic"});
    let kept = serde_json::to_vec(&kept).unwrap();
    fixture.lists.lists.lock().unwrap().extend([
        ("list-bad".to_owned(), b"not a move list".to_vec()),
        ("list-kept".to_owned(), kept.clone()),
    ]);
    let mut name_kept = params("switch-3", "list-kept", &kept);
    name_kept["destination"] = name_kept["source"].clone();
    let mut mismatch = forward("switch-3");
    mismatch["list"]["sha256"] = format!("{:x}", Sha256::digest(b"another list")).into();
    let mut invalid = forward("switch-4");
    invalid["list"]["sha256"] = "ABC".into();
    for (name, method, params, code) in [
        (
            "refusal-list-gone.json",
            MOVE_CHECK,
            params("switch-3", "list-nowhere", FORWARD.as_bytes()),
            list::LIST_GONE,
        ),
        (
            "refusal-list-mismatch.json",
            MOVE_CHECK,
            mismatch,
            list::LIST_MISMATCH,
        ),
        (
            "refusal-list-unreadable.json",
            MOVE_CHECK,
            params("switch-3", "list-bad", b"not a move list"),
            list::LIST_UNREADABLE,
        ),
        (
            "refusal-list-forbidden.json",
            MOVE_CHECK,
            params("switch-3", "list-forbidden", FORWARD.as_bytes()),
            list::LIST_FORBIDDEN,
        ),
        (
            "refusal-list-name-kept.json",
            MOVE_CHECK,
            name_kept,
            list::LIST_UNREADABLE,
        ),
        (
            "refusal-not-checked.json",
            MOVE_RUN,
            forward("switch-3"),
            NOT_CHECKED,
        ),
        (
            "refusal-invalid-params.json",
            MOVE_CHECK,
            invalid,
            wire::codes::INVALID_PARAMS,
        ),
        (
            "refusal-unknown-method.json",
            "move.abort",
            forward("switch-3"),
            wire::codes::UNKNOWN_METHOD,
        ),
    ] {
        let refusal = fixture.outcome(method, &params).await.unwrap_err();
        assert_eq!(refusal.code, code, "{name}");
        samples.push((name, refused(method, &params, &refusal)));
    }

    // Another move holds the chats.
    let hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".into(), "oc-synthetic".into())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let held = forward("switch-5");
    let refusal = settle(&fixture, MOVE_CHECK, &held).await.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD);
    samples.push((
        "refusal-chat-held.json",
        refused(MOVE_CHECK, &held, &refusal),
    ));
    let busy = crate::agent_data::source::switch_refusal(
        fixture.gate(),
        &cortexkit_role_agent_data::refs::Ref::new("broca-session", "brs_example"),
        &source(),
    )
    .unwrap_err();
    samples.push((
        "agent-data-busy-chat-held.json",
        json!({
            "note": "what an agent-data freeze or install of a held chat is refused with",
            "refusal": {"code": busy.code.as_str(), "message": busy.message, "detail": busy.detail},
        }),
    ));
    drop(hold);

    let busy = crate::agent_data::receiver::held_by_mover(
        &cortexkit_role_agent_data::refs::Ref::new("broca-session", "brs_example"),
    );
    samples.push((
        "agent-data-busy-unfinished-local-move.json",
        json!({
            "note": "what an agent-data install is refused with while a durable local move holds the chat",
            "refusal": {"code": busy.code.as_str(), "message": busy.message, "detail": busy.detail},
        }),
    ));

    // The switch's in-memory gate does not know this install claim. The
    // mover must still refuse in the transaction that would put up its fences.
    let durable = Fixture::new();
    let durable_params = forward("switch-install-claim");
    assert_eq!(
        settle(&durable, MOVE_CHECK, &durable_params).await,
        Ok(ok_check())
    );
    let conn = Connection::open(durable.path("context.db")).unwrap();
    let cut = "d4e5f60718293a4b5c6d7e8f901123456";
    crate::retire::rows::name_plan(
        &conn,
        &["cc-synthetic".to_owned()],
        &crate::agent_data::install::key(cut, "claude-code", "cc-synthetic"),
    )
    .unwrap();
    let before = durable.dump();
    let refusal = durable
        .outcome(MOVE_RUN, &durable_params)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(durable.dump(), before);
    samples.push((
        "refusal-chat-held-durable-install.json",
        refused(MOVE_RUN, &durable_params, &refusal),
    ));

    // The mover refuses before any write: the destination already has state.
    let target = forward("switch-6");
    assert_eq!(settle(&fixture, MOVE_CHECK, &target).await, Ok(ok_check()));
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    let refusal = fixture.outcome(MOVE_RUN, &target).await.unwrap_err();
    assert_eq!(refusal.code, "target_exists");
    samples.push((
        "refusal-mover-target-exists.json",
        refused(MOVE_RUN, &target, &refusal),
    ));

    // The mover stops after its first write.
    let fixture = Fixture::new();
    let incomplete = forward("switch-7");
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &incomplete).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("runner/state_save")
    }));
    let refusal = fixture.outcome(MOVE_RUN, &incomplete).await.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE);
    samples.push((
        "refusal-move-incomplete.json",
        refused(MOVE_RUN, &incomplete, &refusal),
    ));

    // No chat of that name here.
    let fixture = Fixture::with_summary(false);
    let unknown = forward("switch-8");
    let refusal = fixture.outcome(MOVE_CHECK, &unknown).await.unwrap_err();
    assert_eq!(refusal.code, SESSION_UNKNOWN);
    samples.push((
        "refusal-session-unknown.json",
        refused(MOVE_CHECK, &unknown, &refusal),
    ));

    // Two operations already run here.
    let fixture = Fixture::new();
    let other = |name: &str| {
        let mut request = forward(name);
        request["source"]["session"] = format!("oc-{name}").into();
        request["destination"]["session"] = format!("cc-{name}").into();
        request
    };
    fixture.lists.open.send_replace(false);
    let mut blocked = Vec::new();
    for name in ["switch-9a", "switch-9b"] {
        let (answer, work) = call_with_work(&fixture.module, MOVE_CHECK, &other(name)).await;
        assert_eq!(answer.unwrap(), running);
        blocked.push(work.unwrap());
    }
    let busy_request = other("switch-9c");
    let refusal = fixture.call(MOVE_CHECK, &busy_request).await.unwrap_err();
    assert_eq!(refusal.code, BUSY);
    samples.push((
        "refusal-busy.json",
        refused(MOVE_CHECK, &busy_request, &refusal),
    ));
    fixture.lists.open.send_replace(true);
    for work in blocked {
        let _ = work_answer(work).await;
    }

    samples.push((
        "refusal-caller-forbidden.json",
        json!({
            "note": "the bind refusal for any caller but reserved:prefrontal",
            "refusal": caller_forbidden(),
        }),
    ));

    // A job of the chats does not finish within the 30 seconds.
    let fixture = Fixture::new();
    let slow = forward("switch-10");
    assert_eq!(settle(&fixture, MOVE_CHECK, &slow).await, Ok(ok_check()));
    let (reached, release) = fixture.module.stop_worker_save(&destination());
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    reached.await.unwrap();
    let refusal = fixture.outcome(MOVE_RUN, &slow).await.unwrap_err();
    assert_eq!(refusal.detail, Some(json!({"cause": "session_busy"})));
    samples.push((
        "refusal-chat-held-session-busy.json",
        refused(MOVE_RUN, &slow, &refusal),
    ));
    release.send(()).unwrap();

    // A refused move's record could not be taken back.
    let fixture = Fixture::new();
    let cleanup = forward("switch-13");
    assert_eq!(settle(&fixture, MOVE_CHECK, &cleanup).await, Ok(ok_check()));
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    FAIL_TAKE_BACK.store(1, std::sync::atomic::Ordering::SeqCst);
    let refusal = fixture.outcome(MOVE_RUN, &cleanup).await.unwrap_err();
    FAIL_TAKE_BACK.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "cleanup_failed", "rerun": true}))
    );
    samples.push((
        "refusal-chat-held-cleanup-failed.json",
        refused(MOVE_RUN, &cleanup, &refusal),
    ));

    // The records of a move could not be read; a later operation could not
    // read them either.
    let fixture = Fixture::new();
    let unread = forward("switch-11");
    assert_eq!(settle(&fixture, MOVE_CHECK, &unread).await, Ok(ok_check()));
    FAIL_RECORD_READ.store(true, std::sync::atomic::Ordering::SeqCst);
    let first = fixture.outcome(MOVE_RUN, &unread).await.unwrap_err();
    let again = forward("switch-12");
    let refusal = fixture.outcome(MOVE_CHECK, &again).await.unwrap_err();
    FAIL_RECORD_READ.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(first.code, MOVE_INCOMPLETE);
    samples.push((
        "refusal-move-incomplete-records-unread.json",
        refused(MOVE_RUN, &unread, &first),
    ));
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "move_records_unread", "rerun": true}))
    );
    samples.push((
        "refusal-chat-held-records-unread.json",
        refused(MOVE_CHECK, &again, &refusal),
    ));
    // A repeat after the new chat ran: the saved reply went with the new
    // chat's first save, so the move answers where the chat went.
    assert_eq!(
        settle(&fixture, MOVE_RUN, &unread).await.unwrap()["state"],
        "done"
    );
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    let mut fixture = fixture;
    fixture.restart();
    let refusal = fixture.outcome(MOVE_RUN, &unread).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved");
    samples.push((
        "refusal-session-already-moved.json",
        refused(MOVE_RUN, &unread, &refusal),
    ));

    // A move the operator's command started (and one it finished).
    let fixture = Fixture::new();
    let outside = forward("switch-13");
    assert_eq!(settle(&fixture, MOVE_CHECK, &outside).await, Ok(ok_check()));
    let moved_by_hand: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    crate::move_in::tests::crash_after_phase("runner/state_save");
    let _ = crate::move_in::move_in(
        crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        &moved_by_hand,
    )
    .unwrap_err();
    let refusal = fixture.outcome(MOVE_RUN, &outside).await.unwrap_err();
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "started_outside_service"}))
    );
    samples.push((
        "refusal-chat-held-started-outside.json",
        refused(MOVE_RUN, &outside, &refusal),
    ));

    // The task stopped before the mover wrote anything.
    let fixture = Fixture::new();
    let stopped_run = forward("switch-14");
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &stopped_run).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| panic!("sample: stopped")));
    let refusal = fixture.outcome(MOVE_RUN, &stopped_run).await.unwrap_err();
    assert_eq!(refusal.code, "internal");
    samples.push((
        "refusal-internal.json",
        refused(MOVE_RUN, &stopped_run, &refusal),
    ));

    // The runner refuses the page: the list is served by the other runner,
    // or the runner holds no move lists.
    let fixture = Fixture::new();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-enveloped".into(), FORWARD.as_bytes().to_vec());
    for (name, list_id) in [
        (
            "refusal-list-served-by-destination.json",
            "list-served-by-destination",
        ),
        ("refusal-list-unknown-method.json", "list-unknown-method"),
        ("refusal-list-envelope.json", "list-enveloped"),
    ] {
        let params = params("switch-15", list_id, FORWARD.as_bytes());
        let refusal = fixture.outcome(MOVE_CHECK, &params).await.unwrap_err();
        assert_eq!(refusal.code, list::LIST_UNREADABLE, "{name}");
        samples.push((name, refused(MOVE_CHECK, &params, &refusal)));
    }

    // A chat released to another computer by an agent-data cut: the
    // gate's own word for it, before anything is held or read.
    let fixture = Fixture::new();
    fixture
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("thalamus", "opencode2", "oc-synthetic")
                .released = Some(crate::agent_data::journal::Released {
                cut: "cut-1".into(),
                holder: "author".into(),
                holder_box: Some("box-2".into()),
                archive: None,
            });
        })
        .unwrap();
    let released = forward("switch-16");
    let refusal = fixture.call(MOVE_CHECK, &released).await.unwrap_err();
    assert_eq!(refusal.code, crate::agent_data::SESSION_MOVED);
    samples.push((
        "refusal-session-moved.json",
        refused(MOVE_CHECK, &released, &refusal),
    ));

    // The build server's checkout may sit under another path than the one
    // the crate was compiled at; a writer can name the folder to write.
    let root = std::env::var_os("MC_HARNESS_SWITCH_SAMPLES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata")
                .join(SAMPLES)
        });
    let write = std::env::var_os("MC_WRITE_HARNESS_SWITCH_SAMPLES").is_some();
    if write {
        std::fs::create_dir_all(&root).unwrap();
    }
    let mut names = vec!["README.md"];
    for (name, value) in &samples {
        let body = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
        let path = root.join(name);
        if write {
            std::fs::write(&path, &body).unwrap();
        } else {
            assert_eq!(
                std::fs::read_to_string(&path).unwrap_or_default(),
                body,
                "{name} differs from what the code answers; write the samples again"
            );
        }
        names.push(*name);
    }
    names.sort_unstable();
    let sums: String = names
        .iter()
        .map(|name| {
            format!(
                "{:x}  {name}\n",
                Sha256::digest(std::fs::read(root.join(name)).unwrap())
            )
        })
        .collect();
    let path = root.join("SHA256SUMS");
    if write {
        std::fs::write(&path, &sums).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), sums);
    // No stale file is left in the folder.
    let mut present: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "SHA256SUMS")
        .collect();
    present.sort_unstable();
    assert_eq!(present, names);
}

// ---- Moves inside the serving process: workers, panics, the store record, reservations, bounds ----

fn route(session: SessionRef) -> crate::route::Route {
    crate::route::Route {
        session,
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    }
}

pub(super) fn running() -> Value {
    json!({"state": "running", "retry_after_ms": RETRY_AFTER_MS})
}

fn pending(method: &str, answer: &Outcome) -> bool {
    if method == WRAPUP_START {
        matches!(answer, Err(refusal) if refusal.code == wrapup::NOT_READY
            && refusal.detail == Some(json!({"retry": true})))
    } else {
        answer
            .as_ref()
            .is_ok_and(|value| value["state"] == "running")
    }
}

/// Await the worker's own answer for wrap-up: the service can return the
/// same retryable refusal both while work is pending and after it fails.
/// For moves, retry as a client would to exercise the eventual reply.
pub(super) async fn settle_module<C>(module: &Module<C>, method: &str, params: &Value) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    if method == WRAPUP_START {
        return outcome_module(module, method, params).await;
    }
    let request = wire::encode(method, params);
    for _ in 0..1000 {
        let answer = handle(module, &request).await;
        if !pending(method, &answer) {
            return answer;
        }
        tokio::task::yield_now().await;
    }
    panic!("{method} did not finish in 1000 asks: {params}");
}

async fn settle(fixture: &Fixture, method: &str, params: &Value) -> Outcome {
    fixture.settle(method, params).await
}

type WorkAnswer = watch::Receiver<Option<Outcome>>;
tokio::task_local! {
    static CALL_WORK: std::cell::RefCell<Option<WorkAnswer>>;
}

pub(super) fn capture_outcome(work: &WorkAnswer) {
    let _ = CALL_WORK.try_with(|slot| slot.replace(Some(work.clone())));
}

async fn call_with_work<C>(
    module: &Module<C>,
    method: &str,
    params: &Value,
) -> (Outcome, Option<WorkAnswer>)
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    CALL_WORK
        .scope(Default::default(), async {
            let answer = handle(module, &wire::encode(method, params)).await;
            (answer, CALL_WORK.with(std::cell::RefCell::take))
        })
        .await
}

async fn work_answer(mut work: WorkAnswer) -> Outcome {
    match work.wait_for(Option::is_some).await {
        Ok(answer) => answer.clone().expect("waited for an outcome"),
        Err(_) => Err(Refusal::new(
            "internal",
            "The work stopped without an answer; send the same request again.",
            None,
        )),
    }
}

/// Await the answer to exactly one call, keeping its receiver even if the
/// service forgets the work before handing out the answer. A second request
/// could rerun a refused check or hide a fault injected into the first run.
async fn outcome_module<C>(module: &Module<C>, method: &str, params: &Value) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let (answer, work) = call_with_work(module, method, params).await;
    match work {
        Some(work) if pending(method, &answer) => work_answer(work).await,
        _ => answer,
    }
}

/// Regression test: a worker save that comes after the
/// mover saved the new chat's state must not erase the move's saved reply.
/// The save goes through the store that serves chats, as a worker's does.
#[tokio::test]
async fn review_1204_a_destination_save_cannot_erase_the_move_receipt() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let serving = fixture.module.serving_store().unwrap();
    let late_save = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&late_save);
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(move || {
        crate::move_in::tests::interleave_after(
            "runner/state_save",
            Box::new(move || {
                let result = serving.save(&destination(), &crate::store::Durable::default());
                *seen.lock().unwrap() = Some(result);
            }),
        );
    }));
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done");
    let refused = late_save.lock().unwrap().take().unwrap();
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.starts_with(crate::store::SAVE_FENCED)),
        "{refused:?}"
    );
    let expected = result_bytes(&moved);
    fixture.restart();
    let repeated = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(result_bytes(&repeated), expected);
}

/// A destination job admitted before the move is waited for: the move
/// does not start while it runs; released, the job saves, and the mover then
/// refuses the occupied destination, writing nothing.
#[tokio::test]
async fn a_move_waits_for_a_running_destination_job_and_then_refuses_the_occupied_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let (reached, release) = fixture.module.stop_worker_save(&destination());
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    reached.await.unwrap();
    let (quiescing, waiting) = tokio::sync::oneshot::channel();
    *QUIESCING.lock().unwrap() = Some(quiescing);
    let module = fixture.module.clone();
    let run = tokio::spawn(async move { outcome_module(&module, MOVE_RUN, &forward("s1")).await });
    waiting.await.unwrap();
    tokio::task::yield_now().await;
    assert!(!run.is_finished(), "the move did not wait for the job");
    let context_before = dump(&fixture.path("context.db"));
    release.send(()).unwrap();
    let refusal = run.await.unwrap().unwrap_err();
    assert_eq!(refusal.code, "target_exists", "{refusal:?}");
    assert_eq!(dump(&fixture.path("context.db")), context_before);
    let saved = crate::store::Store::open_for_move(&fixture.path("sessions.db"))
        .unwrap()
        .load(&destination())
        .unwrap();
    assert!(saved.move_reply.is_none(), "the job's own state, no move");
    assert!(!fixture.module.has_worker("claude-code", "cc-synthetic"));
}

/// An idle worker of the new chat is discarded before the mover starts;
/// after the move neither name has a worker, and after a restart the
/// identical call answers the saved reply byte for byte from the mover's
/// own saved state.
#[tokio::test]
async fn a_move_discards_an_idle_destination_worker_and_its_saved_state_is_the_movers() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // A worker of the new chat's name under another runner: its saved
    // state does not occupy the mover's destination row, and the move still
    // discards it, because a move rewrites every runner's rows of a name.
    let idle = SessionRef::new("broca", "claude-code", "cc-synthetic");
    let _ = fixture
        .module
        .tool_at(
            &route(idle),
            "ctx_reduce",
            json!({"drop": "1"}),
            false,
            std::time::Instant::now(),
        )
        .await;
    assert!(fixture.module.has_worker("claude-code", "cc-synthetic"));
    let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert!(!fixture.module.has_worker("claude-code", "cc-synthetic"));
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    fixture.restart();
    let repeated = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(result_bytes(&repeated), result_bytes(&moved));
    let saved = crate::store::Store::open_for_move(&fixture.path("sessions.db"))
        .unwrap()
        .load(&destination())
        .unwrap();
    let receipt = saved.move_reply.expect("the mover's saved reply");
    let reply: Value = serde_json::from_str(&receipt.reply).unwrap();
    assert_eq!(reply["view"], moved["view"]);
}

/// A job that does not finish within the wait refuses the move
/// `chat_held`, nothing written, and the chats are served again.
#[tokio::test(start_paused = true)]
async fn a_move_refuses_when_a_job_does_not_finish_in_time() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let (reached, release) = fixture.module.stop_worker_save(&destination());
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    reached.await.unwrap();
    let before = dump(&fixture.path("context.db"));
    let started = tokio::time::Instant::now();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert!(started.elapsed() >= QUIESCE_BUDGET);
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"cause": "session_busy"})));
    assert_eq!(dump(&fixture.path("context.db")), before);
    assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
    release.send(()).unwrap();
}

/// The store that serves chats refuses a save for a chat a move
/// holds, or one recorded as moved away, and allows it again afterwards.
#[tokio::test]
async fn a_worker_save_is_refused_while_a_move_holds_the_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let serving = fixture.module.serving_store().unwrap();
    let state = crate::store::Durable::default();
    let hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("claude-code".into(), "cc-synthetic".into())],
            SwitchKind::Check,
            &destination(),
        )
        .unwrap();
    // A check's hold lets the chat be served and saved.
    serving.save(&destination(), &state).unwrap();
    fixture.module.journal().upgrade_switch(&hold);
    let refused = serving.save(&destination(), &state).unwrap_err();
    assert!(refused.starts_with(crate::store::SAVE_FENCED), "{refused}");
    // Every runner of the name.
    let other = SessionRef::new("broca", "claude-code", "cc-synthetic");
    assert!(serving.save(&other, &state).is_err());
    drop(hold);
    serving.save(&destination(), &state).unwrap();
}

/// Regression test: a real panic after the mover's
/// first committed write keeps both names closed, and the caller is told to
/// repeat, not `internal`; the panic's text is not in the answer.
#[tokio::test]
async fn review_1204_a_panic_after_a_write_keeps_both_names_gated() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::interleave_after(
            "runner/state_save",
            Box::new(|| panic!("review panic after a committed move write")),
        );
    }));
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"rerun": true})));
    assert!(!refusal.message.contains("review panic"), "{refusal:?}");
    let observed = [source(), destination()].map(|chat| fixture.gate().check(&chat));
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    for (chat, answer) in [source(), destination()].into_iter().zip(observed) {
        assert_eq!(
            answer.unwrap_err().code,
            crate::agent_data::SESSION_MOVING,
            "{chat:?} became servable after the panicking mover had written"
        );
    }
}

/// A panic before the mover wrote anything answers `internal` in fixed
/// words and leaves the chats free.
#[tokio::test]
async fn a_panic_before_any_write_frees_the_chats_in_fixed_words() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() =
        Some(Box::new(|| panic!("review panic without chat content")));
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "internal", "{refusal:?}");
    assert!(!refusal.message.contains("review panic"), "{refusal:?}");
    for chat in [source(), destination()] {
        assert!(fixture.gate().check(&chat).is_ok(), "{chat:?}");
        assert!(!fixture.gate().switch_held(&chat.harness, &chat.session));
    }
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
}

/// When the mover's records cannot be read after it returned, both
/// names stay closed and the caller is told to repeat; the repeat reads
/// them, finishes, and lets the chats go.
#[tokio::test]
async fn a_failed_read_of_the_move_records_keeps_both_names_closed_until_a_repeat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    FAIL_RECORD_READ.store(true, std::sync::atomic::Ordering::SeqCst);
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await;
    FAIL_RECORD_READ.store(false, std::sync::atomic::Ordering::SeqCst);
    let refusal = refusal.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"rerun": true})));
    for chat in [source(), destination()] {
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING,
            "{chat:?}"
        );
        assert!(fixture.gate().switch_held(&chat.harness, &chat.session));
    }
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    assert_eq!(
        fixture.gate().check(&source()).unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
    assert_eq!(fixture.gate().check(&destination()), Ok(()));
    assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
}

/// Regression test: an earlier run reserves the
/// chats before its first list page, so a later agent-data move is refused.
#[tokio::test(start_paused = true)]
async fn review_1204_a_running_run_reserves_chats_before_reading_the_list() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &forward("checked")).await,
        Ok(ok_check())
    );
    for (method, switch_id) in [(MOVE_CHECK, "again"), (MOVE_RUN, "checked")] {
        fixture.lists.open.send_replace(false);
        assert_eq!(
            fixture.call(method, &forward(switch_id)).await,
            Ok(running())
        );
        // A running reply need not mean the operation has reached the runner.
        fixture.lists.page_requested.notified().await;
        let second_comer = crate::agent_data::source::switch_refusal(
            fixture.gate(),
            &cortexkit_role_agent_data::refs::Ref::new("broca-session", "second"),
            &source(),
        );
        fixture.lists.open.send_replace(true);
        assert_eq!(
            settle(&fixture, method, &forward(switch_id)).await.unwrap()["state"],
            "done"
        );
        assert!(
            second_comer.is_err(),
            "a later agent-data freeze was admitted while the earlier {method} was reading its list"
        );
    }
}

/// The forward list with one field changed: the same chats and message
/// rows, so the mover's own records cannot tell the two lists apart.
fn changed_list(field: &str) -> Vec<u8> {
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    match field {
        "tag_floor" => list["tag_floor"] = 1000.into(),
        "model" => list["model"] = json!({"provider": "test", "model": "other"}),
        "now" => list["now"] = 99.into(),
        other => unreachable!("{other}"),
    }
    serde_json::to_vec(&list).unwrap()
}

/// Stop the next move right after the mover's state save, as a crash would.
fn interrupt_next_move() {
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("runner/state_save")
    }));
}

/// Regression test: after a restart, a different
/// list for the same chats is refused, not answered with the old move.
#[tokio::test]
async fn review_1204_a_finished_move_rejects_a_different_list_after_restart() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let first = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(first["tag_checkpoint"], 42);
    let changed = changed_list("tag_floor");
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-higher-tag".into(), changed.clone());
    fixture.restart();
    let before = fixture.dump();
    let refusal = fixture
        .outcome(MOVE_RUN, &params("s1", "list-higher-tag", &changed))
        .await
        .expect_err("a changed tag_floor must not replay the old tag checkpoint");
    assert_eq!(refusal.code, REQUEST_CONFLICT, "{refusal:?}");
    assert_eq!(fixture.dump(), before);
}

/// A started (interrupted) or finished move is tied to its whole list.
/// A list that differs only in its tag floor, model or time is refused with
/// nothing written, under the same and a new switch id, in the same process
/// and after a restart; the identical request still finishes or answers.
#[tokio::test]
async fn a_move_in_the_store_is_tied_to_its_whole_list() {
    let _serial = SERIAL.lock().await;
    for field in ["tag_floor", "model", "now"] {
        for interrupted in [false, true] {
            let case = format!("{field}, interrupted: {interrupted}");
            let mut fixture = Fixture::new();
            assert_eq!(
                fixture.settle(MOVE_CHECK, &forward("s1")).await,
                Ok(ok_check())
            );
            if interrupted {
                interrupt_next_move();
                let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
                assert_eq!(refusal.code, MOVE_INCOMPLETE, "{case}");
            } else {
                assert_eq!(
                    fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
                    "done",
                    "{case}"
                );
            }
            let changed = changed_list(field);
            fixture
                .lists
                .lists
                .lock()
                .unwrap()
                .insert("list-changed".into(), changed.clone());
            let before = fixture.dump();
            for restart in [false, true] {
                if restart {
                    fixture.restart();
                }
                for switch_id in ["s1", "s2"] {
                    let refusal = fixture
                        .outcome(MOVE_RUN, &params(switch_id, "list-changed", &changed))
                        .await
                        .unwrap_err();
                    assert_eq!(
                        refusal.code, REQUEST_CONFLICT,
                        "{case}, restart: {restart}, {switch_id}: {refusal:?}"
                    );
                    assert_eq!(fixture.dump(), before, "{case}");
                }
            }
            let finished = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
            assert_eq!(finished["state"], "done", "{case}");
            assert_eq!(finished["tag_checkpoint"], 42, "{case}");
        }
    }
}

/// A move the operator's command started is not this service's to
/// finish or answer.
#[tokio::test]
async fn a_move_started_outside_the_service_is_not_answered_for() {
    let _serial = SERIAL.lock().await;
    let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    for interrupted in [false, true] {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.settle(MOVE_CHECK, &forward("s1")).await,
            Ok(ok_check())
        );
        if interrupted {
            crate::move_in::tests::crash_after_phase("runner/state_save");
        }
        let direct = crate::move_in::move_in(
            crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
            &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
            &crate::pass::Settings::default().into(),
            &request,
        );
        assert_eq!(direct.is_err(), interrupted);
        let before = fixture.dump();
        let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
        if interrupted {
            assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
            assert_eq!(
                refusal.detail,
                Some(json!({"cause": "started_outside_service"}))
            );
        } else {
            assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
        }
        assert_eq!(fixture.dump(), before);
    }
}

/// A chat is known by the module's saved state for it, not by its
/// summaries.
#[tokio::test]
async fn a_chat_is_known_by_its_saved_state() {
    let _serial = SERIAL.lock().await;
    // Summaries, but no saved state.
    let fixture = Fixture::with_summary(false);
    crate::context_db::open_connection(&fixture.path("context.db"), Default::default()).unwrap().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
         VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);",
    ).unwrap();
    let refusal = fixture
        .outcome(MOVE_CHECK, &forward("s1"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, SESSION_UNKNOWN, "{refusal:?}");
    // Saved state, but no summaries: known, and the mover's obstacle says why.
    let fixture = Fixture::with_summary(false);
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&source(), &crate::store::Durable::default())
        .unwrap();
    let answer = fixture.outcome(MOVE_CHECK, &forward("s2")).await.unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
}

/// At most two operations that read a list run at once; a third
/// answers `busy` and reads nothing.
#[tokio::test(start_paused = true)]
async fn a_third_operation_at_once_is_busy() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    // Three switches of three different chats, so no hold is in the way.
    let request = |name: &str| {
        let mut request = forward(name);
        request["source"]["session"] = format!("oc-{name}").into();
        request["destination"]["session"] = format!("cc-{name}").into();
        request
    };
    fixture.lists.open.send_replace(false);
    let mut blocked = Vec::new();
    for name in ["a", "b"] {
        let (answer, work) = call_with_work(&fixture.module, MOVE_CHECK, &request(name)).await;
        assert_eq!(answer, Ok(running()));
        blocked.push(work.unwrap());
    }
    let refusal = fixture.call(MOVE_CHECK, &request("c")).await.unwrap_err();
    assert_eq!(refusal.code, BUSY, "{refusal:?}");
    assert_eq!(fixture.pages(), 0);
    fixture.lists.open.send_replace(true);
    for work in blocked {
        // The forward list names other chats: what matters is that both ran.
        assert_eq!(
            work_answer(work).await.unwrap_err().code,
            list::LIST_MISMATCH
        );
    }
    // Once they ended, a third runs and reads its list.
    let pages = fixture.pages();
    assert_eq!(
        fixture
            .outcome(MOVE_CHECK, &request("c"))
            .await
            .unwrap_err()
            .code,
        list::LIST_MISMATCH
    );
    assert!(fixture.pages() > pages);
}

/// A refusal is let go once given; finished answers are kept at most
/// eight at a time and at most ten minutes, after which a check runs again.
#[tokio::test]
async fn the_work_map_is_bounded() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let gone = params("gone", "list-nowhere", FORWARD.as_bytes());
    assert_eq!(
        fixture.outcome(MOVE_CHECK, &gone).await.unwrap_err().code,
        list::LIST_GONE
    );
    assert_eq!(fixture.module.harness_switch().remembered(), 0);
    for index in 0..10 {
        let request = forward(&format!("s{index}"));
        assert_eq!(fixture.settle(MOVE_CHECK, &request).await, Ok(ok_check()));
        assert!(fixture.module.harness_switch().remembered() <= MAX_FINISHED);
    }
    assert_eq!(fixture.module.harness_switch().remembered(), MAX_FINISHED);
    // The newest is still answered without reading the list again.
    let pages = fixture.pages();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s9")).await,
        Ok(ok_check())
    );
    assert_eq!(fixture.pages(), pages);
    // The oldest was let go: it runs again.
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s0")).await,
        Ok(ok_check())
    );
    assert_eq!(fixture.pages(), pages + 1);
    // Ten minutes later on the paused clock, nothing is kept.
    tokio::time::pause();
    tokio::time::advance(FINISHED_FOR).await;
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &forward("s9")).await,
        Ok(ok_check())
    );
    assert_eq!(fixture.pages(), pages + 2);
    assert_eq!(fixture.module.harness_switch().remembered(), 1);
}

// ---- Sticky holds, the service record's put-back, workers that start
// while a move waits, and what a repeat answers once the new chat ran ----

fn service_record(fixture: &Fixture) -> Option<String> {
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [record_key("opencode2", "oc-synthetic")],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn write_service_record(fixture: &Fixture, to: Value, list_sha256: &str) {
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                record_key("opencode2", "oc-synthetic"),
                json!({"version": 1, "to": to, "list_sha256": list_sha256}).to_string(),
            ],
        )
        .unwrap();
}

/// Leave both names held sticky: the move finishes, and the read of its
/// records afterwards fails.
async fn sticky_after_a_finished_move(fixture: &Fixture) {
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    FAIL_RECORD_READ.store(true, std::sync::atomic::Ordering::SeqCst);
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await;
    FAIL_RECORD_READ.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(refusal.unwrap_err().code, MOVE_INCOMPLETE);
    for chat in [source(), destination()] {
        assert!(fixture.gate().switch_held(&chat.harness, &chat.session));
    }
}

/// Regression test: a check that meets a sticky hold reads the mover's
/// records first. The move had finished, so afterwards the old name is
/// refused as moved and its saves are fenced; the new chat is free.
#[tokio::test]
async fn closing_1205_a_check_takes_over_a_sticky_hold_and_frees_a_moved_chat() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    sticky_after_a_finished_move(&fixture).await;
    let other = fixture.outcome(MOVE_CHECK, &forward("s2")).await;
    assert_eq!(other.unwrap()["state"], "done");
    let after = [source(), destination()].map(|chat| fixture.gate().check(&chat));
    assert_eq!(
        after[0].as_ref().unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
    assert_eq!(after[1], Ok(()));
    let old_save = fixture
        .module
        .serving_store()
        .unwrap()
        .save(&source(), &crate::store::Durable::default());
    assert!(
        old_save.is_err(),
        "a save of the moved-away name went through"
    );
    for chat in [source(), destination()] {
        assert!(!fixture.gate().switch_held(&chat.harness, &chat.session));
    }
}

/// A check that names only one of the sticky names (the old chat, toward
/// another chat) also reads the records first; the old name then stays
/// refused as moved, whatever the check itself answers. (It answers that
/// the old chat already moved, naming where: a first call's question
/// asked before the list is read.)
#[tokio::test]
async fn a_check_naming_one_sticky_name_reads_the_records_first() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    sticky_after_a_finished_move(&fixture).await;
    let mut elsewhere = forward("s3");
    elsewhere["destination"]["session"] = "cc-elsewhere".into();
    let refusal = fixture.outcome(MOVE_CHECK, &elsewhere).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(json!({"moved_to": destination_chat()}))
    );
    assert_eq!(
        fixture.gate().check(&source()).unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
    assert!(fixture
        .module
        .serving_store()
        .unwrap()
        .save(&source(), &crate::store::Durable::default())
        .is_err());
    // The sticky hold of the other name ended with the same read.
    assert!(!fixture.gate().switch_held("claude-code", "cc-synthetic"));
}

/// When the records still cannot be read, the operation is refused as held
/// with `rerun: true` and the names stay closed; a repeat that reads them
/// finishes.
#[tokio::test]
async fn a_sticky_hold_stays_when_the_second_read_fails_too() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    sticky_after_a_finished_move(&fixture).await;
    FAIL_RECORD_READ.store(true, std::sync::atomic::Ordering::SeqCst);
    let refusal = fixture.outcome(MOVE_CHECK, &forward("s2")).await;
    FAIL_RECORD_READ.store(false, std::sync::atomic::Ordering::SeqCst);
    let refusal = refusal.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "move_records_unread", "rerun": true}))
    );
    for chat in [source(), destination()] {
        assert!(fixture.gate().switch_held(&chat.harness, &chat.session));
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING
        );
    }
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    assert_eq!(
        fixture.gate().check(&source()).unwrap_err().code,
        crate::agent_data::SESSION_MOVED
    );
}

/// Regression test: a worker of the new chat's name that starts while the
/// move waits for the old chat's job is parked and discarded too.
#[tokio::test]
async fn closing_1205_a_worker_started_while_the_move_waits_outlives_the_move() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let (reached, release) = fixture.module.stop_worker_save(&source());
    let busy = fixture.module.clone();
    let _busy = tokio::spawn(async move {
        busy.tool_at(
            &route(source()),
            "ctx_reduce",
            json!({"drop": "1"}),
            false,
            std::time::Instant::now(),
        )
        .await
        .is_ok()
    });
    reached.await.unwrap();
    let (quiescing, waiting) = tokio::sync::oneshot::channel();
    *QUIESCING.lock().unwrap() = Some(quiescing);
    let module = fixture.module.clone();
    let run = tokio::spawn(async move { outcome_module(&module, MOVE_RUN, &forward("s1")).await });
    waiting.await.unwrap();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(!run.is_finished());
    let other = SessionRef::new("broca", "claude-code", "cc-synthetic");
    let _ = fixture
        .module
        .tool_at(
            &route(other),
            "ctx_reduce",
            json!({"drop": "1"}),
            false,
            std::time::Instant::now(),
        )
        .await;
    assert!(fixture.module.has_worker("claude-code", "cc-synthetic"));
    release.send(()).unwrap();
    assert_eq!(run.await.unwrap().unwrap()["state"], "done");
    assert!(
        !fixture.module.has_worker("claude-code", "cc-synthetic"),
        "a worker of the new chat's name started during the wait outlived the move"
    );
}

/// Workers of the chats that keep starting while the move waits keep it
/// from taking the run hold; when the budget ends first the move is refused
/// `chat_held` with cause `session_busy`, and the mover wrote nothing.
#[tokio::test(start_paused = true)]
async fn a_move_refuses_when_workers_keep_starting_until_the_budget_ends() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let module = fixture.module.clone();
    // One worker of the new chat's name before the move, so the move has
    // one to park; each round then sees another start.
    module
        .setup(
            route(SessionRef::new("runner-0", "claude-code", "cc-synthetic")),
            setup_request(),
        )
        .unwrap();
    let mut started = 0u32;
    *crate::module::WHILE_QUIESCING.lock().unwrap() = Some(Box::new(move || {
        started += 1;
        let newcomer = SessionRef::new(format!("runner-{started}"), "claude-code", "cc-synthetic");
        module.setup(route(newcomer), setup_request()).unwrap();
        Some(std::time::Duration::from_secs(1))
    }));
    let before = dump(&fixture.path("context.db"));
    let started_at = tokio::time::Instant::now();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await;
    *crate::module::WHILE_QUIESCING.lock().unwrap() = None;
    let refusal = refusal.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"cause": "session_busy"})));
    assert!(started_at.elapsed() >= QUIESCE_BUDGET);
    assert_eq!(dump(&fixture.path("context.db")), before);
    for chat in [source(), destination()] {
        assert!(!fixture.gate().switch_held(&chat.harness, &chat.session));
        assert_eq!(fixture.gate().check(&chat), Ok(()));
    }
}

/// The worker's own stop: a worker whose end-of-job save is fenced (a move
/// took its chat while the job ran) ends itself and leaves no slot.
#[tokio::test]
async fn a_worker_whose_save_is_fenced_stops_and_leaves_no_slot() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let (reached, release) = fixture.module.stop_worker_save(&source());
    let busy = fixture.module.clone();
    let job = tokio::spawn(async move {
        busy.tool_at(
            &route(source()),
            "ctx_reduce",
            json!({"drop": "1"}),
            false,
            std::time::Instant::now(),
        )
        .await
        .is_ok()
    });
    reached.await.unwrap();
    let hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".into(), "oc-synthetic".into())],
            SwitchKind::Check,
            &destination(),
        )
        .unwrap();
    fixture.module.journal().upgrade_switch(&hold);
    release.send(()).unwrap();
    let _ = job.await;
    for _ in 0..100 {
        if !fixture.module.has_worker("opencode2", "oc-synthetic") {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    drop(hold);
}

/// Regression test: a panic before the mover's first write puts the
/// service's record back, so a move the operator's command then makes with
/// the same list is not answered as this service's.
#[tokio::test]
async fn closing_1205_a_move_the_operator_made_is_answered_after_a_pre_write_panic() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(service_record(&fixture), None);
    *BEFORE_STORE_WORK.lock().unwrap() =
        Some(Box::new(|| panic!("closing probe panic before any write")));
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "internal", "{refusal:?}");
    assert_eq!(
        service_record(&fixture),
        None,
        "a pre-write panic left the service record behind"
    );
    let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    crate::move_in::move_in(
        crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        &request,
    )
    .unwrap();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s2")).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(
            json!({"moved_to": {"runner": "thalamus-harness", "harness": "claude-code", "session": "cc-synthetic"}})
        )
    );
}

/// A service record with no mover record is a stale claim: one naming
/// another chat, or one naming this very move, is replaced and the move
/// runs.
#[tokio::test]
async fn a_stale_service_record_does_not_refuse_the_real_move() {
    let _serial = SERIAL.lock().await;
    for stale in [
        json!({"harness": "claude-code", "session": "cc-elsewhere", "runner": "thalamus-harness"}),
        serde_json::to_value(destination_chat()).unwrap(),
    ] {
        let fixture = Fixture::new();
        let sha = forward("s1")["list"]["sha256"].as_str().unwrap().to_owned();
        let other = format!("{:x}", Sha256::digest(b"another list"));
        let list = if stale["session"] == "cc-elsewhere" {
            other
        } else {
            sha.clone()
        };
        write_service_record(&fixture, stale.clone(), &list);
        assert_eq!(
            fixture.settle(MOVE_CHECK, &forward("s1")).await,
            Ok(ok_check())
        );
        let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
        assert_eq!(moved["state"], "done", "{stale}: {moved}");
        let record: Value = serde_json::from_str(&service_record(&fixture).unwrap()).unwrap();
        assert_eq!(
            record["to"],
            serde_json::to_value(destination_chat()).unwrap()
        );
        assert_eq!(record["list_sha256"], sha.as_str());
    }
}

/// The one accepted limit of the service record: the process died between
/// writing the record and the mover's first write, the operator then moved
/// the chat by hand with the byte-identical list, and the caller repeats.
/// The service answers that move as done. The answer is true (the same
/// list was moved, and the saved reply is the mover's own); closing this
/// would need the mover to write the service's record itself.
#[tokio::test]
async fn limit_a_hand_move_of_the_same_list_after_a_crash_is_answered_as_done() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    let sha = forward("s1")["list"]["sha256"].as_str().unwrap().to_owned();
    write_service_record(
        &fixture,
        serde_json::to_value(destination_chat()).unwrap(),
        &sha,
    );
    let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    let by_hand = crate::move_in::move_in(
        crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        &request,
    )
    .unwrap();
    fixture.restart();
    let answer = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(answer["state"], "done");
    assert_eq!(answer["view"], serde_json::to_value(&by_hand.view).unwrap());
}

/// A repeat of a finished move after the new chat ran: the saved reply was
/// dropped with the new chat's first save (its view is stale by then), so
/// the identical call answers `session_already_moved`, naming the chat the
/// old one moved to.
#[tokio::test]
async fn a_repeat_after_the_new_chat_ran_names_where_the_chat_moved() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    fixture.restart();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(
            json!({"moved_to": {"runner": "thalamus-harness", "harness": "claude-code", "session": "cc-synthetic"}})
        )
    );
}

/// The request's new chat, as the service names chats.
fn destination_chat() -> Chat {
    serde_json::from_value(forward("x")["destination"].clone()).unwrap()
}

/// A stale service record naming another chat, beside a move the
/// operator's command finished to this request's destination: the record
/// guards nothing (no move to the chat it names), so the store's move is
/// one made outside the service, not a move of another list.
#[tokio::test]
async fn a_stale_record_beside_a_hand_move_is_not_this_services() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_service_record(
        &fixture,
        json!({"harness": "claude-code", "session": "cc-elsewhere", "runner": "thalamus-harness"}),
        &format!("{:x}", Sha256::digest(b"another list")),
    );
    let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
    crate::move_in::move_in(
        crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        &request,
    )
    .unwrap();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
}

/// The durable move reply is dropped when the destination first saves because
/// its initial view is then stale. The in-memory remembered answer must have
/// the same lifetime; a restart must not be what makes this rule effective.
#[tokio::test]
async fn independent_move_reply_expires_when_destination_runs_without_restart() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    fixture
        .module
        .setup(route(destination()), setup_request())
        .unwrap();
    fixture.module.idle(&destination()).await.unwrap();
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, "session_already_moved", "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(json!({"moved_to": destination_chat()}))
    );
}
