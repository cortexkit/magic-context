//! The Setup write, the stored mark of an agent Entorhinal reports gone, and
//! the whole sequence of a retired agent's session that keeps running.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use rusqlite::Connection;
use serde_json::{json, Value};

use super::setups_queued;
use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::ContextDb;
use crate::memory_profile::MemoryContext;
use crate::module::Module;
use crate::pass::Settings;
use crate::retire::on_writer;
use crate::route::Route;
use crate::routing::Router;
use crate::store::Store;

const AGENT: &str = "agent_0000000000000004";

/// A runner with an empty transcript whose Entorhinal answers from a script:
/// `context.session` and `agent.resolve` per call, by method.
#[derive(Clone, Default)]
struct Client {
    answers: Arc<Mutex<BTreeMap<String, Result<Value, String>>>>,
    asked: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl Client {
    fn answer(&self, method: &str, answer: Result<Value, &str>) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.into(), answer.map_err(str::to_owned));
    }

    fn asked(&self, method: &str) -> usize {
        self.asked.lock().unwrap().get(method).copied().unwrap_or(0)
    }
}

impl RunnerClient for Client {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(vec![], Head::new()))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::default())
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no reminders here"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no summarizer here"))
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("no summarizer here"))
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        *self
            .asked
            .lock()
            .unwrap()
            .entry(method.clone())
            .or_default() += 1;
        match self.answers.lock().unwrap().get(&method)? {
            Ok(result) => Some(Ok(serde_json::to_vec(&json!({ "result": result })).unwrap())),
            Err(code) => Some(Err(EntorhinalRefusal {
                code: code.clone(),
                message: "refused".into(),
                detail: Some(json!({"reason": "deleted", "at": 10})),
            })),
        }
    }
}

