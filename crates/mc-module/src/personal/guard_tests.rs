use super::{
    projects,
    tests::{route, setup, Runner},
};
use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::ContextDb;
use crate::module::{Module, ModuleError};
use crate::pass::Settings;
use crate::routing::{RouteError, Router};
use crate::store::{Durable, Store};
use cortexkit_role_compaction::{
    notice::{Conditions, NoticeAnswer, NoticeRequest},
    read::{Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select, SessionRef},
    ride::{RideCause, RideRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use subc_protocol::scope::ScopeKind;

fn database(root: &Path) -> ContextDb {
    ContextDb::create_for_tests(&root.join("mc.db")).unwrap()
}

#[tokio::test]
async fn personal_held_outbox_rows_are_not_claimed() {
    use crate::replica::{
        hub::InMemoryHub,
        test_support::{memory, Computer},
    };

    let hub = InMemoryHub::new();
    let home = Computer::new(&hub, 1);
    home.sync().await;
    memory(&home, "pj-park", "The park gate opens at dawn.");
    memory(&home, "pj-team", "The team meets on Tuesdays.");
    home.db
        .with_connection(|conn| projects::hold(conn, "pj-park"))
        .unwrap();
    home.publish_all().await;
    assert_eq!(hub.messages().len(), 1);
    // The later send check can stop a held claim from leaving, but it
    // cannot stop the initial claim from freezing the row in the outbox.
    assert_eq!(
        home.texts(
            "SELECT o.state FROM replica_outbox o JOIN memories m ON m.id = o.local_id
         WHERE o.kind = 'memory' AND m.owner_id = 'pj-park'"
        ),
        ["pending"]
    );
}

#[tokio::test]
async fn personal_project_held_during_seal_does_not_send_a_frozen_row() {
    use crate::replica::{
        hub::InMemoryHub,
        seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer},
        test_support::{box_of, memory, Computer, TestSealer, KEY},
        Replica,
    };
    use std::sync::Arc;

    struct HoldAtSeal(Arc<ContextDb>, Arc<TestSealer>);

    #[async_trait::async_trait]
    impl Sealer for HoldAtSeal {
        async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
            self.0
                .with_connection(|conn| projects::hold(conn, "pj-park"))
                .unwrap();
            self.1.seal_batch(items).await
        }

        async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
            self.1.open_batch(items).await
        }
    }

    let hub = InMemoryHub::new();
    let mut home = Computer::new(&hub, 1);
    home.sync().await;
    memory(&home, "pj-park", "The park gate opens at dawn.");
    memory(&home, "pj-team", "The team meets on Tuesdays.");
    home.replica = Replica::new(
        home.db.clone(),
        hub.clone(),
        Arc::new(HoldAtSeal(home.db.clone(), TestSealer::new(KEY, 1))),
        box_of(1),
    );
    home.publish_all().await;
    assert_eq!(
        home.texts(
            "SELECT o.state FROM replica_outbox o JOIN memories m ON m.id = o.local_id
         WHERE o.kind = 'memory' AND m.owner_id = 'pj-park'"
        ),
        ["sending"]
    );
    assert_eq!(
        hub.messages().len(),
        1,
        "only the unheld project's row may leave"
    );
}

#[tokio::test]
async fn personal_tool_cannot_write_into_a_managed_setup() {
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(
        Runner::default(),
        Settings::default(),
        Some(database(dir.path())),
        None,
    );
    let managed = route(dir.path(), "managed-tool", false, ScopeKind::Head);
    let personal = route(dir.path(), "managed-tool", true, ScopeKind::Head);
    module.setup(managed.clone(), setup("head")).unwrap();
    module.idle_foreground(&managed.session).await.unwrap();
    let note = json!({"action":"write","content":"Don't add this to the agent's notes."});
    let answer = module.tool(&personal, "ctx_note", note.clone()).await;
    assert!(
        matches!(answer, Err(ModuleError::Tool(message)) if message.contains("set up this chat again"))
    );
    assert!(module.tool(&managed, "ctx_note", note).await.is_ok());
}

fn conditions() -> Conditions {
    let request = setup("head");
    Conditions::new(
        request.model,
        request.context_window,
        request.output_reserve,
        request.rules,
    )
}

