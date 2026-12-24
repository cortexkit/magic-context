use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use base64::Engine as _;
use cortexkit_bus_trait::Register;
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};

use super::*;
use crate::bus::tests::TestBus;
use crate::client::{Child, ClientError};
use crate::memory_profile::pack_fixtures::{desk, legal, Built};
use crate::module::Module;
use crate::pass::Settings;
use crate::routing::Router;

const SERVED: &str =
    include_str!("../../testdata/entorhinal-catalog/catalog-install-target-v1/served.json");
const STATUS: &str =
    include_str!("../../testdata/entorhinal-catalog/catalog-install-target-v1/status.json");
const README: &str =
    include_str!("../../testdata/entorhinal-catalog/catalog-install-target-v1/README.md");
const CHECKSUMS: &str =
    include_str!("../../testdata/entorhinal-catalog/catalog-install-target-v1/SHA256SUMS");
const ID: &str = "generation:install:test";
const READ_BYTES: &str = r#"{"method":"catalog.install_generation","params":{}}"#;
const ACK_BYTES: &str = r#"{"method":"catalog.ack_activation","params":{"generation":"generation:install:test","target":"install"}}"#;

type Reply = Result<Vec<u8>, EntorhinalRefusal>;

struct Exchange(String, Reply);

fn result(value: Value) -> Reply {
    Ok(json!({"result": value}).to_string().into_bytes())
}

fn refusal(code: &str, detail: Option<Value>) -> Reply {
    Err(EntorhinalRefusal {
        code: code.into(),
        message: code.into(),
        detail,
    })
}

fn recorded(samples: &str, name: &str) -> Exchange {
    let rows: Vec<Value> = serde_json::from_str(samples).unwrap();
    let row = rows.iter().find(|r| r["case"] == name).expect(name);
    let reply = if row["outcome"] == "error" {
        refusal(
            row["error"]["code"].as_str().unwrap(),
            row["error"].get("detail").cloned(),
        )
    } else {
        Ok(row["reply_bytes"].as_str().unwrap().as_bytes().to_vec())
    };
    Exchange(row["request_bytes"].as_str().unwrap().into(), reply)
}

fn pack_entry(pack: &Built) -> Value {
    json!({"name": pack.id().name, "version": pack.id().version, "kind": "memory-profile",
        "manifest_sha256": pack.id().manifest_sha256, "archive_sha256": pack.pack.archive_sha256, "root": true})
}

fn generation(state: &str, closure: Value) -> Value {
    json!({"target": "install", "generation_id": ID, "state": state, "closure": closure})
}

fn ready(closure: Value) -> Exchange {
    Exchange(
        READ_BYTES.into(),
        result(json!({"active": null, "ready": [generation("ready", closure)]})),
    )
}

fn active(closure: Value) -> Exchange {
    Exchange(
        READ_BYTES.into(),
        result(json!({"active": generation("active", closure), "ready": []})),
    )
}

fn empty() -> Exchange {
    Exchange(
        READ_BYTES.into(),
        result(json!({"active": null, "ready": []})),
    )
}

fn ack(state: &str, closure: Value) -> Exchange {
    Exchange(
        ACK_BYTES.into(),
        result(json!({"generation": generation(state, closure)})),
    )
}

#[derive(Clone, Default)]
struct Script(Arc<ScriptState>);

#[derive(Default)]
struct ScriptState {
    exchanges: Mutex<VecDeque<Exchange>>,
    packs: Mutex<BTreeMap<String, Built>>,
    member_reads: AtomicUsize,
    completed: AtomicUsize,
    progress: Notify,
}

impl Script {
    fn new(exchanges: impl IntoIterator<Item = Exchange>) -> Self {
        let script = Self::default();
        script.0.exchanges.lock().unwrap().extend(exchanges);
        script
    }

    fn serve(&self, pack: Built) {
        self.0
            .packs
            .lock()
            .unwrap()
            .insert(pack.pack.archive_sha256.clone(), pack);
    }

    async fn wait_for_calls(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.0.completed.load(Ordering::SeqCst) < n {
                self.0.progress.notified().await;
            }
        })
        .await
        .expect("expected catalog calls never arrived");
    }

    fn finished(&self) {
        assert!(
            self.0.exchanges.lock().unwrap().is_empty(),
            "expected catalog calls were skipped"
        );
    }

    fn member(&self, params: &Value) -> Reply {
        self.0.member_reads.fetch_add(1, Ordering::SeqCst);
        let packs = self.0.packs.lock().unwrap();
        let Some(pack) = packs.get(params["archive_sha256"].as_str().unwrap()) else {
            return refusal("manifest_not_served", None);
        };
        let file = &pack.files[params["path"].as_str().unwrap()];
        assert!(params.get("offset").is_none());
        result(
            json!({"bytes": base64::engine::general_purpose::STANDARD.encode(file), "offset": 0, "total": file.len()}),
        )
    }
}

