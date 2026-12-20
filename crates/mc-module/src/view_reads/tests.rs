use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::{
    read::{Head, ReadPage, ReadRequest, SessionRef},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{SelectAnswer, SelectRequest},
};
use cortexkit_role_tool_display::{ViewReadCall, ViewReadRequest};
use serde_json::{json, Value};

use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::{ContextDb, NoteScope};
use crate::module::Module;
use crate::pass::Settings;
use crate::route::{Project, Route};
use crate::routing::Router;
use crate::store::Store;
use crate::tool_views::read::{Read, ReadError};

const AGENT: &str = "agent_0000000000000003";
const PROJECT: &str = "served-project";
const WORKSPACE: &str = "served-workspace";

type Pause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[derive(Clone, Default)]
struct Client(Arc<Mutex<Wire>>);

#[derive(Default)]
struct Wire {
    project: Option<Value>,
    agent: Option<Value>,
    next_agent: Option<Value>,
    agent_reads: usize,
    fleet: Option<Value>,
    next_authority_read: Option<Pause>,
    transcripts: usize,
}

impl RunnerClient for Client {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        self.0.lock().unwrap().transcripts += 1;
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
        panic!("a view must not send to the session")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("an empty transcript does not start a child")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("an empty transcript does not start a child")
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let (reply, pause) = {
            let mut wire = self.0.lock().unwrap();
            match request["method"].as_str().unwrap() {
                "context.project" => (wire.project.clone(), wire.next_authority_read.take()),
                "context.session" => {
                    wire.agent_reads += 1;
                    let mut reply = wire
                        .next_agent
                        .take()
                        .or_else(|| wire.agent.clone())
                        .unwrap_or_else(|| fixture_reply("session", 1));
                    reply["result"]["agent"]["agent_id"] = request["params"]["agent_id"].clone();
                    (Some(reply), None)
                }
                "agent.fleet_identity" => (wire.fleet.clone(), None),
                _ => return None,
            }
        };
        if let Some((entered, release)) = pause {
            entered.send(()).unwrap();
            let _ = release.await;
        }
        reply.map(|reply| Ok(serde_json::to_vec(&reply).unwrap()))
    }
}

impl Router for Client {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, crate::routing::RouteError> {
        panic!("no model is needed for a view read")
    }

    async fn report(&self, _: ReportRequest) {}
}

fn fixture_reply(kind: &str, index: usize) -> Value {
    let rows: Vec<Value> = serde_json::from_str(match kind {
        "project" => include_str!(
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
        ),
        "session" => include_str!(
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session.json"
        ),
        _ => unreachable!(),
    })
    .unwrap();
    rows[index]["reply"].clone()
}

struct Fixture {
    dir: tempfile::TempDir,
    client: Client,
    route: Route,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        drop(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let client = Client::default();
        let mut project = fixture_reply("project", 0);
        project["result"]["domain"] = Value::Null;
        client.0.lock().unwrap().project = Some(project);
        Self {
            dir,
            client,
            route: Route {
                session: SessionRef::new("runner", "host", "chat"),
                project: Some(Project {
                    id: PROJECT.into(),
                    root: root.clone(),
                }),
                workdir: Some(root),
                agent_id: Some(AGENT.into()),
            },
        }
    }

    fn module(&self) -> Module<Client> {
        Module::new(
            self.client.clone(),
            Settings::default(),
            Some(ContextDb::open(&self.dir.path().join("context.db")).unwrap()),
            Some(Store::open(&self.dir.path().join("sessions.db")).unwrap()),
        )
    }

    fn note(module: &Module<Client>, key: &SessionRef, text: &str) -> i64 {
        module
            .store_db()
            .unwrap()
            .add_session_note(
                &NoteScope {
                    harness: key.harness.clone(),
                    session: key.session.clone(),
                    project: Some(PROJECT.into()),
                },
                text,
                None,
                1,
            )
            .unwrap()
    }