#[tokio::test]
async fn personal_notice_cannot_advance_a_managed_setup() {
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(Runner::default(), Settings::default(), None, None);
    let managed = route(dir.path(), "managed-notice", false, ScopeKind::Head);
    module.setup(managed.clone(), setup("head")).unwrap();
    let notice = NoticeRequest::new(1, conditions());
    assert!(matches!(
        module.notice_with_scope(&managed.session, notice.clone(), Some(true)),
        Ok(NoticeAnswer::SetupRequired)
    ));
    assert!(matches!(
        module.notice_with_scope(&managed.session, notice, Some(false)),
        Ok(NoticeAnswer::Received)
    ));
}

#[tokio::test]
async fn personal_ride_cannot_read_the_view_of_a_managed_setup() {
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(Runner::default(), Settings::default(), None, None);
    let managed = route(dir.path(), "managed-ride", false, ScopeKind::Head);
    module.setup(managed.clone(), setup("head")).unwrap();
    module.idle_foreground(&managed.session).await.unwrap();
    let ride = RideRequest::new(vec![RideCause::ModelChange], 30_000, conditions());
    assert!(matches!(
        module
            .ride_with_scope(&managed.session, ride.clone(), Some(true))
            .await,
        Err(ModuleError::UnknownSession)
    ));
    assert!(module
        .ride_with_scope(&managed.session, ride, Some(false))
        .await
        .is_ok());
}

#[tokio::test]
async fn personal_setup_holds_a_project_before_its_first_write() {
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(
        Runner::default(),
        Settings::default(),
        Some(database(dir.path())),
        None,
    );
    let personal = route(dir.path(), "personal-new-project", true, ScopeKind::Head);
    let project = &personal.project.as_ref().unwrap().id;
    let db = module.context_store().unwrap();
    let held = || {
        db.with_connection(|conn| projects::held(conn, project))
            .unwrap()
    };
    assert!(!held());
    module.setup(personal.clone(), setup("head")).unwrap();
    assert!(
        held(),
        "Setup must save a hold without waiting for its worker or a tool call"
    );
}

type ContextCalls = Arc<Mutex<Vec<(SessionRef, Value)>>>;
/// A scope's ref and epoch.
type NamedScope = (String, u64);

#[derive(Default)]
struct BoundaryRunner {
    context_calls: ContextCalls,
    entries: Vec<Entry>,
    registry_project: Option<&'static str>,
    /// The scope each chat's calls run under, and the one every call had.
    scopes: Arc<Mutex<HashMap<String, NamedScope>>>,
    calls: Arc<Mutex<Vec<Option<NamedScope>>>>,
}

impl BoundaryRunner {
    fn called(&self, session: &SessionRef) {
        let scope = self.scopes.lock().unwrap().get(&session.session).cloned();
        self.calls.lock().unwrap().push(scope);
    }
}

impl RunnerClient for BoundaryRunner {
    fn runner_scope(&self, session: &SessionRef, scope: Option<&crate::route::ChatScope>) {
        let mut scopes = self.scopes.lock().unwrap();
        match scope {
            Some(scope) => scopes.insert(
                session.session.clone(),
                (scope.scope_ref.clone(), scope.scope_epoch),
            ),
            None => scopes.remove(&session.session),
        };
    }