impl RunnerClient for Script {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!("no transcript")
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!("no view")
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!("no view")
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("no send")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("no child")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("no child")
    }

    async fn catalog_call(&self, body: Vec<u8>) -> Option<Reply> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        if request["method"] == "catalog.read_member" {
            return Some(self.member(&request["params"]));
        }
        let actual = String::from_utf8(body).unwrap();
        let step = self.0.exchanges.lock().unwrap().pop_front();
        let Exchange(expected, reply) = step.unwrap_or_else(|| panic!("unexpected call: {actual}"));
        assert_eq!(actual, expected);
        self.0.completed.fetch_add(1, Ordering::SeqCst);
        self.0.progress.notify_one();
        Some(reply)
    }
}

impl Router for Script {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!("no summarizer")
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

async fn poll(script: &Script, state: &mut State, loader: &Arc<Loader>) -> bool {
    poll_recording(script, state, loader, None).await
}

async fn poll_recording(
    script: &Script,
    state: &mut State,
    loader: &Arc<Loader>,
    db: Option<&ContextDb>,
) -> bool {
    state
        .poll(
            script,
            loader,
            &Arc::new(EntorhinalPacks::new(Arc::new(script.clone()))),
            db,
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn catalog_check_rereads_active_generation_even_if_the_replacement_is_held() {
    let old = legal(|_| {});
    let new = legal(|env| env["version"] = json!("1.1.0"));
    let script = Script::new([
        active(json!([pack_entry(&old)])),
        Exchange(
            READ_BYTES.into(),
            result(json!({
                "active": generation("active", json!([pack_entry(&new)])),
                "ready": [generation("ready", json!([pack_entry(&old)]))],
                "locked": [pack_entry(&old)],
            })),
        ),
    ]);
    script.serve(old.clone());
    script.serve(new.clone());
    let module = Module::new(script.clone(), Settings::default(), None, None);
    let mut entry = pack_entry(&new);
    entry["replaces"] = pack_entry(&old);
    let params = json!({"plan_id": "test", "packages": [entry]});
    let accepted = module
        .catalog_consumer(consumer::CHECK, params.clone())
        .await
        .unwrap();
    assert_eq!(accepted["package_asks"][0]["asks"], false, "{accepted}");
    let refused = module
        .catalog_consumer(consumer::CHECK, params)
        .await
        .unwrap();
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["refusals"][0]["reason"]
        .as_str()
        .unwrap()
        .starts_with("replaces_mismatch: "));
    script.finished();
}

#[tokio::test]
async fn ready_packs_are_loaded_and_acknowledged_then_seen_active() {
    let pack = legal(|_| {});
    let pin = pack.id().clone();
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([
        ready(closure.clone()),
        ack("active", closure.clone()),
        active(closure),
    ]);
    script.serve(pack);
    let mut state = State::default();
    let loader = Arc::new(Loader::default());
    assert!(!poll(&script, &mut state, &loader).await);
    assert!(
        loader.held(&pin).is_some(),
        "the shared loader holds the pack after acknowledgement"
    );
    assert!(script.0.member_reads.load(Ordering::SeqCst) > 0);
    assert!(!poll(&script, &mut state, &loader).await);
    script.finished();
}

/// An accepted acknowledgement records the enabled task kinds of what the
/// install holds, for the settings schema of the next start. The legal pack
/// declares no tasks of its own and gets memory-base's user memory review.
#[tokio::test]
async fn an_accepted_acknowledgement_records_the_installed_task_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let recorded = || db.with_connection(|conn| super::super::task_kinds::recorded(conn));
    let pack = legal(|_| {});
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([ready(closure.clone()), ack("active", closure)]);
    script.serve(pack);
    assert_eq!(recorded(), None);
    let loader = Arc::new(Loader::default());
    assert!(!poll_recording(&script, &mut State::default(), &loader, Some(&db)).await);
    assert_eq!(
        recorded(),
        Some(BTreeSet::from(["review-user-memories".to_owned()]))
    );
    script.finished();
}

/// A refused acknowledgement leaves the record as it was.
#[tokio::test]
async fn a_refused_acknowledgement_records_no_task_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let before = BTreeSet::from(["keeper".to_owned()]);
    db.with_connection(|conn| super::super::task_kinds::record(conn, &before))
        .unwrap();
    let pack = legal(|_| {});
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([
        ready(closure),
        Exchange(ACK_BYTES.into(), refusal("activation_blocked", None)),
    ]);
    script.serve(pack);
    let loader = Arc::new(Loader::default());
    poll_recording(&script, &mut State::default(), &loader, Some(&db)).await;
    assert_eq!(
        db.with_connection(|conn| super::super::task_kinds::recorded(conn)),
        Some(before)
    );
    script.finished();
}