    fn memory(
        module: &Module<Client>,
        level: &str,
        owner: &str,
        category: &str,
        text: &str,
    ) -> i64 {
        module.store_db().unwrap().with_connection(|conn| {
            conn.execute("INSERT INTO memories (level,owner_id,category,origin_category,content,normalized_hash,
                    first_seen_at,created_at,updated_at,last_seen_at) VALUES (?1,?2,?3,'ARCHITECTURE',?4,?4,1,1,1,1)",
                rusqlite::params![level,owner,category,text]).unwrap();
            conn.last_insert_rowid()
        })
    }

    fn queue_setup(module: &Module<Client>, route: &Route) {
        module
            .setup(
                route.clone(),
                SetupRequest::new(
                    crate::catalog::Preset::Head.as_str(),
                    ModelRef::new("test", "model"),
                    100_000,
                    1_000,
                    ProviderRules::new(SignedParts::None, EditCost::Suffix),
                    vec![],
                    1,
                ),
            )
            .unwrap();
    }

    async fn setup(module: &Module<Client>, route: &Route) {
        Self::queue_setup(module, route);
        module.idle_foreground(&route.session).await.unwrap();
    }
}

fn request(key: &SessionRef, ids: &[i64]) -> Value {
    serde_json::to_value(ViewReadRequest::new(
        ViewReadCall::new(
            subc_protocol::Principal::Reserved {
                module_id: key.runner.clone(),
            },
            &key.session,
            "call-1",
        ),
        ids.iter().map(i64::to_string).collect(),
    ))
    .unwrap()
}

async fn page(module: &Module<Client>, read: Read, key: &SessionRef, ids: &[i64]) -> Value {
    let body = module
        .read_authorized_view(read, request(key, ids), async { Ok(|| true) })
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn scope_denied(module: &Module<Client>, read: Read, key: &SessionRef, ids: &[i64]) {
    let result = module
        .read_authorized_view(read, request(key, ids), async { Ok(|| true) })
        .await;
    assert!(
        matches!(result, Err(ReadError::ScopeUnavailable)),
        "{result:?}"
    );
}

fn residence(agent_status: &str, status: &str, holder: Option<&str>, epoch: i64) -> Value {
    let mut reply = fixture_reply("session", 1);
    reply["result"]["agent"]["status"] = json!(agent_status);
    reply["result"]["where"]["status"] = json!(status);
    reply["result"]["where"]["holder"] = json!(holder);
    reply["result"]["where"]["epoch"] = json!(epoch);
    reply
}

#[tokio::test]
async fn stable_nonlocal_residence_refuses_the_whole_view() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local note");
    fixture.client.0.lock().unwrap().agent =
        Some(residence("live", "held_elsewhere", Some("other-box"), 7));
    let result = module
        .read_authorized_view(Read::Notes, request(key, &[id, 99999]), async {
            Ok(|| true)
        })
        .await;
    assert!(
        matches!(result, Err(ReadError::ScopeUnavailable)),
        "a matching held_elsewhere pair authorized the page"
    );
}

#[tokio::test]
async fn live_local_and_unclaimed_agents_can_read_views() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local note");
    for (status, holder, epoch) in [("held_here", Some("local-box"), 7), ("unclaimed", None, 0)] {
        fixture.client.0.lock().unwrap().agent = Some(residence("live", status, holder, epoch));
        assert_eq!(
            page(&module, Read::Notes, key, &[id]).await["items"][0]["text"],
            "local note"
        );
    }
}

#[tokio::test]
async fn two_valid_residence_answers_must_agree() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local note");
    for (status, holder, epoch) in [
        ("held_here", Some("other-holder"), 7),
        ("held_here", Some("first-holder"), 8),
        ("unclaimed", None, 0),
    ] {
        {
            let mut wire = fixture.client.0.lock().unwrap();
            wire.next_agent = Some(residence("live", "held_here", Some("first-holder"), 7));
            wire.agent = Some(residence("live", status, holder, epoch));
        }
        scope_denied(&module, Read::Notes, key, &[id]).await;
    }
}

#[tokio::test]
async fn unrecognized_or_inconsistent_residence_and_nonlive_agents_refuse_views() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local note");
    for (agent, status, holder, epoch) in [
        ("unknown", "held_here", Some("local-box"), 7),
        ("retired", "held_here", Some("local-box"), 7),
        ("live", "archived", Some("local-box"), 7),
        ("live", "future-residence", Some("local-box"), 7),
        ("live", "held_here", None, 7),
        ("live", "held_here", Some(""), 7),
        ("live", "held_here", Some("local-box"), 0),
        ("live", "unclaimed", Some("local-box"), 0),
        ("live", "unclaimed", None, 7),
    ] {
        fixture.client.0.lock().unwrap().agent = Some(residence(agent, status, holder, epoch));
        let result = module
            .read_authorized_view(Read::Notes, request(key, &[id]), async { Ok(|| true) })
            .await;
        assert!(
            matches!(result, Err(ReadError::ScopeUnavailable)),
            "{agent}/{status}/{holder:?}/{epoch}: {result:?}"
        );
    }
}

