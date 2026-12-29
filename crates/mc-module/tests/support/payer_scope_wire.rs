use super::*;
use cortexkit_role_compaction::read::SessionRef;
use mc_module::child_scopes::{ChildScopes, ChildUse};
use mc_module::client::{Child, Payer};
use mc_module::context_db::ContextDb;
use sha2::{Digest, Sha256};
use subc_client_rs::{HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx};
use subc_protocol::manifest::CapabilityDeclarations;
use subc_protocol::scope::{
    ParentState, ScopeAttributes, ScopeKind, ScopeRecord, ScopeRecordOutcome, ScopeSelector,
    SCOPE_BILLED_TO_PARENT_CAPABILITY, SCOPE_ON_BEHALF_OF_CAPABILITY, SCOPE_WORKDIR_CAPABILITY,
};
use subc_protocol::Principal;

const OWNER: &str = "mc-payer-scope-owner";
pub(super) const PENDING_OWNER: &str = "mc-payer-late-owner";

pub(super) fn billing_manifest() -> ModuleManifest {
    let mut manifest = runner_manifest();
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: [
            SCOPE_BILLED_TO_PARENT_CAPABILITY,
            SCOPE_ON_BEHALF_OF_CAPABILITY,
            SCOPE_WORKDIR_CAPABILITY,
        ]
        .map(str::to_owned)
        .into(),
        requires: Vec::new(),
        must_never_reach: Vec::new(),
    });
    manifest
}

struct ScopeOwner;

#[subc_client_rs::async_trait]
impl ModuleHandler for ScopeOwner {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        panic!("the scope fixture does not serve data-plane requests")
    }
}

async fn connect_owner(fixture: &Fixture) -> (ModuleHandle, tokio::task::JoinHandle<()>) {
    let mut manifest = billing_manifest();
    manifest.module_id = OWNER.into();
    let path = fixture.directory.join("subc-connection.json");
    let (handle, serve) = timeout(
        HANG_GUARD,
        subc_client_rs::serve_with_handle(&path, manifest, ScopeOwner),
    )
    .await
    .unwrap()
    .unwrap();
    (
        handle,
        tokio::spawn(async move {
            let _ = serve.await;
        }),
    )
}

#[tokio::test]
async fn named_child_scopes_resume_after_an_alpha4_sync_on_the_live_daemon() {
    let fixture = Fixture::start(true, Some(OWNER)).await;
    let nonce = read_nonce(fixture.directory.path(), OWNER).await;
    subc_client_rs::retain_launch_nonce_for_hello(nonce.clone()).unwrap();
    let path = fixture.directory.join("payer-scopes.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let root = fixture.directory.path().to_str().unwrap();
    let legacy_bytes = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                [format!("ck_mc_child_scopes:{OWNER}")],
                |row| row.get::<_, String>(0),
            )
        })
        .unwrap()
    };
    let children = ["pj-a", "pj-b"].map(|project| Child {
        session: SessionRef::new(RUNNER, HARNESS, format!("side-chat-{project}")),
        project_root: Some(root.into()),
        payer: Payer::Project(project.into()),
    });
    let (handle, task) = connect_owner(&fixture).await;
    let first = ChildScopes::open(OWNER, &path).unwrap();
    first.install(handle);
    let folder = first.for_child(root).await.unwrap();
    let one = first
        .for_session(&children[0], ChildUse::FirstSend)
        .await
        .unwrap();
    let two = first
        .for_session(&children[1], ChildUse::FirstSend)
        .await
        .unwrap();
    let before = legacy_bytes();
    drop(first);
    task.abort();
    let _ = task.await;

    // ck-mc 1.0.0-alpha4 loads only the folder row and replaces the owner's set.
    let (old, task) = connect_owner(&fixture).await;
    let folders: Vec<ScopeRecord> = serde_json::from_str(&before).unwrap();
    let answer = old.scope_sync(1, folders).await.unwrap();
    assert_eq!(answer.results.len(), 1);
    assert_ne!(answer.results[0].outcome, ScopeRecordOutcome::Refused);
    let ended = old
        .scope_describe(one.owner.clone(), one.scope_ref.clone())
        .await
        .unwrap();
    assert!(
        ended.scope.is_none(),
        "alpha4 omitted the first named scope"
    );
    drop(old);
    task.abort();
    let _ = task.await;

    let (handle, task) = connect_owner(&fixture).await;
    let upgraded = ChildScopes::open(OWNER, &path).unwrap();
    upgraded.install(handle.clone());
    assert_eq!(upgraded.for_child(root).await.unwrap(), folder);
    for (chat, previous) in children.into_iter().zip([one, two]) {
        let next = upgraded.for_session(&chat, ChildUse::Resume).await.unwrap();
        assert_eq!(next.scope_ref, previous.scope_ref);
        assert_eq!(next.scope_epoch, Some(2));
        let described = handle
            .scope_describe(next.owner, next.scope_ref)
            .await
            .unwrap();
        assert_eq!(described.scope_epoch, next.scope_epoch);
        assert!(described.scope.is_some(), "the higher epoch must be live");
    }
    assert_eq!(legacy_bytes(), before);
    exercise_links(&fixture, &path, &upgraded, &handle, &nonce).await;
    task.abort();
    let _ = task.await;
}