/// Answers restart requests from a script and counts them.
struct Service(Mutex<Vec<Result<bool, RestartSelfError>>>, AtomicUsize);

impl Service {
    fn new(answers: Vec<Result<bool, RestartSelfError>>) -> Self {
        Self(Mutex::new(answers), AtomicUsize::new(0))
    }

    fn asked(&self) -> usize {
        self.1.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Restart for Service {
    async fn restart(&self) -> Result<bool, RestartSelfError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.lock().unwrap().remove(0)
    }
}

/// The state after Entorhinal took the acknowledgement of an install of
/// `pack`, with the record before it holding `before`.
async fn after_installing(pack: Built, before: &[&str]) -> State {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let before = before.iter().map(|kind| (*kind).to_owned()).collect();
    db.with_connection(|conn| super::super::task_kinds::record(conn, &before))
        .unwrap();
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([ready(closure.clone()), ack("active", closure)]);
    script.serve(pack);
    let mut state = State::default();
    let loader = Arc::new(Loader::default());
    assert!(!poll_recording(&script, &mut state, &loader, Some(&db)).await);
    script.finished();
    state
}

/// The service takes the settings schema only at a start. So an install that
/// changes the nightly tasks with settings asks for one restart; any other
/// install asks for none.
#[tokio::test]
async fn only_an_install_with_other_nightly_tasks_asks_for_a_restart() {
    let service = Service::new(vec![Ok(true)]);
    let mut state = after_installing(desk(), &[]).await;
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert_eq!(service.asked(), 1);
    // The restart is planned, not immediate: the same install doesn't ask twice.
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert_eq!(service.asked(), 1);

    // The legal pack only runs tasks the settings already have, whatever the
    // record said before.
    let mut state = after_installing(legal(|_| {}), &["verify"]).await;
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert_eq!(service.asked(), 1);
}

/// Without an answer the restart is asked for again on the timer. A refusal
/// and an old service are final: the settings then change at the next start.
#[tokio::test]
async fn only_an_unanswered_restart_request_is_repeated() {
    let mut state = after_installing(desk(), &[]).await;
    let service = Service::new(vec![
        Err(RestartSelfError::Timeout),
        Err(RestartSelfError::ConnectionClosed),
        Ok(false),
    ]);
    assert!(state.ask_for_restart(Some(&service)).await);
    assert!(state.ask_for_restart(Some(&service)).await);
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert_eq!(service.asked(), 3);

    let mut state = after_installing(desk(), &[]).await;
    let refused = subc_protocol::ErrorBody {
        code: "restart_self_refused".into(),
        message: "no".into(),
        detail: None,
    };
    let service = Service::new(vec![Err(RestartSelfError::Refused(Box::new(refused)))]);
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert!(!state.ask_for_restart(Some(&service)).await);
    assert_eq!(service.asked(), 1);

    // A build whose settings the service doesn't manage has nobody to ask.
    let mut state = after_installing(desk(), &[]).await;
    assert!(!state.ask_for_restart(None).await);
}

#[tokio::test]
async fn a_ready_ack_waiting_for_other_consumers_can_be_replayed_after_restart() {
    let closure = json!([]);
    let script = Script::new([
        ready(closure.clone()),
        ack("ready", closure.clone()),
        ready(closure.clone()),
        ready(closure.clone()),
        ack("ready", closure),
    ]);
    let mut state = State::default();
    let loader = Arc::new(Loader::default());
    assert!(!poll(&script, &mut state, &loader).await);
    // The consumer already acknowledged, even though the generation is still ready.
    assert!(!poll(&script, &mut state, &loader).await);
    assert!(!poll(&script, &mut State::default(), &loader).await);
    script.finished();
}

#[tokio::test]
async fn a_blocked_or_unrequired_generation_is_acknowledged_at_most_once_and_logged() {
    for (code, detail) in [
        (
            "activation_blocked",
            Some(
                json!({"name": "@acme/memory-legal", "version": "1.0.0", "reason": "publisher security notice"}),
            ),
        ),
        ("caller_forbidden", None),
    ] {
        let closure = json!([]);
        let script = Script::new([
            ready(closure.clone()),
            Exchange(ACK_BYTES.into(), refusal(code, detail)),
            ready(closure),
        ]);
        let logs = crate::test_log::capture();
        let mut state = State::default();
        let loader = Arc::new(Loader::default());
        assert!(!poll(&script, &mut state, &loader).await);
        assert!(!poll(&script, &mut state, &loader).await);
        script.finished();
        let log = logs.text();
        if code == "caller_forbidden" {
            // An installation that has nothing to do with memory packs.
            assert!(!log.contains("INFO") && !log.contains("WARN"), "{log}");
        } else {
            assert_eq!(log.matches(code).count(), 1, "{log}");
            assert!(log.contains(ID) && log.contains("INFO"), "{log}");
            for detail in ["@acme/memory-legal", "1.0.0", "publisher security notice"] {
                assert!(log.contains(detail), "{log}");
            }
        }
    }
}

#[tokio::test]
async fn a_pack_that_cannot_be_loaded_is_never_acknowledged_and_warns_once() {
    let closure = json!([pack_entry(&legal(|_| {}))]);
    let script = Script::new([ready(closure.clone()), ready(closure)]);
    let logs = crate::test_log::capture();
    let mut state = State::default();
    let loader = Arc::new(Loader::default());
    assert!(poll(&script, &mut state, &loader).await);
    assert!(poll(&script, &mut state, &loader).await);
    script.finished();
    let log = logs.text();
    assert_eq!(
        log.matches("install generation cannot be held").count(),
        1,
        "{log}"
    );
    assert!(
        log.contains(ID) && log.contains("WARN") && log.contains("@acme/memory-legal"),
        "{log}"
    );
}

#[tokio::test]
async fn prefetch_logs_both_ready_and_refused_answers_with_the_pin() {
    let pack = legal(|_| {});
    let params = json!({"generation_id": ID, "packages": [pack_entry(&pack)]});
    let script = Script::default();
    let logs = crate::test_log::capture();
    let mut reason = String::new();
    for ready in [false, true] {
        if ready {
            script.serve(pack.clone());
        }
        let answer = consumer::answer(
            &Arc::new(Loader::default()),
            Arc::new(EntorhinalPacks::new(Arc::new(script.clone()))),
            consumer::PREFETCH,
            params.clone(),
        )
        .await
        .unwrap();
        assert_eq!(answer["ready"], ready);
        if !ready {
            reason = answer["refusals"][0]["reason"].as_str().unwrap().to_owned();
        }
    }
    let log = logs.text();
    let answers: Vec<_> = log
        .lines()
        .filter(|l| l.contains("prefetch answered"))
        .collect();
    assert_eq!(answers.len(), 2, "{log}");
    for line in &answers {
        assert!(
            line.contains(ID) && line.contains("INFO") && line.contains("@acme/memory-legal"),
            "{line}"
        );
    }
    assert!(answers[0].contains("ready=false"));
    assert!(!reason.is_empty() && answers[0].contains(&reason));
    assert!(answers[1].contains("ready=true"));
}

#[tokio::test]
async fn a_stale_ack_rereads_before_concluding_active_or_replaced() {
    for (code, next, outcome) in [
        ("invalid_transition", active(json!([])), "already_active"),
        ("plan_stale", empty(), "replaced"),
        ("invalid_transition", ready(json!([])), "still_ready"),
    ] {
        let script = Script::new([
            ready(json!([])),
            Exchange(ACK_BYTES.into(), refusal(code, None)),
            next,
        ]);
        let logs = crate::test_log::capture();
        let retry = poll(&script, &mut State::default(), &Arc::new(Loader::default())).await;
        assert_eq!(retry, outcome == "still_ready");
        assert!(logs.text().contains(outcome));
        script.finished();
    }
}

#[tokio::test]
async fn startup_acknowledges_a_ready_install_without_a_marker_or_chat() {
    let pack = legal(|_| {});
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([ready(closure.clone()), ack("active", closure)]);
    script.serve(pack);
    let module = Module::new(script.clone(), Settings::default(), None, None);
    let bus = TestBus::new();
    let _activation = module.spawn_memory_pack_activation(bus.bus(), None);
    script.wait_for_calls(2).await;
    assert!(script.0.member_reads.load(Ordering::SeqCst) > 0);
    script.finished();
}

#[tokio::test]
async fn registry_install_and_status_marker_changes_each_reread_the_generation() {
    let script = Script::new([empty(), empty(), empty(), empty()]);
    let module = Module::new(script.clone(), Settings::default(), None, None);
    let bus = TestBus::new();
    let connection = bus.bus();
    let _activation = module.spawn_memory_pack_activation(connection.clone(), None);
    let _registry = module.spawn_entorhinal_follow(connection);
    script.wait_for_calls(1).await;
    for (i, key) in [
        crate::entorhinal_changes::KEY,
        INSTALL_MARKER,
        STATUS_MARKER,
    ]
    .into_iter()
    .enumerate()
    {
        bus.kv
            .put(key, br#"{"generation":1,"incarnation":"test"}"#.to_vec())
            .await
            .unwrap();
        script.wait_for_calls(i + 2).await;
    }
    script.finished();
}

/// The background worker asks for the restart itself, and repeats a request
/// that got no answer on its timer.
#[tokio::test(start_paused = true)]
async fn an_install_with_other_tasks_restarts_magic_context() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
    let pack = desk();
    let closure = json!([pack_entry(&pack)]);
    let script = Script::new([
        ready(closure.clone()),
        ack("active", closure.clone()),
        active(closure),
    ]);
    script.serve(pack);
    let service = Arc::new(Service::new(vec![Err(RestartSelfError::Timeout), Ok(true)]));
    let bus = TestBus::new();
    let _activation = spawn(
        Arc::new(script.clone()),
        Arc::new(Loader::default()),
        Arc::new(Notify::new()),
        bus.bus(),
        Some(db),
        Some(Arc::clone(&service) as _),
        || {},
    );
    script.wait_for_calls(2).await;
    tokio::time::sleep(RETRY - Duration::from_secs(1)).await;
    assert_eq!(service.asked(), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(service.asked(), 2);
    script.finished();
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_ack_is_retried_on_the_timer_without_a_marker() {
    let script = Script::new([
        ready(json!([])),
        Exchange(ACK_BYTES.into(), refusal("catalog_timeout", None)),
        ready(json!([])),
        ack("active", json!([])),
    ]);
    let module = Module::new(script.clone(), Settings::default(), None, None);
    let bus = TestBus::new();
    let _activation = module.spawn_memory_pack_activation(bus.bus(), None);
    script.wait_for_calls(2).await;
    tokio::time::advance(RETRY - Duration::from_secs(1)).await;
    assert_eq!(script.0.completed.load(Ordering::SeqCst), 2);
    tokio::time::advance(Duration::from_secs(1)).await;
    script.wait_for_calls(4).await;
    script.finished();
}

#[tokio::test]
async fn the_recorded_empty_removal_is_acknowledged_with_the_recorded_request() {
    for last_ack in ["first-removal-ack", "last-removal-ack"] {
        let script = Script::new([
            recorded(SERVED, "removal-ready"),
            recorded(SERVED, last_ack),
        ]);
        assert!(!poll(&script, &mut State::default(), &Arc::new(Loader::default())).await);
        assert_eq!(script.0.member_reads.load(Ordering::SeqCst), 0);
        script.finished();
    }
}

#[tokio::test]
async fn recorded_status_reads_decode_and_do_not_ack_non_memory_closures() {
    let script = Script::new([
        recorded(STATUS, "ready"),
        recorded(STATUS, "degraded_and_ready_blocked"),
        recorded(STATUS, "degraded_and_ready_blocked"),
        recorded(STATUS, "ack_blocked"),
    ]);
    let mut state = State::default();
    let loader = Arc::new(Loader::default());
    assert!(!poll(&script, &mut state, &loader).await);
    assert!(!poll(&script, &mut state, &loader).await);
    let status = read(&script).await.unwrap();
    assert_eq!(status.active.unwrap().state, "degraded");
    let blocked = &status.ready[0].generation_id;
    let reply = call(
        &script,
        ACK,
        json!({"target": "install", "generation": blocked}),
    )
    .await;
    assert!(ack_outcome(&script, blocked, false, reply).await == AckOutcome::Done);
    script.finished();
}

#[test]
fn entorhinal_install_vectors_match_the_upstream_checksums() {
    let actual = [
        ("README.md", README),
        ("served.json", SERVED),
        ("status.json", STATUS),
    ]
    .map(|(name, bytes)| {
        format!(
            "{}  {name}\n",
            crate::memory_profile::sha256(bytes.as_bytes())
        )
    })
    .concat();
    assert_eq!(actual, CHECKSUMS);
}