#[tokio::test]
async fn unknown_and_stale_hub_residence_refuses_without_a_second_read() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local note");
    let before = {
        let mut wire = fixture.client.0.lock().unwrap();
        let mut reply = residence("live", "unclaimed", None, 0);
        reply["result"]["where"]["known"] = json!(false);
        reply["result"]["where"]["stale"] = json!(true);
        wire.agent = Some(reply);
        wire.agent_reads
    };
    scope_denied(&module, Read::Notes, key, &[id]).await;
    assert_eq!(fixture.client.0.lock().unwrap().agent_reads, before + 1);
}

#[test]
fn request_validates_members_sdk_ids_and_decimal_ids() {
    let key = SessionRef::new("runner", "host", "chat");
    assert!(super::Request::parse(request(&key, &[1, 9])).is_ok());
    for (field, values) in [
        ("extra", json!({"extra":null})),
        ("call.harness", json!({"call":{"harness":"other"}})),
        (
            "call.runner.spoof",
            json!({"call":{"runner":{"spoof":true}}}),
        ),
        ("call.session", json!({"call":{"session":""}})),
        ("ids", json!({"ids":[]})),
        ("ids", json!({"ids":vec!["1"; 51]})),
        ("ids[0]", json!({"ids":["0"]})),
        ("ids[0]", json!({"ids":["-2"]})),
        ("ids[0]", json!({"ids":["9223372036854775808"]})),
        ("ids[0]", json!({"ids":[1]})),
    ] {
        fn overlay(target: &mut Value, replace: Value) {
            if let Value::Object(values) = replace {
                for (key, value) in values {
                    overlay(&mut target[key], value);
                }
            } else {
                *target = replace;
            }
        }
        let mut bad = request(&key, &[1]);
        overlay(&mut bad, values);
        let error = subc_protocol::ErrorBody::from(super::Request::parse(bad).err().unwrap());
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.detail.unwrap()["field"], field);
    }
}

#[tokio::test]
async fn project_view_reopens_from_saved_setup_and_omits_pack_private_and_other_owners() {
    let fixture = Fixture::new();
    let module = fixture.module();
    let key = &fixture.route.session;
    Fixture::setup(&module, &fixture.route).await;
    let own = Fixture::memory(
        &module,
        "project",
        PROJECT,
        "swe:architecture",
        "current project text",
    );
    let workspace = Fixture::memory(
        &module,
        "workspace",
        WORKSPACE,
        "swe:architecture",
        "current shared text",
    );
    // Load the checked foreign pack so the visibility gate knows the category
    // is private even without the row's independent sensitive bit.
    let foreign = crate::memory_profile::visibility_tests::declaring_context().await;
    let category = crate::memory_profile::visibility_tests::PRIVATE;
    assert!(foreign
        .category_ids
        .as_ref()
        .unwrap()
        .values()
        .any(|id| id == category));
    let private = Fixture::memory(&module, "project", PROJECT, category, "private text");
    module.store_db().unwrap().with_connection(|conn| {
        conn.execute("UPDATE memories SET status='archived' WHERE id=?1", [own])
            .unwrap();
    });
    let other = Fixture::memory(
        &module,
        "project",
        "other",
        "swe:architecture",
        "other project text",
    );
    let global = Fixture::memory(
        &module,
        "global",
        "global",
        "swe:architecture",
        "global text",
    );
    let expected = json!({"items":[
        {"id":private.to_string(),"found":false},
        {"id":workspace.to_string(),"found":true,"text":"current shared text","facts":{"category":"swe:architecture","level":"workspace"}},
        {"id":other.to_string(),"found":false},
        {"id":own.to_string(),"found":true,"text":"current project text","facts":{"category":"swe:architecture","level":"project"}},
        {"id":global.to_string(),"found":false},
        {"id":"99999","found":false},
    ]});
    let ids = [private, workspace, other, own, global, 99999];
    assert_eq!(page(&module, Read::Memories, key, &ids).await, expected);
    let saved = module.serving_store().unwrap().load(key).unwrap();
    let baseline = fixture.client.0.lock().unwrap().transcripts;
    let reloaded = fixture.module();
    assert_eq!(page(&reloaded, Read::Memories, key, &ids).await, expected);
    assert!(!reloaded.has_worker(&key.harness, &key.session));
    assert_eq!(reloaded.serving_store().unwrap().load(key).unwrap(), saved);
    assert_eq!(fixture.client.0.lock().unwrap().transcripts, baseline);
    fixture.client.0.lock().unwrap().project.as_mut().unwrap()["result"]["workspace_id"] =
        json!("reassigned");
    scope_denied(&reloaded, Read::Memories, key, &[own, workspace]).await;
}

