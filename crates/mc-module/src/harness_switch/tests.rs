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
use rusqlite::{Connection, OpenFlags};

use super::*;
use crate::client::{Child, ClientError};

#[path = "broca_tests.rs"]
mod broca_tests;
#[path = "thalamus_tests.rs"]
mod thalamus_tests;

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
/// The same chats, with a message the store does not know: the mover
/// refuses it before any write (`ordinal_mismatch`).
const REFUSE: &str = include_str!("../../testdata/harness-change-move/refuse.json");

/// One test at a time: the store work's hook is process-wide, and a test
/// that blocks the work must not catch another test's.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The runner both chats live on, as far as the list is concerned: it
/// serves the lists it holds in one page each, and holds every page request
/// while `open` is false.
struct Lists {
    lists: Mutex<HashMap<String, Vec<u8>>>,
    pages: AtomicUsize,
    open: watch::Sender<bool>,
}

impl Default for Lists {
    fn default() -> Self {
        Self {
            lists: Mutex::default(),
            pages: AtomicUsize::new(0),
            open: watch::channel(true).0,
        }
    }
}

struct Runner(Arc<Lists>);

impl RunnerClient for Runner {
    async fn harness_move_list_page(
        &self,
        _: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let mut open = self.0.open.subscribe();
        let _ = open.wait_for(|open| *open).await;
        self.0.pages.fetch_add(1, Ordering::SeqCst);
        let id = request["list_id"].as_str().unwrap();
        let Some(list) = self.0.lists.lock().unwrap().get(id).cloned() else {
            return Err(ClientError::refused(list::RUNNER_LIST_GONE, "no such list"));
        };
        let offset = request["offset"].as_u64().unwrap() as usize;
        Ok(serde_json::to_vec(&json!({
            "list_id": id,
            "offset": offset,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&list[offset..]),
            "next_offset": null,
        }))
        .unwrap())
    }

    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!("no chat is served in these tests")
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
        unreachable!()
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }
}

impl Router for Runner {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!()
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!()
    }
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
            Connection::open(dir.path().join("context.db")).unwrap().execute_batch(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
                 VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);",
            ).unwrap();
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
    json!({"state": "done", "ok": true, "messages": 6, "summaries": 1})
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
        fixture.call(MOVE_CHECK, &forward("s1")).await,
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
        .call(MOVE_CHECK, &params("s1", "list-refuse", REFUSE.as_bytes()))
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
    let refusal = fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap_err();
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
        let refusal = fixture.call(MOVE_CHECK, &request).await.unwrap_err();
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
    let first = fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap();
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
        fixture.call(MOVE_CHECK, &forward("s2")).await.unwrap(),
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
        fixture.call(MOVE_CHECK, &request).await.unwrap_err().code,
        list::LIST_GONE
    );
    // The identical request runs again.
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-later".into(), FORWARD.as_bytes().to_vec());
    assert_eq!(fixture.call(MOVE_CHECK, &request).await, Ok(ok_check()));
    // After a refusal, a different request under the same switch id runs
    // too: nothing was remembered to conflict with.
    let gone = params("s2", "list-nowhere", FORWARD.as_bytes());
    assert_eq!(
        fixture.call(MOVE_CHECK, &gone).await.unwrap_err().code,
        list::LIST_GONE
    );
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s2")).await,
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
        fixture.call(MOVE_CHECK, &refuse).await.unwrap()["ok"],
        false
    );
    let refusal = fixture.call(MOVE_RUN, &refuse).await.unwrap_err();
    assert_eq!(refusal.code, NOT_CHECKED);
    // Checked under another switch id.
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s3")).await,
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
        fixture.call(MOVE_CHECK, &forward("s3")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.call(MOVE_RUN, &forward("s3")).await.unwrap()["state"],
        "done"
    );
}