impl Router for Client {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!("these sessions run no summarizer")
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

fn route(session: &str, agent: Option<&str>) -> Route {
    Route {
        session: SessionRef::new("thalamus-harness", "pi", session),
        project: None,
        workdir: Some("/work/project".into()),
        agent_id: agent.map(str::to_owned),
    }
}

/// Set up a chat with no folder: Setup reads no memory context then.
async fn set_up_folderless(module: &Module<Client>, session: &str, agent: Option<&str>) {
    let route = Route {
        workdir: None,
        ..route(session, agent)
    };
    module.setup(route.clone(), request("head")).unwrap();
    module.idle(&route.session).await.unwrap();
}

fn request(preset: &str) -> SetupRequest {
    SetupRequest::new(
        preset,
        ModelRef::new("test", "model"),
        100_000,
        1000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
}

struct Fixture {
    dir: tempfile::TempDir,
    client: Client,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        drop(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        Self {
            dir,
            client: Client::default(),
        }
    }

    /// A module over the fixture's stores, as after a start.
    fn module(&self) -> Module<Client> {
        Module::new(
            self.client.clone(),
            Settings::default(),
            Some(ContextDb::open(&self.dir.path().join("context.db")).unwrap()),
            Some(Store::open(&self.dir.path().join("sessions.db")).unwrap()),
        )
    }

    fn store(&self) -> Store {
        Store::open(&self.dir.path().join("sessions.db")).unwrap()
    }

    /// The chats recorded for an agent, not counting those deleted.
    /// Every `session_agent` row: chat, agent and state.
    fn states(&self) -> Vec<(String, String, String)> {
        Connection::open(self.dir.path().join("context.db"))
            .unwrap()
            .prepare("SELECT session, agent_id, state FROM session_agent ORDER BY session")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn rows(&self) -> Vec<(String, String, String)> {
        Connection::open(self.dir.path().join("context.db"))
            .unwrap()
            .prepare(
                "SELECT session, agent_id, role FROM session_agent WHERE state <> 'deleted'
                  ORDER BY session",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

async fn set_up(module: &Module<Client>, session: &str, agent: Option<&str>, preset: &str) {
    module
        .setup(route(session, agent), request(preset))
        .unwrap();
    module.idle(&route(session, agent).session).await.unwrap();
}

/// Wait for every write queued on the module's background writer so far.
async fn flush(module: &Module<Client>) {
    let retire = module.retire().unwrap();
    on_writer(&retire.host, |_| Ok(())).await.unwrap();
}

#[tokio::test]
async fn a_loaded_session_is_recorded_once_with_its_presets_role() {
    let f = Fixture::new();
    let module = f.module();
    let before = setups_queued();
    for _ in 0..3 {
        set_up(&module, "head-1", Some(AGENT), "head").await;
    }
    set_up(&module, "worker-1", Some(AGENT), "worker").await;
    set_up(&module, "reader-1", Some(AGENT), "reader").await;
    // A route without an agent stamp records nothing.
    set_up(&module, "plain", None, "head").await;
    flush(&module).await;
    // The second and third Setup of the same loaded session queued nothing.
    assert_eq!(setups_queued() - before, 3);
    assert_eq!(
        f.rows(),
        [
            ("head-1".into(), AGENT.into(), "head".into()),
            ("reader-1".into(), AGENT.into(), "delegated".into()),
            ("worker-1".into(), AGENT.into(), "delegated".into()),
        ]
    );
    // Setup asked Entorhinal nothing it would not ask anyway.
    assert_eq!(f.client.asked("agent.resolve"), 0);
}

#[test]
fn a_stored_context_without_the_mark_reads_and_writes_the_same_bytes() {
    use crate::memory_context::ContextAnswer;
    // Contexts as the resolver stores them, with and without a project.
    let project: crate::memory_context::ProjectContext = serde_json::from_value(
        serde_json::from_str::<Vec<Value>>(include_str!(
            "../../testdata/entorhinal-memory-context-v1/context-project.json"
        ))
        .unwrap()[0]["reply"]["result"]
            .clone(),
    )
    .unwrap();
    let stored: Vec<String> = [
        crate::memory_profile::resolve(
            &ContextAnswer::NotAnswering,
            &ContextAnswer::NotAnswering,
            &[],
        ),
        crate::memory_profile::resolve(
            &ContextAnswer::Answer(project),
            &ContextAnswer::NotAnswering,
            &[],
        ),
    ]
    .iter()
    .map(|context| serde_json::to_string(context).unwrap())
    .collect();
    for text in &stored {
        assert!(!text.contains("agent_gone"), "{text}");
        let context: MemoryContext = serde_json::from_str(text).unwrap();
        assert!(!context.agent_gone);
        assert_eq!(&serde_json::to_string(&context).unwrap(), text);
    }
    let mut context: MemoryContext = serde_json::from_str(&stored[0]).unwrap();
    context.agent_gone = true;
    let text = serde_json::to_string(&context).unwrap();
    assert!(text.ends_with(r#""agent_gone":true}"#), "{text}");
    assert!(
        serde_json::from_str::<MemoryContext>(&text)
            .unwrap()
            .agent_gone
    );
}

/// A chat of an agent keeps sending Setups while its agent is retired and
/// its rows are deleted: it is deleted once, and the row that stays marks it
/// deleted, so no later Setup records it for the agent again: not one whose
/// identity read answers `gone`, not one whose identity read gets no
/// answer, not one with no folder, and not after a restart.
#[tokio::test]
async fn a_deleted_chat_is_never_recorded_again_whatever_its_later_setups_know() {
    let f = Fixture::new();
    let session = route("head-1", Some(AGENT)).session;
    let module = f.module();
    set_up(&module, "head-1", Some(AGENT), "head").await;
    flush(&module).await;
    assert_eq!(f.rows().len(), 1);
    assert!(f.store().memory_context(&session).is_some());

    // The agent was proven retired; the check deletes its chats.
    f.client.answer("context.session", Err("gone"));
    let retire = module.retire().unwrap();
    retire.delete_agent(AGENT).await;
    assert!(f.rows().is_empty());
    assert_eq!(
        f.states(),
        [("head-1".into(), AGENT.into(), "deleted".into())]
    );
    assert!(f.store().memory_context(&session).is_none());

    // The chat keeps running: Setups whose identity read answers `gone`.
    for _ in 0..2 {
        set_up(&module, "head-1", Some(AGENT), "head").await;
    }
    flush(&module).await;
    assert!(f.rows().is_empty());
    assert!(f.store().memory_context(&session).unwrap().agent_gone);

    // A Setup whose identity read gets no answer, and one with no folder.
    drop(module);
    f.client.answers.lock().unwrap().remove("context.session");
    f.store().clear_session(&session).unwrap();
    let module = f.module();
    set_up(&module, "head-1", Some(AGENT), "head").await;
    flush(&module).await;
    assert!(f.rows().is_empty());
    drop(module);
    let module = f.module();
    set_up_folderless(&module, "head-1", Some(AGENT)).await;
    flush(&module).await;
    assert!(f.rows().is_empty());
    assert_eq!(f.states().len(), 1);
}

/// Setup with the write and without it: sessions whose route names an
/// agent queue one row each; sessions without a stamp queue nothing and
/// take the same path otherwise.
#[tokio::test]
async fn setups_with_and_without_an_agent_stamp_queue_one_row_per_stamped_chat_and_report_their_time(
) {
    const SESSIONS: usize = 200;
    let f = Fixture::new();
    let module = f.module();
    let mut timed = Vec::new();
    for (label, agent) in [
        ("without", None),
        ("with", Some(AGENT)),
        ("without", None),
        ("with", Some(AGENT)),
    ] {
        let started = Instant::now();
        for n in 0..SESSIONS {
            set_up(
                &module,
                &format!("{label}-{n}-{}", timed.len()),
                agent,
                "worker",
            )
            .await;
        }
        timed.push((label, started.elapsed() / SESSIONS as u32));
    }
    flush(&module).await;
    eprintln!("Setup per session (first Setup, worker preset): {timed:?}");
    assert_eq!(f.rows().len(), 2 * SESSIONS);
}