    async fn read(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, ClientError> {
        self.called(session);
        let mut head = Head::new();
        head.newest = self.entries.last().map(cursor);
        let entries = match request.select {
            Select::After {
                after_ordinal,
                limit,
            } => self
                .entries
                .iter()
                .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
                .take(limit.unwrap_or(u64::MAX) as usize)
                .cloned()
                .collect(),
            Select::Mids { mids } => self
                .entries
                .iter()
                .filter(|entry| mids.contains(&entry.mid))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        Ok(ReadPage::new(entries, head))
    }

    async fn applied_view(&self, session: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        self.called(session);
        Ok(AppliedViewAnswer::new())
    }

    async fn apply_view(
        &self,
        session: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.called(session);
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::refused(
            "fixture",
            "no model stands behind this fixture",
        ))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("the fixture has no child chats")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("the fixture has no child chats")
    }

    async fn entorhinal_call(
        &self,
        key: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        self.context_calls
            .lock()
            .unwrap()
            .push((key.clone(), serde_json::from_slice(&body).unwrap()));
        None
    }

    async fn catalog_call(&self, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let project = self
            .registry_project
            .filter(|_| request["method"] == "project.unmanaged_root")?;
        Some(Ok(
            json!({"result":{"project_id":project,"unmanaged":false}})
                .to_string()
                .into_bytes(),
        ))
    }
}

impl Router for BoundaryRunner {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, RouteError> {
        panic!("the fixture does not route models")
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

#[tokio::test]
async fn personal_chat_cannot_supply_a_checkout_for_managed_nightly_pack_lookup() {
    use crate::dreamer::engine::{Engine, Settings as NightlySettings};

    let dir = tempfile::tempdir().unwrap();
    let secluded = dir.path().join("a-personal");
    let shared = dir.path().join("z-managed");
    for folder in [&secluded, &shared] {
        std::fs::create_dir(folder).unwrap();
    }
    let client = BoundaryRunner::default();
    let calls = client.context_calls.clone();
    let module = Module::new(
        client,
        Settings::default(),
        Some(database(dir.path())),
        None,
    );
    let managed = route(&shared, "managed-nightly", false, ScopeKind::Head);
    let personal = route(&secluded, "personal-nightly", true, ScopeKind::Head);
    for chat in [&managed, &personal] {
        module.setup(chat.clone(), setup("head")).unwrap();
        module.idle_foreground(&chat.session).await.unwrap();
    }
    let db = module.context_store().unwrap();
    let now = crate::summary::account_wait::now_ms();
    let project = &managed.project.as_ref().unwrap().id;
    db.with_connection(|conn| conn.execute(
        "INSERT OR REPLACE INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,?4)",
        rusqlite::params![managed.session.session, managed.session.harness, project, now],
    )).unwrap();
    let engine = Arc::new(Engine::for_process(Vec::new()));
    assert!(
        module
            .dreamer_round(db, &engine, &NightlySettings::default(), now)
            .await
    );
    let asked: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(who, call)| {
            who.session == "dreamer-project-pack" && call["method"] == "context.project"
        })
        .map(|(_, call)| call["params"].clone())
        .collect();
    assert_eq!(asked, [json!({"folder":shared.to_str().unwrap()})]);
}

#[tokio::test]
async fn personal_fork_does_not_copy_an_agents_attested_summary() {
    only_own_kind_copies_the_summary(false).await;
}

#[tokio::test]
async fn an_agents_fork_does_not_copy_a_personal_summary() {
    only_own_kind_copies_the_summary(true).await;
}

async fn only_own_kind_copies_the_summary(personal_origin: bool) {
    use cortexkit_role_compaction::setup::ForkedFrom;

    let dir = tempfile::tempdir().unwrap();
    let entries = vec![
        Entry::new(1, "m1", Role::User, 1, vec![]),
        Entry::new(2, "m2", Role::Assistant, 2, vec![]),
    ];
    let boundary = cursor(entries.last().unwrap());
    let origin = route(dir.path(), "fork-origin", personal_origin, ScopeKind::Head);
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    store
        .save(
            &origin.session,
            &Durable {
                chat_scope: origin.chat_scope.as_deref().cloned(),
                ..Default::default()
            },
        )
        .unwrap();
    let db = database(dir.path());
    db.with_connection(|conn| conn.execute(
        "INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         VALUES (?1,?2,1,1,1,'m1','m1','Agent summary','Private scheduling details','Private scheduling details',1)",
        [&origin.session.session, &origin.session.harness],
    )).unwrap();
    let module = Module::new(
        BoundaryRunner {
            entries,
            ..Default::default()
        },
        Settings::default(),
        Some(db),
        Some(store),
    );
    let mut request = setup("head");
    request.forked_from = Some(ForkedFrom::new(
        &origin.session.harness,
        &origin.session.session,
        boundary,
        "m2",
    ));
    let db = module.context_store().unwrap();
    for (chat, personal) in [("managed-fork", false), ("personal-fork", true)] {
        let fork = route(dir.path(), chat, personal, ScopeKind::Head);
        module.setup(fork.clone(), request.clone()).unwrap();
        module.idle_foreground(&fork.session).await.unwrap();
        let summaries: i64 = db.with_connection(|conn| conn.query_row(
            "SELECT count(*) FROM compartments WHERE session_id = ?1 AND content = 'Private scheduling details'",
            [chat], |row| row.get(0),
        )).unwrap();
        assert_eq!(summaries == 1, personal == personal_origin, "{chat}");
    }
}

#[tokio::test]
async fn personal_cold_restore_cannot_resume_a_stale_saved_memory_pack() {
    use crate::memory_profile::{self, ContextAnswer};
    use crate::store::SetupScope;

    let dir = tempfile::tempdir().unwrap();
    let chat = route(dir.path(), "personal-cold-pack", true, ScopeKind::Head);
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    store
        .save(
            &chat.session,
            &Durable {
                preset: Some("head".into()),
                chat_scope: chat.chat_scope.as_deref().cloned(),
                setup_scope: Some(SetupScope {
                    workdir: chat.workdir.clone(),
                    project: chat.project.clone(),
                    agent_id: None,
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let mut stale = memory_profile::resolve(
        &ContextAnswer::NotAnswering,
        &ContextAnswer::NotAnswering,
        &[],
    );
    stale.project_id = chat.project.as_ref().map(|project| project.id.clone());
    stale.profile.state = "blocked".into();
    store.keep_memory_context(&chat.session, stale);

    let module = Module::new(
        Runner::default(),
        Settings::default(),
        Some(database(dir.path())),
        Some(store),
    );
    // A cold recent-history read restores the session without a new Setup.
    // With no new context reply, using the old blocked pack would suppress a
    // write that the default memory profile permits.
    module
        .recent(crate::context_read::Recent {
            harness: chat.session.harness.clone(),
            session: chat.session.session.clone(),
            budget: 200,
        })
        .await
        .unwrap();
    module.tool(&chat, "ctx_memory", json!({
        "action":"write", "category":"ARCHITECTURE", "content":"The lake sensor writes one file per day.",
    })).await.expect("the default memory profile permits the write");
    let rows: i64 = module
        .context_store()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
        "SELECT count(*) FROM memories WHERE content = 'The lake sensor writes one file per day.'",
        [], |row| row.get(0),
    )
        })
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn personal_setup_never_asks_for_an_inherited_agents_pack() {
    let dir = tempfile::tempdir().unwrap();
    let client = BoundaryRunner::default();
    let calls = client.context_calls.clone();
    let module = Module::new(
        client,
        Settings::default(),
        Some(database(dir.path())),
        None,
    );
    for (chat, personal) in [("personal-pack", true), ("managed-pack", false)] {
        let mut stamped = route(dir.path(), chat, personal, ScopeKind::Head);
        stamped.agent_id = Some("agent-gardener".into());
        module.setup(stamped.clone(), setup("head")).unwrap();
        module.idle_foreground(&stamped.session).await.unwrap();
    }
    let calls = calls.lock().unwrap();
    assert!(calls
        .iter()
        .any(|(key, call)| key.session == "personal-pack" && call["method"] == "context.project"));
    // Entorhinal hides a person's own project from every read that doesn't
    // ask for it: the person's chat asks, a Fonso's never does.
    for (key, call) in calls
        .iter()
        .filter(|(_, call)| call["method"] == "context.project")
    {
        let asked = call["params"].get("include_unmanaged");
        let expected = (key.session == "personal-pack").then_some(json!(true));
        assert_eq!(asked, expected.as_ref(), "{}", key.session);
    }
    let agent_lookups: Vec<_> = calls
        .iter()
        .filter(|(_, call)| call["method"] == "context.session")
        .map(|(key, call)| {
            (
                key.session.as_str(),
                call["params"]["agent_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(agent_lookups, [("managed-pack", "agent-gardener")]);
}

#[test]
fn personal_summary_payer_never_names_the_chat_scope() {
    use crate::client::Payer;
    use crate::session::Session;

    let dir = tempfile::tempdir().unwrap();
    for personal in [false, true] {
        let chat = route(dir.path(), "summary-payer", personal, ScopeKind::Head);
        let session = Session::restore_cold(
            &chat.session,
            Durable {
                chat_scope: chat.chat_scope.as_deref().cloned(),
                ..Default::default()
            },
            None,
            None,
            None,
        );
        let payer = session.summary_payer();
        if personal {
            assert_eq!(payer, Payer::Unnamed);
        } else {
            assert!(
                matches!(payer, Payer::Chat(scope) if scope.session_id.as_deref() == Some("summary-payer"))
            );
        }
    }
}

#[tokio::test]
async fn personal_setup_never_records_a_chat_for_agent_retirement() {
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(
        Runner::default(),
        Settings::default(),
        Some(database(dir.path())),
        None,
    );
    for (chat, personal) in [("personal-retire", true), ("managed-retire", false)] {
        let mut stamped = route(dir.path(), chat, personal, ScopeKind::Head);
        stamped.agent_id = Some("agent-gardener".into());
        module.setup(stamped.clone(), setup("head")).unwrap();
        module.idle_foreground(&stamped.session).await.unwrap();
    }
    let _ = module.historian_idle().await;
    let rows = module.context_store().unwrap().with_connection(|conn| {
        conn.prepare("SELECT session FROM session_agent WHERE agent_id = 'agent-gardener' ORDER BY session")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>()
    }).unwrap();
    assert_eq!(rows, ["managed-retire"]);
}

#[tokio::test]
async fn personal_window_flush_preview_requires_personal_setup_even_when_cold() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    let managed = route(dir.path(), "managed-command", false, ScopeKind::Head);
    store
        .save(
            &managed.session,
            &Durable {
                chat_scope: managed.chat_scope.as_deref().cloned(),
                ..Default::default()
            },
        )
        .unwrap();
    let module = Module::new(Runner::default(), Settings::default(), None, Some(store));
    // Cold flush preview does not wake a worker to check the scope again.
    let request = json!({"method":"commands.preview","params":{
        "id":"flush","subject":{"kind":"session","session":managed.session},"args":{},
        "caller":{"app":"desktop","admission":"operator_app"}
    }});
    let command = crate::user_commands::decode(&serde_json::to_vec(&request).unwrap())
        .unwrap()
        .unwrap();
    let refusal = module.command_on_personal_chat(command).await.unwrap_err();
    assert_eq!(refusal.code, "setup_required");
}

#[tokio::test]
async fn personal_project_hold_cannot_be_released_by_a_reply_about_another_project() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let checks = projects::Checks::default();
    let held = || {
        db.with_connection(|conn| projects::held(conn, "pj-park"))
            .unwrap()
    };
    db.with_connection(|conn| projects::hold(conn, "pj-park"))
        .unwrap();
    let wrong = BoundaryRunner {
        registry_project: Some("pj-other"),
        ..Default::default()
    };
    checks.refresh(&db, &wrong, "pj-park").await;
    assert!(held());
    let right = BoundaryRunner {
        registry_project: Some("pj-park"),
        ..Default::default()
    };
    checks.refresh(&db, &right, "pj-park").await;
    assert!(
        !held(),
        "a definite managed answer is accepted for the named project"
    );
}

#[tokio::test]
async fn every_call_about_a_personal_chat_knows_its_scope_also_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let stores = || {
        (
            Some(ContextDb::open(&dir.path().join("mc.db")).unwrap()),
            Some(Store::open(&dir.path().join("sessions.db")).unwrap()),
        )
    };
    drop(database(dir.path()));
    let personal = route(dir.path(), "scoped", true, ScopeKind::Head);
    let scope = Some(("fixture-epoch".to_owned(), 1));
    let entries: Vec<_> = (1..=3)
        .map(|ordinal| Entry::new(ordinal, format!("m{ordinal}"), Role::User, 1, vec![]))
        .collect();
    let mut request = setup("head");
    request.newest = entries.last().map(cursor);

    let client = BoundaryRunner {
        entries: entries.clone(),
        ..Default::default()
    };
    let calls = client.calls.clone();
    let (db, store) = stores();
    let module = Module::new(client, Settings::default(), db, store);
    module.setup(personal.clone(), request).unwrap();
    module.idle_foreground(&personal.session).await.unwrap();
    let made = std::mem::take(&mut *calls.lock().unwrap());
    assert!(!made.is_empty(), "Setup reads the chat");
    assert!(made.iter().all(|call| *call == scope), "{made:?}");
    drop(module);

    // A command can load the chat before the runner sets it up again.
    let client = BoundaryRunner {
        entries,
        ..Default::default()
    };
    let scopes = client.scopes.clone();
    let (db, store) = stores();
    let module = Module::new(client, Settings::default(), db, store);
    let command = async |method: &str, version: Option<&Value>| {
        let mut params = json!({
            "id":"flush","subject":{"kind":"session","session":personal.session},"args":{},
            "caller":{"app":"opencode2","admission":"operator_app"}});
        if let Some(version) = version {
            params["preview_version"] = version.clone();
            params["request_id"] = json!("scoped-flush");
        }
        let body = serde_json::to_vec(&json!({"method":method,"params":params})).unwrap();
        module
            .command_on_personal_chat(crate::user_commands::decode(&body).unwrap().unwrap())
            .await
    };
    let preview = command("commands.preview", None).await.unwrap();
    assert!(scopes.lock().unwrap().is_empty(), "a preview wakes nobody");
    let _ = command("commands.run", Some(&preview["version"])).await;
    assert_eq!(scopes.lock().unwrap().get("scoped").cloned(), scope);
}