#[tokio::test]
async fn a_run_moves_and_a_repeat_answers_the_same_bytes_writing_nothing() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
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
    assert_eq!(fixture.pages(), pages, "the repeat read nothing");
    assert_eq!(fixture.dump(), before);
    let mut other = forward("s1");
    other["list"]["messages"] = 7.into();
    assert_eq!(
        fixture.call(MOVE_RUN, &other).await.unwrap_err().code,
        REQUEST_CONFLICT
    );

    // After a restart the store's records answer: the identical request
    // gets the saved reply, byte for byte, and writes nothing.
    fixture.restart();
    let restarted = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
    assert_eq!(result_bytes(&restarted), bytes);
    assert_eq!(fixture.dump(), before);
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
        assert_eq!(started.elapsed(), WAIT);
        assert_eq!(
            fixture.call(method, &forward(switch_id)).await,
            Ok(running.clone())
        );
        fixture.lists.open.send_replace(true);
        let answer = loop {
            let answer = fixture.call(method, &forward(switch_id)).await.unwrap();
            if answer != running {
                break answer;
            }
        };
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
            fixture.call(MOVE_CHECK, &forward(switch_id)).await,
            Ok(ok_check())
        );
    }
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let first =
        tokio::spawn(
            async move { handle(&module, &wire::encode(MOVE_RUN, &forward("first"))).await },
        );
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
        fixture.call(MOVE_CHECK, &forward("checked")).await,
        Ok(ok_check())
    );
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let first =
        tokio::spawn(
            async move { handle(&module, &wire::encode(MOVE_CHECK, &forward("first"))).await },
        );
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
        fixture.call(MOVE_RUN, &forward("checked")).await.unwrap()["state"],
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
            fixture.call(MOVE_CHECK, &forward("checked")).await,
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
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    *BEFORE_STORE_WORK.lock().unwrap() = Some(Box::new(|| {
        crate::move_in::tests::crash_after_phase("runner/state_save")
    }));
    let refusal = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"rerun": true})));
    for chat in [source(), destination()] {
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING,
            "{chat:?}"
        );
    }
    let moved = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap();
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
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    let before = fixture.dump();
    let refusal = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap_err();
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
        fixture.call(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let journal = crate::agent_data::journal::path(&fixture.path("context.db"));
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, "not a readable journal").unwrap();
    let before = fixture.dump();
    let refusal = fixture.call(MOVE_RUN, &forward("s1")).await.unwrap_err();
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
    // Ask until the work's answer comes: on the paused clock, the five
    // seconds can pass while the store work runs on its own thread.
    async fn settle(fixture: &Fixture, method: &str, params: &Value) -> Result<Value, Refusal> {
        loop {
            let answer = fixture.call(method, params).await;
            if answer
                .as_ref()
                .is_ok_and(|answer| answer["state"] == "running")
            {
                continue;
            }
            return answer;
        }
    }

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
    let answer = settle(&fixture, MOVE_CHECK, &obstacles).await.unwrap();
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
    fixture.lists.open.send_replace(true);
    let answer = settle(&fixture, MOVE_RUN, &run).await.unwrap();
    assert_eq!(answer["state"], "done");
    samples.push(("move-run-done.json", answered(MOVE_RUN, &run, &answer)));

    let mut conflict = forward("switch-1");
    conflict["list"]["messages"] = 7.into();
    let refusal = fixture.call(MOVE_RUN, &conflict).await.unwrap_err();
    assert_eq!(refusal.code, REQUEST_CONFLICT);
    samples.push((
        "refusal-request-conflict.json",
        refused(MOVE_RUN, &conflict, &refusal),
    ));

    // Refusals on a fresh pair of stores.
    let fixture = Fixture::new();
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert("list-bad".into(), b"not a move list".to_vec());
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
        let refusal = settle(&fixture, method, &params).await.unwrap_err();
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

    // The mover refuses before any write: the destination already has state.
    let target = forward("switch-6");
    assert_eq!(settle(&fixture, MOVE_CHECK, &target).await, Ok(ok_check()));
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    let refusal = settle(&fixture, MOVE_RUN, &target).await.unwrap_err();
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
    let refusal = settle(&fixture, MOVE_RUN, &incomplete).await.unwrap_err();
    assert_eq!(refusal.code, MOVE_INCOMPLETE);
    samples.push((
        "refusal-move-incomplete.json",
        refused(MOVE_RUN, &incomplete, &refusal),
    ));

    // No chat of that name here.
    let fixture = Fixture::with_summary(false);
    let unknown = forward("switch-8");
    let refusal = settle(&fixture, MOVE_CHECK, &unknown).await.unwrap_err();
    assert_eq!(refusal.code, SESSION_UNKNOWN);
    samples.push((
        "refusal-session-unknown.json",
        refused(MOVE_CHECK, &unknown, &refusal),
    ));

    samples.push((
        "refusal-caller-forbidden.json",
        json!({
            "note": "the bind refusal for any caller but reserved:prefrontal",
            "refusal": caller_forbidden(),
        }),
    ));

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(SAMPLES);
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