fn principal(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

fn parent(scope_ref: &str, epoch: u64, agent: Option<&str>, folder: &str) -> ScopeRecord {
    let kind = if agent.is_some() {
        ScopeKind::Head
    } else {
        ScopeKind::Ephemeral
    };
    ScopeRecord::new(scope_ref, epoch, kind)
        .with_workdir(Some(folder.into()))
        .with_project_id(Some("pj-example".into()))
        .with_attributes(
            ScopeAttributes::new()
                .with_agent_id(agent.map(str::to_owned))
                .with_delegates(agent.is_some()),
        )
        .with_child_owners(vec![principal(OWNER)])
}

async fn open_child(
    fixture: &Fixture,
    nonce: &str,
    child: &Child,
    scope: ScopeSelector,
    send_first: bool,
) -> Result<Value, Value> {
    let mut wire = connect(&fixture.connection).await;
    let reply = client_request(
        &mut wire,
        9,
        ClientControlRequest::RouteOpen {
            busy_refusals: None,
            role_versions: Some(BTreeMap::from([("llm-runner".into(), "v1".into())])),
            target: RouteTarget::ManagementSurface {
                module_id: RUNNER.into(),
            },
            identity: BindIdentity::new(&child.session.harness, &child.session.session),
            consumer_identity: Some(ConsumerIdentity {
                module_id: OWNER.into(),
                launch_nonce: nonce.into(),
            }),
            consumer_capabilities: None,
            admission_facts: None,
            scope: Some(scope),
        },
    )
    .await;
    if reply.header.ty != FrameType::Response {
        return Err(serde_json::from_slice(&reply.body).unwrap());
    }
    if send_first {
        let opened: ClientControlResponse = serde_json::from_slice(&reply.body).unwrap();
        let ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        } = opened
        else {
            panic!("expected a route: {opened:?}");
        };
        let request = json!({"method":"session.send", "params":{"send_id":child.session.session, "text":"Simulated summary"}});
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            route_channel,
            route_epoch,
            11,
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        write_frame(&mut wire, &frame).await.unwrap();
        let mut held = timeout(HANG_GUARD, &mut *fixture.runner.first_call.lock().await)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&held.request).unwrap(),
            request
        );
        held.release().await;
        timeout(HANG_GUARD, async {
            loop {
                let reply = next_frame(&mut wire).await;
                if reply.header.corr == 11 {
                    assert_eq!(
                        reply.header.ty,
                        FrameType::Error,
                        "the mock has no provider"
                    );
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
    let mut binds = fixture.runner.binds.lock().await;
    timeout(HANG_GUARD, async {
        loop {
            let bind = binds.recv().await.unwrap();
            if bind["identity"]["session"] == child.session.session {
                break Ok(bind["scope"].clone());
            }
        }
    })
    .await
    .unwrap()
}

async fn exercise_links(
    fixture: &Fixture,
    path: &Path,
    scopes: &ChildScopes,
    owner: &ModuleHandle,
    nonce: &str,
) {
    let root = fixture.directory.path().to_str().unwrap();
    let f = parent("fonso-chat", 1, Some("agent-example"), root);
    let q = parent("quick-chat", 1, None, root);
    let neighbor = parent("neighbor-chat", 1, Some("agent-neighbor"), root);
    fixture
        .runner
        .sync_scopes(1, vec![f.clone(), q.clone(), neighbor.clone()])
        .await;
    let mut children = Vec::new();
    for (record, name, agent) in [
        (f.clone(), "linked-fonso-summary", Some("agent-example")),
        (q.clone(), "quick-summary", None),
        (neighbor, "neighbor-summary", Some("agent-neighbor")),
    ] {
        let stamp = owner
            .scope_describe(principal(RUNNER), record.scope_ref.clone())
            .await
            .unwrap()
            .scope
            .unwrap();
        let mut payer = mc_module::route::ChatScope::from_stamp(&stamp);
        payer.session_id = Some(record.scope_ref.clone());
        let child = Child {
            session: SessionRef::new(RUNNER, HARNESS, name),
            project_root: Some(root.into()),
            payer: Payer::Chat(payer),
        };
        let selector = scopes
            .for_session_with_billing(&child, ChildUse::FirstSend, true)
            .await
            .unwrap();
        let bind = open_child(
            fixture,
            nonce,
            &child,
            selector.clone(),
            name == "linked-fonso-summary",
        )
        .await
        .unwrap();
        assert_eq!(bind["ref"], selector.scope_ref);
        assert_eq!(bind["billed_to_parent"], true);
        assert_eq!(bind["parent"]["ref"], record.scope_ref);
        assert_eq!(bind["parent_state"], "linked");
        assert_eq!(bind["project_id"], "pj-example");
        assert_eq!(bind["attributes"]["on_behalf_of_agent"].as_str(), agent);
        let record = linked_wire(path, &selector.scope_ref);
        children.push((child, selector, bind, record));
    }
    assert_ne!(children[0].1.scope_ref, children[2].1.scope_ref);
    let (child, selector, _, initial) = &children[0];
    let newer = parent("fonso-chat", 2, Some("agent-example"), root);
    fixture.runner.sync_scopes(2, vec![newer, q.clone()]).await;
    // Nothing calls the scope registry while the run is out. Only its watch
    // can bring the new parent epoch to the daemon.
    timeout(HANG_GUARD, async {
        loop {
            let stamp = owner
                .scope_describe(selector.owner.clone(), selector.scope_ref.clone())
                .await
                .unwrap()
                .scope
                .unwrap();
            if stamp
                .parent
                .as_ref()
                .is_some_and(|parent| parent.scope_epoch == 2)
            {
                assert_eq!(stamp.parent_state, Some(ParentState::Linked));
                assert_eq!(stamp.scope_epoch, 1);
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the active child's watcher publishes the new epoch");

    fixture.runner.sync_scopes(3, vec![q.clone()]).await;
    let ended = open_child(fixture, nonce, child, selector.clone(), false)
        .await
        .unwrap_err();
    assert_eq!(ended["code"], "scope_parent_ended");
    let restored = ChildScopes::open(OWNER, path).unwrap();
    // Open from the store without publishing: the previous daemon owner is
    // still live on the same connection in this fixture.
    assert!(restored.is_linked(&child.session).await.unwrap());
    assert!(!restored.service_links());

    let returned = parent("restored-fonso-chat", 1, Some("agent-example"), root);
    fixture
        .runner
        .sync_scopes(4, vec![returned, q.clone()])
        .await;
    let stamp = owner
        .scope_describe(principal(RUNNER), "restored-fonso-chat".into())
        .await
        .unwrap()
        .scope
        .unwrap();
    let parent_session = SessionRef::new(RUNNER, HARNESS, "fonso-chat");
    scopes
        .note_chat_scope(
            &parent_session,
            &mc_module::route::ChatScope::from_stamp(&stamp),
        )
        .await;
    let reopened = scopes.for_session(child, ChildUse::Resume).await.unwrap();
    assert_eq!(&reopened, selector);
    let bind = open_child(fixture, nonce, child, reopened, false)
        .await
        .unwrap();
    assert_eq!(bind["parent"]["ref"], "restored-fonso-chat");
    assert_eq!(bind["scope_epoch"], 1);

    fixture
        .runner
        .sync_scopes(
            5,
            vec![
                parent("restored-fonso-chat", 2, Some("agent-other"), root),
                q.clone(),
            ],
        )
        .await;
    scopes.forget_sync().await;
    let refusal = scopes
        .for_session(child, ChildUse::Resume)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "scope_billing_identity_changed");
    let mut next = child.clone();
    next.session.session = "linked-next-summary".into();
    let stamp = owner
        .scope_describe(principal(RUNNER), "restored-fonso-chat".into())
        .await
        .unwrap()
        .scope
        .unwrap();
    let mut payer = mc_module::route::ChatScope::from_stamp(&stamp);
    payer.session_id = Some(parent_session.session);
    next.payer = Payer::Chat(payer);
    let fresh = scopes
        .for_session_with_billing(&next, ChildUse::FirstSend, true)
        .await
        .unwrap();
    assert_ne!(fresh.scope_ref, selector.scope_ref);
    let bind = open_child(fixture, nonce, &next, fresh, false)
        .await
        .unwrap();
    assert_eq!(bind["attributes"]["on_behalf_of_agent"], "agent-other");

    let no_group = Child {
        session: SessionRef::new(RUNNER, HARNESS, "old-runner"),
        ..next.clone()
    };
    let ordinary = scopes
        .for_session_with_billing(&no_group, ChildUse::FirstSend, false)
        .await
        .unwrap();
    let bind = open_child(fixture, nonce, &no_group, ordinary, false)
        .await
        .unwrap();
    assert!(bind.get("billed_to_parent").is_none());
    assert!(bind["attributes"]["on_behalf_of_agent"].is_null());

    let nightly = Child {
        session: SessionRef::new(RUNNER, HARNESS, "project-nightly"),
        payer: Payer::Project("pj-nightly".into()),
        ..next.clone()
    };
    let nightly_selector = scopes
        .for_session_with_billing(&nightly, ChildUse::FirstSend, true)
        .await
        .unwrap();
    let nightly_bind = open_child(fixture, nonce, &nightly, nightly_selector.clone(), false)
        .await
        .unwrap();
    assert!(nightly_bind.get("billed_to_parent").is_none());
    assert_eq!(nightly_bind["project_id"], "pj-nightly");

    // Exercise the service's refusal itself, after ck-mc's own requests.
    // ck-mc has ended the first child's scope, so the refusal needs one that
    // is still open when its parent comes back with another payer.
    let mut pending_wire =
        initial
            .clone()
            .with_parent(Some(subc_protocol::scope::ScopeParent::new(
                principal(PENDING_OWNER),
                "late",
                1,
            )));
    pending_wire.scope_ref = "pending-linked-summary".into();
    let mut repointed = initial.clone();
    repointed.scope_ref = "repointed-linked-summary".into();
    let repointed = |epoch| {
        repointed
            .clone()
            .with_parent(Some(subc_protocol::scope::ScopeParent::new(
                principal(RUNNER),
                "restored-fonso-chat",
                epoch,
            )))
    };
    let answer = owner
        .scope_apply(
            1_000_000,
            vec![pending_wire.clone(), repointed(2)],
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(answer.results[0].parent_state, Some(ParentState::Pending));
    assert_eq!(answer.results[1].parent_state, Some(ParentState::Linked));
    let first_payer = parent("restored-fonso-chat", 3, Some("agent-example"), root);
    fixture
        .runner
        .sync_scopes(6, vec![first_payer, q.clone()])
        .await;
    let answer = owner
        .scope_apply(1_000_001, vec![repointed(3)], Vec::new())
        .await
        .unwrap();
    let refusal = &answer.results[0];
    assert_eq!(refusal.outcome, ScopeRecordOutcome::Refused);
    assert_eq!(
        refusal.code.as_deref(),
        Some("scope_billing_identity_changed")
    );
    let pending_selector = ScopeSelector::new(principal(OWNER), &pending_wire.scope_ref, Some(1));
    let pending = open_child(fixture, nonce, &next, pending_selector, false)
        .await
        .unwrap_err();
    assert_eq!(pending["code"], "scope_parent_pending");
    let mut refused = serde_json::to_value(refusal).unwrap();
    refused.as_object_mut().unwrap().remove("version");
    refused["ref"] = json!("mc-child-chat-linked-fonso-summary");

    let (_, _, quick_bind, quick_wire) = &children[1];
    let named_ref = "mc-child-chat-linked-fonso-summary";
    let quick_ref = "mc-child-chat-quick-summary";
    compare_scope_samples(
        BTreeMap::from([
            (
                "linked-fonso-summary.json",
                json!({
                    "record": normalize(initial, named_ref),
                    "answers": {
                        "linked": normalize(&children[0].2, named_ref),
                        "pending": pending,
                        "ended": ended,
                        "refused_repoint": refused,
                    }
                }),
            ),
            (
                "quick-summary.json",
                json!({
                    "record": normalize(quick_wire, quick_ref),
                    "answers": { "linked": normalize(quick_bind, quick_ref) }
                }),
            ),
        ]),
        path,
        &nightly_selector,
    );
}

fn durable_records(path: &Path, prefix: &str) -> Value {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let raw: String = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [format!("{prefix}{OWNER}")],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn linked_wire(path: &Path, scope_ref: &str) -> ScopeRecord {
    let links = durable_records(path, "ck_mc_child_scope_links:");
    let pair = links
        .as_array()
        .unwrap()
        .iter()
        .find(|pair| pair[0]["ref"] == scope_ref)
        .unwrap();
    serde_json::from_value(pair[0].clone()).unwrap()
}

fn normalize(wire: &impl serde::Serialize, scope_ref: &str) -> Value {
    let mut wire = serde_json::to_value(wire).unwrap();
    wire["ref"] = json!(scope_ref);
    wire["workdir"] = json!("/work/examples");
    wire
}

fn compare_scope_samples(mut samples: BTreeMap<&str, Value>, path: &Path, nightly: &ScopeSelector) {
    let ordinary = durable_records(path, "ck_mc_child_scope_bindings:");
    let wire = ordinary[0]
        .as_array()
        .unwrap()
        .iter()
        .find(|wire| wire["ref"] == nightly.scope_ref)
        .unwrap();
    samples.insert(
        "project-nightly.json",
        normalize(wire, "mc-child-project-id-project-nightly"),
    );
    let output = std::env::var_os("MC_UPDATE_CHILD_SCOPE_SAMPLES").map(PathBuf::from);
    let expected = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-child-scopes-v1");
    if let Some(output) = &output {
        fs::create_dir_all(output).unwrap();
    }
    let mut sums = String::new();
    for (name, value) in samples {
        let bytes = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes.as_bytes())));
        if let Some(output) = &output {
            fs::write(output.join(name), &bytes).unwrap();
        } else {
            assert_eq!(
                fs::read(expected.join(name)).unwrap(),
                bytes.as_bytes(),
                "{name}"
            );
        }
    }
    if let Some(output) = output {
        fs::write(output.join("SHA256SUMS"), sums).unwrap();
    } else {
        assert_eq!(
            fs::read(expected.join("SHA256SUMS")).unwrap(),
            sums.as_bytes()
        );
    }
}
