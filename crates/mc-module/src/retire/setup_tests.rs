//! The Setup write, the stored mark of an agent Entorhinal reports gone, and
//! a retired agent's chat that keeps sending Setups after its delete.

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
pub(crate) struct Client {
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
        paying_agent: None,
        chat_scope: None,
        agent_id: agent.map(str::to_owned),
    }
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

#[tokio::test]
async fn closed_name_wins_over_local_move_in_setup_and_app_read() {
    let f = Fixture::new();
    let old = route("retired-old", None);
    let new = route("moved-destination", None);
    let conn = Connection::open(f.dir.path().join("context.db")).unwrap();
    let fence = json!({
        "version": 3, "state": "moved", "source_runner_entries": true,
        "source_harness": old.session.harness, "source_session": old.session.session,
        "harness": new.session.harness, "session": new.session.session, "runner": new.session.runner,
    });
    for key in [&old.session, &new.session] {
        conn.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
            rusqlite::params![
                crate::move_in::fence_key(&key.harness, &key.session),
                fence.to_string()
            ],
        )
        .unwrap();
    }
    assert!(crate::retire::rows::begin_delete(&conn, &old.session.session, AGENT, 1).unwrap());
    crate::retire::rows::finish_delete(&conn, &old.session.session, 2).unwrap();
    let module = f.module();
    let app = || module.app_request("session_data.read", json!({"session":old.session}));
    let moved = app().await.unwrap_err();
    assert_eq!(moved.code, "session_moved");
    // The app gate names the session it refused in every refusal.
    assert_eq!(
        moved.detail,
        Some(json!({"moved_to":new.session, "session":old.session}))
    );

    assert_eq!(module.hold_closed_chats().unwrap(), 1);
    let refused = module.setup(old.clone(), request("head")).unwrap_err();
    let crate::module::ModuleError::Gated(refused) = refused else {
        panic!("{refused:?}")
    };
    assert!(refused.retired);
    assert_eq!(refused.detail, Some(json!({"retired":"deleted"})));
    let hidden = app().await.unwrap_err();
    assert_eq!(hidden.code, "session_not_found");
    assert!(hidden.detail.is_none());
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

    /// What a retire decided per chat id: chat, agent and state.
    fn states(&self) -> Vec<(String, String, String)> {
        Connection::open(self.dir.path().join("context.db"))
            .unwrap()
            .prepare("SELECT session, agent_id, state FROM retire_chats ORDER BY session")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// The stamps of chats a retire has not closed: chat, agent and role.
    fn rows(&self) -> Vec<(String, String, String)> {
        Connection::open(self.dir.path().join("context.db"))
            .unwrap()
            .prepare(
                "SELECT session, agent_id, role FROM session_agent
                  WHERE session NOT IN (SELECT session FROM retire_chats WHERE state = 'deleted')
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
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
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

/// A chat of an agent keeps sending Setups after its agent was retired and
/// its rows deleted: the chat id is closed on this computer, so every later
/// Setup is refused with the refusal a moved chat gets, naming the retire,
/// under any runner or harness, with or without a folder, and after a
/// restart. Nothing of the chat is written again.
#[tokio::test]
async fn a_deleted_chat_id_is_refused_at_every_later_setup() {
    let f = Fixture::new();
    let session = route("head-1", Some(AGENT)).session;
    let module = f.module();
    set_up(&module, "head-1", Some(AGENT), "head").await;
    flush(&module).await;
    assert_eq!(f.rows().len(), 1);
    assert!(f.store().memory_context(&session).is_some());

    // The agent was proven retired; the check deletes its chats. Its
    // listing names none, so the stamp alone makes the chat a candidate.
    f.client.answer(
        "agent.sessions",
        Ok(json!({"incarnation": "0123456789abcdef", "next_cursor": null, "sessions": []})),
    );
    let retire = module.retire().unwrap();
    super::support_tests::delete_recorded(&retire, AGENT).await;
    assert!(f.rows().is_empty());
    assert_eq!(
        f.states(),
        [("head-1".into(), AGENT.into(), "deleted".into())]
    );
    assert!(f.store().memory_context(&session).is_none());

    let refused = |module: &Module<Client>, route: Route| {
        let Err(crate::module::ModuleError::Gated(refusal)) = module.setup(route, request("head"))
        else {
            panic!("a Setup of a deleted chat id was not refused by the gate");
        };
        assert_eq!(refusal.code, crate::agent_data::gate::SESSION_MOVED);
        assert_eq!(refusal.detail, Some(json!({"retired": "deleted"})));
    };
    refused(&module, route("head-1", Some(AGENT)));
    refused(
        &module,
        Route {
            session: SessionRef::new("broca", "opencode", "head-1"),
            ..route("head-1", Some("agent-other"))
        },
    );
    refused(
        &module,
        Route {
            workdir: None,
            ..route("head-1", Some(AGENT))
        },
    );
    // After a restart: the closed chat ids are held before anything is
    // served.
    drop(module);
    let module = f.module();
    assert_eq!(module.hold_closed_chats().unwrap(), 1);
    refused(&module, route("head-1", None));
    flush(&module).await;
    assert!(f.rows().is_empty());
    assert!(f.store().memory_context(&session).is_none());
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

/// The list of chat ids a retire closed can't be read: the module reports
/// an error, and its start (`serve`) stops before it serves, since an
/// unread list may name any chat.
#[tokio::test]
async fn an_unreadable_list_of_closed_chats_is_an_error_at_start() {
    let f = Fixture::new();
    Connection::open(f.dir.path().join("context.db"))
        .unwrap()
        .execute_batch("DROP TABLE retire_chats")
        .unwrap();
    let module = f.module();
    let error = module.hold_closed_chats().unwrap_err();
    assert!(error.contains("could not be read"), "{error}");
}

/// A Setup whose agent Entorhinal answers gone (`context.session` refused
/// `gone`) records no stamp for it, so no stamp ties a chat to an agent that
/// no longer exists. The context answer is read once.
#[tokio::test]
async fn a_setup_for_an_agent_entorhinal_reports_gone_records_no_stamp() {
    let f = Fixture::new();
    f.client.answer("context.session", Err("gone"));
    let module = f.module();
    set_up(&module, "head-gone", Some(AGENT), "head").await;
    flush(&module).await;
    assert_eq!(f.client.asked("context.session"), 1);
    assert_eq!(f.rows(), Vec::<(String, String, String)>::new());
}

/// A first turn an earlier module process sent for a chat that a retire is
/// deciding at the chat's next Setup is not followed: the gate refuses that
/// Setup before it is queued (`Module::setup`), and the session worker
/// checks the gate again before it runs a queued Setup, so the follow that
/// a loaded chat's Setup starts (after `record_setup`) is never reached, and
/// the record is left as it was. Once the hold is gone, the same chat's next
/// Setup follows it, which shows the record is one a Setup would follow.
#[tokio::test]
async fn a_chat_a_retire_holds_follows_no_first_turn_at_its_setup() {
    use crate::retire::Host;
    use crate::summary::two_pass::turn_one;

    let f = Fixture::new();
    let mut chat = route("head-1", Some(AGENT));
    chat.project = Some(crate::route::Project {
        id: "project-1".into(),
        root: "/work/project".into(),
    });
    let module = f.module();
    // The chat is loaded: the next Setup reaches the loaded session.
    module.setup(chat.clone(), request("head")).unwrap();
    module.idle(&chat.session).await.unwrap();

    // A first turn an earlier process sent and never read, listed as a new
    // process lists such records when it starts.
    let db = ContextDb::open(&f.dir.path().join("context.db")).unwrap();
    let pack = crate::summary::prompts::SummaryPrompts::for_context(
        f.store().memory_context(&chat.session).as_ref(),
    )
    .unwrap()
    .categories
    .pack()
    .map(str::to_owned);
    let shape = turn_one::Shape {
        chunk_tokens: 10_000,
        memory_enabled: true,
        route_key: "test/model".into(),
        child_harness: chat.session.harness.clone(),
        context_window: 400_000,
        output_tokens: 32_000,
        memory_pack: pack,
        source_digest: "digest".into(),
        ..turn_one::Shape::default()
    };
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let send = turn_one::allocate(
            conn,
            &turn_one::SendInput {
                project: "project-1",
                session: &chat.session.session,
                harness: &chat.session.harness,
                carrier: &format!("ck-mc:{}", chat.session.runner),
                chunk: (1, 4),
                model: json!({"provider": "test", "model": "model", "variant": null, "decision": "d"}),
                child: "child",
                shape: &shape,
            },
            crate::summary::run::now_ms(),
        )?;
        turn_one::dispatched(
            conn,
            &send.stage_key,
            "child",
            "run-1",
            "identity",
            &turn_one::Sent::default(),
        )?;
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    crate::summary::follow::read_at_start(&db);
    let record = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT state, json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts WHERE stage = 'turn_one'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
        })
        .unwrap()
    };

    // A retire decides the chat: its Setup is refused, and the record is
    // not touched.
    let retire = module.retire().unwrap();
    assert!(retire.host.hold_deciding(&chat.session.session));
    let refused = module.setup(chat.clone(), request("head")).unwrap_err();
    assert!(
        matches!(refused, crate::module::ModuleError::Gated(_)),
        "{refused:?}"
    );
    assert_eq!(record(), ("dispatched".into(), None));

    // The retire leaves the chat stored: its next Setup follows the record.
    retire.host.release(&chat.session.session);
    module.setup(chat.clone(), request("head")).unwrap();
    module.idle(&chat.session).await.unwrap();
    assert_eq!(record().1, Some(1), "the Setup followed the record");
}

#[tokio::test(start_paused = true)]
async fn final_worker_side_retire_gate_alone_holds_an_already_admitted_setup_before_follow() {
    use crate::retire::Host;
    use crate::summary::two_pass::turn_one;

    let f = Fixture::new();
    let mut chat = route("final-worker-gate", Some(AGENT));
    chat.project = Some(crate::route::Project {
        id: "project-1".into(),
        root: "/work/project".into(),
    });
    let module = f.module();
    module.setup(chat.clone(), request("head")).unwrap();
    module.idle(&chat.session).await.unwrap();

    let db = ContextDb::open(&f.dir.path().join("context.db")).unwrap();
    let pack = crate::summary::prompts::SummaryPrompts::for_context(
        f.store().memory_context(&chat.session).as_ref(),
    )
    .unwrap()
    .categories
    .pack()
    .map(str::to_owned);
    let shape = turn_one::Shape {
        chunk_tokens: 10_000,
        memory_enabled: true,
        route_key: "test/model".into(),
        child_harness: chat.session.harness.clone(),
        context_window: 400_000,
        output_tokens: 32_000,
        memory_pack: pack,
        source_digest: "digest".into(),
        ..turn_one::Shape::default()
    };
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let send = turn_one::allocate(
            conn,
            &turn_one::SendInput {
                project: "project-1",
                session: &chat.session.session,
                harness: &chat.session.harness,
                carrier: &format!("ck-mc:{}", chat.session.runner),
                chunk: (1, 4),
                model: json!({"provider": "test", "model": "model", "variant": null, "decision": "d"}),
                child: "child",
                shape: &shape,
            },
            crate::summary::run::now_ms(),
        )?;
        turn_one::dispatched(
            conn,
            &send.stage_key,
            "child",
            "run-1",
            "identity",
            &turn_one::Sent::default(),
        )?;
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    crate::summary::follow::read_at_start(&db);
    let record = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT state, json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts WHERE stage = 'turn_one'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
        })
        .unwrap()
    };

    // Both public admission checks see an open gate and queue this Setup.
    // The worker is then held immediately before its own gate check.
    let gate = crate::module::worker_gate_for_test::install(chat.session.clone());
    module.setup(chat.clone(), request("head")).unwrap();
    gate.entered().await;
    let retire = module.retire().unwrap();
    assert!(retire.host.hold_deciding(&chat.session.session));
    gate.release();
    let held = gate.decided().await;
    assert!(
        held,
        "the worker-side check must hold the already-admitted Setup"
    );
    assert_eq!(
        record(),
        ("dispatched".into(), None),
        "no follow while held"
    );

    retire.host.release(&chat.session.session);
    module.resume(&chat.session);
    module.idle(&chat.session).await.unwrap();
    assert_eq!(record().1, Some(1), "the released Setup follows the record");
}