#[tokio::test]
async fn notes_distinguish_hosts_and_sessions_but_never_guess_a_runner() {
    let fixture = Fixture::new();
    let module = fixture.module();
    let key = &fixture.route.session;
    Fixture::setup(&module, &fixture.route).await;
    let mut other = fixture.route.clone();
    other.session.session = "other-chat".into();
    Fixture::setup(&module, &other).await;
    let mut remote = fixture.route.clone();
    remote.session.runner = "other-runner".into();
    remote.session.harness = "other-host".into();
    Fixture::setup(&module, &remote).await;
    let a = Fixture::note(&module, key, "local note");
    let b = Fixture::note(&module, &other.session, "same-project note");
    let c = Fixture::note(&module, &remote.session, "different-host note");
    let smart = module.store_db().unwrap().with_connection(|conn| {
        conn.execute("INSERT INTO notes (type,status,session_id,harness,project_path,content,created_at,updated_at)
            VALUES ('smart','ready',?1,?2,?3,'not a session note',1,1)",
            rusqlite::params![key.session,key.harness,PROJECT]).unwrap();
        conn.last_insert_rowid()
    });
    module.store_db().unwrap().with_connection(|conn| {
        conn.execute("UPDATE notes SET status='dismissed' WHERE id=?1", [a])
            .unwrap();
    });
    assert_eq!(
        page(&module, Read::Notes, key, &[c, a, b, smart]).await,
        json!({"items":[
            {"id":c.to_string(),"found":false},
            {"id":a.to_string(),"found":true,"text":"local note","facts":{"status":"dismissed"}},
            {"id":b.to_string(),"found":false},
            {"id":smart.to_string(),"found":false},
        ]})
    );
    let mut other_host = remote.clone();
    other_host.session.runner = key.runner.clone();
    Fixture::setup(&module, &other_host).await;
    scope_denied(&module, Read::Notes, key, &[a]).await;

    // This runner has an unambiguous host, but that host's note key now
    // belongs to two runners. A valid project stamp does not resolve it.
    scope_denied(&module, Read::Notes, &remote.session, &[c]).await;
}

fn fleet(workspace: &str) -> Value {
    json!({"result":{"agents":[{"agentId":AGENT,"role":"workspace_head",
        "workspace":{"id":workspace},"project":null}]}})
}

#[tokio::test]
async fn workspace_head_must_match_exact_current_fleet_and_is_not_restored_from_disk() {
    let mut fixture = Fixture::new();
    fixture.route.project = None;
    fixture.client.0.lock().unwrap().fleet = Some(fleet(WORKSPACE));
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let own = Fixture::memory(&module, "agent", AGENT, "swe:architecture", "agent private");
    let other = Fixture::memory(
        &module,
        "agent",
        "other-agent",
        "swe:architecture",
        "someone else's private memory",
    );
    let shared = Fixture::memory(
        &module,
        "workspace",
        WORKSPACE,
        "swe:architecture",
        "workspace memory",
    );
    assert_eq!(
        page(&module, Read::Memories, key, &[other, own, shared]).await,
        json!({"items":[
            {"id":other.to_string(),"found":false},
            {"id":own.to_string(),"found":true,"text":"agent private","facts":{"category":"swe:architecture","level":"agent"}},
            {"id":shared.to_string(),"found":true,"text":"workspace memory","facts":{"category":"swe:architecture","level":"workspace"}},
        ]})
    );
    let reloaded = fixture.module();
    scope_denied(&reloaded, Read::Memories, key, &[own]).await;
    assert!(!reloaded.has_worker(&key.harness, &key.session));

    let mut duplicate = fleet(WORKSPACE);
    let row = duplicate["result"]["agents"][0].clone();
    duplicate["result"]["agents"]
        .as_array_mut()
        .unwrap()
        .push(row);
    for changed in [
        Some(fleet("new-workspace")),
        Some(duplicate),
        Some(json!({"result":{"agents":[]}})),
        None,
    ] {
        fixture.client.0.lock().unwrap().fleet = changed;
        scope_denied(&module, Read::Memories, key, &[own, shared]).await;
    }
}

#[tokio::test]
async fn setup_queued_during_authority_check_invalidates_even_an_identical_scope() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let id = Fixture::note(&module, &fixture.route.session, "previous Setup");
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = tokio::sync::oneshot::channel();
    fixture.client.0.lock().unwrap().next_authority_read = Some((entered, blocked));
    let reading = {
        let module = module.clone();
        let arguments = request(&fixture.route.session, &[id]);
        tokio::spawn(async move {
            module
                .read_authorized_view(Read::Notes, arguments, async { Ok(|| true) })
                .await
        })
    };
    tokio::time::timeout(super::DEADLINE, waiting)
        .await
        .unwrap()
        .unwrap();
    // This would hang if the page read held the worker while awaiting the
    // fresh identity. The Setup deliberately has the same scope and epoch.
    Fixture::setup(&module, &fixture.route).await;
    release.send(()).unwrap();
    assert!(matches!(
        reading.await.unwrap(),
        Err(ReadError::ScopeUnavailable)
    ));
    assert_eq!(
        page(&module, Read::Notes, &fixture.route.session, &[id]).await["items"][0]["text"],
        "previous Setup"
    );
}

#[tokio::test]
async fn missing_setup_and_model_and_app_entry_points_do_not_serve_views() {
    let fixture = Fixture::new();
    let module = fixture.module();
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "should not be served without Setup");
    // Even a prior tools-only memory call with a stored context cannot
    // authenticate the session's Setup scope.
    module
        .tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"get","ids":[1]}),
        )
        .await
        .unwrap();
    scope_denied(&module, Read::Notes, key, &[id]).await;
    assert!(module
        .app_read()
        .read("view.notes", request(key, &[id]))
        .await
        .is_err());
    assert!(matches!(
        module
            .tool(&fixture.route, "view.notes", request(key, &[id]))
            .await,
        Err(crate::module::ModuleError::UnknownTool(_))
    ));
}

#[tokio::test]
async fn detached_setup_keeps_local_note_tool_but_does_not_authorize_a_view() {
    let mut fixture = Fixture::new();
    // The stamped workdir can answer for a registered project; a detached
    // chat still has no project authority from Setup.
    fixture.route.project = None;
    fixture.route.agent_id = None;
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let key = &fixture.route.session;
    let id = Fixture::note(&module, key, "local detached note");
    assert!(module
        .tool(
            &fixture.route,
            "ctx_note",
            json!({"action":"read","note_ids":[id]})
        )
        .await
        .unwrap()
        .contains("local detached note"));
    scope_denied(&module, Read::Notes, key, &[id]).await;
}

#[test]
fn reply_limit_includes_escaping_and_entire_envelope() {
    let ids = vec![("1".to_owned(), 1), ("2".to_owned(), 2)];
    let result = super::collect(ids, |id| {
        Ok(Some((
            "\n".repeat(if id == 1 { super::MAX_REPLY / 2 } else { 1 }),
            json!({}),
        )))
    })
    .unwrap();
    assert!(matches!(result, Err(ReadError::TooLarge)));
    let mut exact = super::ReplyBytes(Vec::new());
    assert!(std::io::Write::write_all(&mut exact, &vec![b'a'; super::MAX_REPLY - 1]).is_ok());
    assert!(std::io::Write::write_all(&mut exact, b"a").is_err());
}

#[tokio::test]
async fn installed_chat_without_destination_setup_is_not_a_cold_view_scope() {
    let fixture = Fixture::new();
    let module = fixture.module();
    Fixture::setup(&module, &fixture.route).await;
    let source = &fixture.route.session;
    let destination = SessionRef::new("destination-runner", "destination-host", "destination-chat");
    let id = Fixture::note(&module, &destination, "installed note");
    let store = module.serving_store().unwrap();
    let mut installed = store.load(source).unwrap();
    installed.move_reply = Some(crate::store::MoveReplyReceipt {
        checksum: "fixture".into(),
        reply: "{}".into(),
    });
    store.save_for_move(&destination, &installed).unwrap();
    store.keep_memory_context(&destination, store.memory_context(source).unwrap());
    module.app_installed(&destination);
    scope_denied(&module, Read::Notes, &destination, &[id]).await;
    assert!(!module.has_worker(&destination.harness, &destination.session));
    let mut route = fixture.route.clone();
    route.session = destination;
    Fixture::setup(&module, &route).await;
    assert_eq!(
        page(&module, Read::Notes, &route.session, &[id]).await["items"][0]["text"],
        "installed note"
    );
}
