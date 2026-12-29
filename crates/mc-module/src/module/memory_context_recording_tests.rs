use std::sync::Mutex;

use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, View};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::{report::ReportRequest, select::*};
use serde_json::json;

use super::*;
use crate::client::{Child, ClientError, EntorhinalRefusal};
use crate::memory_profile::fetch::PackRef;
use crate::memory_profile::pack_fixtures::Built;
use crate::route::Project;

pub(super) const PROJECT: &str = "pj-retry";
const AGENT: &str = "agent_0000000000000002";

const TEAM: &str = "wk-fleet-head";
const NO_PROJECT: &str =
    "Error: Could not resolve project identity for memory action: the session has no project.";

fn fleet(role: &str, project: Option<&str>) -> Value {
    let mut entry =
        json!({"agentId": AGENT, "role": role, "workspace": {"id": TEAM, "name": "Fleet"}});
    if let Some(project) = project {
        entry["project"] = json!({"id": project});
    }
    json!({"result": {"unchanged":false, "agents":[entry]}})
}

/// The first view a harness switch makes needs the workspace that only a
/// Setup reads from the fleet: the stored context doesn't hold it.
#[tokio::test]
async fn a_workspace_heads_stored_memories_come_with_its_workspace() {
    let mut fixture = Fixture::new(Reply::NoPin);
    fixture.route.project = None;
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    let module = fixture.start();
    fixture.setup(&module).await;
    let chat = &fixture.route.session;
    let store = module.inner.store.as_ref().unwrap();
    assert!(store.memory_context(chat).unwrap().workspace_head.is_none());
    let head = module
        .memories_of(chat)
        .await
        .unwrap()
        .unwrap()
        .workspace_head;
    let head = head.expect("the fleet says where it belongs");
    assert_eq!(
        (head.agent.as_str(), head.workspace.as_str()),
        (AGENT, TEAM)
    );
    // The agent became a project's meanwhile: it is no workspace head.
    fixture.client.0.lock().unwrap().fleet = Some(fleet("head", Some(PROJECT)));
    let head = module
        .memories_of(chat)
        .await
        .unwrap()
        .unwrap()
        .workspace_head;
    assert!(head.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_stored_chat_does_not_ask_for_a_gone_agents_workspace() {
    let mut fixture = Fixture::new(Reply::Gone);
    fixture.route.project = None;
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    let module = fixture.start();
    fixture.setup(&module).await;
    let chat = &fixture.route.session;
    let stored = module
        .inner
        .store
        .as_ref()
        .unwrap()
        .memory_context(chat)
        .unwrap();
    assert!(
        stored.agent_gone,
        "Setup must have recorded the agent as gone"
    );
    let fleet_reads = fixture.client.0.lock().unwrap().fleet_reads;

    // Even if the fleet still lists the agent, a move must not grant its memories.
    assert!(
        module
            .memories_of(chat)
            .await
            .unwrap()
            .unwrap()
            .workspace_head
            .is_none(),
        "a gone agent got its workspace back for the move"
    );
    assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, fleet_reads);
}

#[tokio::test]
async fn workspace_head_placement_is_not_inferred_from_its_folder() {
    let mut fixture = Fixture::new(Reply::NoPin);
    // The identical folder reports a project throughout. A fleet response,
    // not that folder, decides when this agent gets its own memory.
    fixture.route.project = None;
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(
        fixture.write(&module).await,
        Err(ModuleError::Tool(NO_PROJECT.into()))
    );
    assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 1);

    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    fixture.setup(&module).await;
    fixture.setup(&module).await;
    assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 3);
    assert_eq!(
        fixture.write(&module).await.unwrap(),
        "Saved memory [ID: 1] in PROJECT_RULES."
    );
    let row = module
        .inner
        .db
        .as_ref()
        .unwrap()
        .with_connection(|db| {
            db.query_row(
                "SELECT level, owner_id, source_project_id FROM memories WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
        })
        .unwrap();
    assert_eq!(row, ("agent".into(), AGENT.into(), None));
}

#[tokio::test]
async fn workspace_head_project_and_plain_chats_keep_their_own_memory_scope() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let db = module.inner.db.as_ref().unwrap();
    db.with_connection(|db| {
        db.execute("INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
             first_seen_at, created_at, updated_at, last_seen_at) VALUES
             (90, 'agent', ?1, 'swe:architecture', 'ARCHITECTURE', 'Do not show the hidden hatch.', 'hatch', 1, 1, 1, 1)", [AGENT])
    }).unwrap();
    // The daemon's project stamp prevents an agent-memory grant, even when
    // the fleet reports a workspace head for the agent.
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    fixture.setup(&module).await;
    let answer = module
        .tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"get", "ids":[90]}),
        )
        .await
        .unwrap();
    assert_eq!(answer, "id 90: not found or not visible from this project");
    assert!(!fixture
        .views()
        .iter()
        .any(|view| view.to_string().contains("hidden hatch")));
    assert_eq!(
        fixture.write(&module).await.unwrap(),
        "Saved memory [ID: 91] in PROJECT_RULES."
    );
    let owner = db
        .with_connection(|db| crate::memory_levels::owner_of(db, 91))
        .unwrap();
    assert_eq!(
        (owner.kind.as_str(), owner.id.as_str()),
        ("project", PROJECT)
    );

    let mut plain = fixture.route.clone();
    plain.session = SessionRef::new("runner", "mock", "plain");
    plain.project = None;
    plain.agent_id = None;
    fixture.setup_route(&module, &plain).await;
    let refused = module
        .tool(
            &plain,
            "ctx_memory",
            json!({"action":"write", "category":"PROJECT_RULES", "content":"not learned"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, ModuleError::Tool(NO_PROJECT.into()));
    assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 0);
}

/// ck-mc restarts under a running chat: its next memory call can come before
/// the runner sets the chat up again.
#[tokio::test]
async fn workspace_head_memory_calls_work_after_a_restart_before_the_next_setup() {
    let mut fixture = Fixture::new(Reply::NoProject);
    fixture.route.project = None;
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    let module = fixture.start();
    fixture.setup(&module).await;
    drop(module);

    let module = fixture.start();
    let write = |content: &str| {
        module.tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"write", "category":"PROJECT_RULES", "content":content}),
        )
    };
    write("Review every deployment.").await.unwrap();
    let reads = fixture.client.0.lock().unwrap().fleet_reads;
    write("Write the release notes first.").await.unwrap();
    assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, reads);
    let owners: Vec<(String, String)> = module
        .inner
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.prepare("SELECT level, owner_id FROM memories ORDER BY id")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(owners, vec![("agent".to_owned(), AGENT.to_owned()); 2]);

    // The agent has left the fleet meanwhile: the stored context gives it nothing.
    drop(module);
    fixture.client.0.lock().unwrap().fleet = Some(json!({"result":{"agents":[]}}));
    let module = fixture.start();
    let refused = module
        .tool(
            &fixture.route,
            "ctx_memory",
            json!({"action":"write", "category":"PROJECT_RULES", "content":"not learned"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, ModuleError::Tool(NO_PROJECT.into()));
}

#[tokio::test]
async fn workspace_head_setup_rebuilds_for_moves_and_failed_fleet_reads() {
    const MOVED: &str = "wk-moved";
    let mut moved = fleet("workspace_head", None);
    moved["result"]["agents"][0]["workspace"]["id"] = json!(MOVED);
    for (case, reply, workspace) in [
        ("workspace move", Some(moved), Some(MOVED)),
        (
            "project move without a stamp",
            Some(fleet("head", Some("pj-later"))),
            None,
        ),
        (
            "left the fleet",
            Some(json!({"result":{"agents":[]}})),
            None,
        ),
        ("read failed", None, None),
    ] {
        let mut fixture = Fixture::new(Reply::NoProject);
        fixture.route.project = None;
        fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
        let module = fixture.start();
        let db = module.inner.db.as_ref().unwrap();
        db.with_connection(|db| db.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at) VALUES
            (10,'workspace',?1,'swe:constraints','CONSTRAINTS','Old workspace release rule.','old',1,1,1,1),
            (11,'workspace',?2,'swe:constraints','CONSTRAINTS','New workspace release rule.','new',1,1,1,1),
            (12,'agent',?3,'swe:constraints','CONSTRAINTS','Private agent release rule.','private',1,1,1,1)", rusqlite::params![TEAM, MOVED, AGENT])).unwrap();
        fixture.setup(&module).await;
        let views = fixture.views();
        let first = &views.last().unwrap()["view"];
        let wire = first.to_string();
        assert!(wire.contains("Old workspace release rule"), "{wire}");
        assert!(wire.contains("Private agent release rule"), "{wire}");
        assert!(!wire.contains("New workspace release rule"), "{wire}");

        fixture.client.0.lock().unwrap().fleet = reply;
        let first: View = serde_json::from_value(first.clone()).unwrap();
        fixture
            .setup_as(&module, &fixture.route, "head", Some(&first))
            .await;
        assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 2, "{case}");
        let updated = fixture.views();
        let replacements = &updated[views.len()..];
        assert_eq!(replacements.len(), 1, "{case}: {replacements:?}");
        let wire = replacements[0].to_string();
        assert!(
            !wire.contains("Old workspace release rule"),
            "{case}: {wire}"
        );
        assert_eq!(
            wire.contains("New workspace release rule"),
            workspace.is_some(),
            "{case}: {wire}"
        );
        assert_eq!(
            wire.contains("Private agent release rule"),
            workspace.is_some(),
            "{case}: {wire}"
        );

        if let Some(workspace) = workspace {
            module.tool(&fixture.route, "ctx_memory", json!({"action":"write","level":"workspace","category":"CONSTRAINTS","content":"Ship with two approvals."})).await.unwrap();
            let owner = db
                .with_connection(|db| crate::memory_levels::owner_of(db, 13))
                .unwrap();
            assert_eq!(
                (owner.kind.as_str(), owner.id.as_str()),
                ("workspace", workspace)
            );
        } else {
            assert_eq!(
                fixture.write(&module).await,
                Err(ModuleError::Tool(NO_PROJECT.into())),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn workspace_head_fleet_checks_project_and_role_independently() {
    for reply in [fleet("workspace_head", Some(PROJECT)), fleet("head", None)] {
        let mut fixture = Fixture::new(Reply::NoProject);
        fixture.route.project = None;
        fixture.client.0.lock().unwrap().fleet = Some(reply);
        let module = fixture.start();
        fixture.setup(&module).await;
        assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 1);
        assert_eq!(
            fixture.write(&module).await,
            Err(ModuleError::Tool(NO_PROJECT.into()))
        );
    }
}

#[tokio::test]
async fn workspace_head_fleet_is_not_read_by_project_heads_workers_or_readers() {
    let capture = crate::test_log::capture();
    for (preset, stamped) in [("head", true), ("worker", false), ("reader", false)] {
        let mut fixture = Fixture::new(Reply::NoPin);
        if !stamped {
            fixture.route.project = None;
        }
        let module = fixture.start();
        fixture
            .setup_as(&module, &fixture.route, preset, None)
            .await;
        assert_eq!(fixture.client.0.lock().unwrap().fleet_reads, 0, "{preset}");
    }
    assert!(!capture
        .text()
        .contains("workspace-head memory is unavailable until Setup retries"));
}

#[tokio::test(start_paused = true)]
async fn workspace_head_fleet_cannot_displace_a_stamped_project_pack() {
    let fixture = Fixture::new(Reply::NoPin);
    let pack = crate::memory_profile::pack_fixtures::legal(|manifest| {
        manifest["body"]["role"] = json!("project");
    });
    fixture.record(record(&pack.pack, true));
    let expected = pack.pack.id.name.clone();
    fixture.serve(pack);
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    let module = fixture.start();
    fixture.setup(&module).await;
    let context: crate::memory_profile::MemoryContext =
        serde_json::from_str(&fixture.row().1).unwrap();
    assert_eq!(context.profile.name.as_deref(), Some(expected.as_str()));
    assert_eq!(context.profile.state, "resolved");
}

#[tokio::test]
async fn workspace_head_reserved_project_ids_fail_closed_for_memory() {
    let mut fixture = Fixture::new(Reply::NoPin);
    let key = crate::memory_levels::agent_staging_key(AGENT);
    fixture.route.project.as_mut().unwrap().id = key.clone();
    let mut registered = Reply::NoPin.project().unwrap();
    registered["result"]["project_id"] = json!(key);
    fixture.project_reply(registered);
    fixture.client.0.lock().unwrap().fleet = Some(fleet("head", Some(&key)));
    let module = fixture.start();
    fixture.setup(&module).await;
    let refusal = fixture.write(&module).await.unwrap_err();
    assert_eq!(
        refusal,
        ModuleError::Tool(
            "Error: This project's id uses the reserved agent memory namespace.".into()
        )
    );
    let count = module
        .inner
        .db
        .as_ref()
        .unwrap()
        .with_connection(|db| {
            db.query_row("SELECT count(*) FROM memories", [], |row| {
                row.get::<_, i64>(0)
            })
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn workspace_head_tools_use_only_the_agent_and_workspace_owners() {
    let mut fixture = Fixture::new(Reply::NoPin);
    fixture.route.project = None;
    fixture.client.0.lock().unwrap().fleet = Some(fleet("workspace_head", None));
    let module = fixture.start();
    fixture.setup(&module).await;
    let call = |input| module.tool(&fixture.route, "ctx_memory", input);
    call(json!({"action":"write", "category":"CONSTRAINTS", "content":"Calendar milestones belong to this Alfonso."})).await.unwrap();
    call(json!({"action":"write", "category":"CONSTRAINTS", "content":"Calendar handoff has a second owner."})).await.unwrap();
    call(json!({"action":"write", "level":"workspace", "category":"CONSTRAINTS", "content":"Calendar releases need approval."})).await.unwrap();
    let global = call(json!({"action":"write", "level":"global", "category":"CONSTRAINTS", "content":"The person wants a calendar reminder."})).await.unwrap();
    assert!(global.contains("passed to that review"));
    for (action, ids) in [("keep", json!([1])), ("accept", json!([1, 1]))] {
        let refusal = call(json!({"action":action, "ids":ids, "content":""}))
            .await
            .unwrap_err();
        assert_eq!(
            refusal,
            ModuleError::Tool("Error: This session has no keeper project.".into())
        );
    }
    let db = module.inner.db.as_ref().unwrap();
    db.with_connection(|db| db.execute_batch("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (41,'project','pj-member','swe:constraints','CONSTRAINTS','Calendar private to a member project.','p41',1,1,1,1),
        (42,'agent','agent_0000000000000050','swe:constraints','CONSTRAINTS','Calendar private to a peer Alfonso.','p42',1,1,1,1);" )).unwrap();
    let answers = module
        .tool(
            &fixture.route,
            "ctx_search",
            json!({"query":"Calendar", "sources":["memory"]}),
        )
        .await
        .unwrap();
    assert!(answers.contains("Calendar milestones"), "{answers}");
    assert!(answers.contains("Calendar releases"), "{answers}");
    assert!(!answers.contains("Calendar private"), "{answers}");
    let missing = call(json!({"action":"get", "ids":[1,3,41,42]}))
        .await
        .unwrap();
    assert!(
        missing.contains("Calendar milestones") && missing.contains("Calendar releases"),
        "{missing}"
    );
    assert!(!missing.contains("Calendar private"), "{missing}");
    assert!(call(json!({"action":"archive", "ids":[42]})).await.is_err());
    call(json!({"action":"update", "ids":[1], "content":"Calendar milestones must be checked weekly."})).await.unwrap();
    let merged = call(
        json!({"action":"merge", "ids":[1,2], "content":"Review the calendar handoff weekly."}),
    )
    .await
    .unwrap();
    let canonical = db.with_connection(|db| db.query_row("SELECT id FROM memories WHERE content = 'Review the calendar handoff weekly.' AND level = 'agent' AND owner_id = ?1", [AGENT], |row| row.get::<_, i64>(0))).unwrap();
    assert!(merged.contains(&format!("[ID: {canonical}]")), "{merged}");
    call(json!({"action":"archive", "ids":[canonical]}))
        .await
        .unwrap();
    let (own, shared, observations) = db
        .with_connection(|db| {
            db.query_row(
                "SELECT (SELECT status FROM memories WHERE id=?1),
                (SELECT owner_id FROM memories WHERE id=3 AND level='workspace'),
                (SELECT count(*) FROM memory_observations)",
                [canonical],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
        })
        .unwrap();
    assert_eq!(
        (own.as_str(), shared.as_str(), observations),
        ("archived", TEAM, 1)
    );
    let captured = db.with_connection(|db| {
        db.prepare("SELECT m.id FROM replica_outbox r JOIN memories m ON r.local_id = m.id
                    WHERE r.kind = 'memory' AND m.level = 'agent' AND m.owner_id = ?1 ORDER BY m.id")
            .unwrap().query_map([AGENT], |row| row.get::<_, i64>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    });
    assert_eq!(captured, [1, 2, canonical]);
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Reply {
    Unavailable,
    ProjectMissing,
    SessionBusy,
    Compiled,
    NoPin,
    NoProject,
    Gone,
}

impl Reply {
    pub(super) fn project(self) -> Option<Value> {
        if matches!(self, Self::ProjectMissing) {
            return None;
        }
        let rows: Vec<Value> = serde_json::from_str(include_str!(
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
        ))
        .unwrap();
        if matches!(self, Self::NoProject) {
            return Some(rows[3]["reply"].clone());
        }
        let mut reply = rows[2]["reply"].clone();
        reply["result"]["project_id"] = json!(PROJECT);
        if matches!(self, Self::Unavailable | Self::Compiled) {
            let pack = if matches!(self, Self::Compiled) {
                crate::memory_profile::pack_fixtures::compiled(1)
            } else {
                crate::memory_profile::pack_fixtures::legal(|_| {}).pack
            };
            reply["result"]["project_pack"] = record(&pack, matches!(self, Self::Compiled));
        }
        Some(reply)
    }

    fn session(self) -> Value {
        if matches!(self, Self::Gone) {
            let rows: Vec<Value> = serde_json::from_str(include_str!(
                "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session-populated.json"
            ))
            .unwrap();
            return rows[1]["reply"].clone();
        }
        if matches!(self, Self::SessionBusy) {
            return json!({"code":"busy","message":"retry shortly"});
        }
        let rows: Vec<Value> = serde_json::from_str(include_str!(
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session.json"
        ))
        .unwrap();
        if matches!(self, Self::NoPin | Self::NoProject) {
            return rows[1]["reply"].clone();
        }
        let mut reply = rows[0]["reply"].clone();
        if matches!(self, Self::Compiled) {
            let pack = crate::memory_profile::bundled_pack_inventory()
                .into_iter()
                .find(|pack| pack.name == "@cortexkit/memory-swe")
                .unwrap();
            let pin = &mut reply["result"]["pins"][0];
            pin["name"] = json!(pack.name);
            pin["version"] = json!(pack.version);
            pin["manifest_sha256"] = json!(pack.manifest_sha256);
        }
        reply
    }
}

struct Wire {
    reply: Reply,
    project_reply: Option<Value>,
    folder_replies: std::collections::BTreeMap<String, Option<Value>>,
    session_reply: Option<Value>,
    agent_reads: Vec<String>,
    fleet: Option<Value>,
    fleet_reads: usize,
    projects: usize,
    folder_reads: Vec<String>,
    registry: Option<Value>,
    registry_reads: usize,
    workspace: Option<Value>,
    views: Vec<Value>,
    archives: Vec<Built>,
    catalog_reads: usize,
    hold_catalog: Option<Arc<tokio::sync::Semaphore>>,
}

#[derive(Clone)]
pub(super) struct Client(Arc<Mutex<Wire>>);

impl RunnerClient for Client {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(vec![], Head::new()))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0.lock().unwrap().views.push(json!(request));
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::default())
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no reminders in an empty transcript"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("an empty transcript does not start a child")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("an empty transcript does not start a child")
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let mut wire = self.0.lock().unwrap();
        let reply = match request["method"].as_str().unwrap() {
            "context.project" => {
                wire.projects += 1;
                let folder = request["params"]["folder"].as_str().unwrap();
                wire.folder_reads.push(folder.to_owned());
                match wire.folder_replies.get(folder) {
                    Some(reply) => reply.clone()?,
                    None => wire
                        .project_reply
                        .clone()
                        .or_else(|| wire.reply.project())?,
                }
            }
            "context.session" => {
                let agent = request["params"]["agent_id"].as_str().unwrap();
                wire.agent_reads.push(agent.to_owned());
                let mut reply = wire
                    .session_reply
                    .clone()
                    .unwrap_or_else(|| wire.reply.session());
                if let Some(result) = reply.get_mut("result") {
                    result["agent"]["agent_id"] = json!(agent);
                }
                reply
            }
            "agent.fleet_identity" => {
                assert_eq!(request["params"], json!({}));
                wire.fleet_reads += 1;
                wire.fleet.clone()?
            }
            "enumerate" if request["params"] == json!({}) => {
                wire.registry_reads += 1;
                wire.registry.clone()?
            }
            "enumerate" => wire.workspace.clone()?,
            _ => return None,
        };
        Some(Ok(serde_json::to_vec(&reply).unwrap()))
    }

    async fn catalog_call(&self, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        use base64::Engine as _;
        let request: Value = serde_json::from_slice(&body).unwrap();
        if request["method"] == "catalog.install_generation" {
            assert_eq!(request["params"], json!({}));
            return Some(Ok(br#"{"result":{"active":null,"ready":[]}}"#.to_vec()));
        }
        assert_eq!(request["method"], "catalog.read_member");
        let (bytes, hold) = {
            let mut wire = self.0.lock().unwrap();
            wire.catalog_reads += 1;
            let archive = request["params"]["archive_sha256"].as_str().unwrap();
            let path = request["params"]["path"].as_str().unwrap();
            let bytes = wire
                .archives
                .iter()
                .find(|pack| pack.pack.archive_sha256 == archive)
                .and_then(|pack| pack.files.get(path))
                .cloned();
            (bytes, wire.hold_catalog.clone())
        };
        if let Some(hold) = hold {
            let _ = hold.acquire().await;
        }
        let Some(bytes) = bytes else {
            return Some(Err(EntorhinalRefusal {
                code: "member_not_found".into(),
                message: "absent".into(),
                detail: None,
            }));
        };
        Some(Ok(serde_json::to_vec(&json!({"result": {
            "bytes":base64::engine::general_purpose::STANDARD.encode(&bytes),
            "offset":0,"total":bytes.len()
        }}))
        .unwrap()))
    }
}

impl Router for Client {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, crate::routing::RouteError> {
        unreachable!("an empty transcript does not route a child")
    }

    async fn report(&self, _: ReportRequest) {}
}

pub(super) struct Fixture {
    pub(super) dir: tempfile::TempDir,
    pub(super) route: Route,
    client: Client,
}

impl Fixture {
    pub(super) fn new(reply: Reply) -> Self {
        let dir = tempfile::tempdir().unwrap();
        drop(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let folder = dir.path().to_str().unwrap().to_owned();
        let route = Route {
            session: SessionRef::new("runner", "mock", "retry"),
            project: Some(Project {
                id: PROJECT.into(),
                root: folder.clone(),
            }),
            workdir: Some(folder),
            paying_agent: None,
            chat_scope: None,
            agent_id: Some(AGENT.into()),
        };
        let client = Client(Arc::new(Mutex::new(Wire {
            reply,
            project_reply: None,
            folder_replies: Default::default(),
            session_reply: None,
            projects: 0,
            folder_reads: Vec::new(),
            registry: None,
            registry_reads: 0,
            workspace: None,
            agent_reads: Vec::new(),
            fleet: None,
            fleet_reads: 0,
            views: Vec::new(),
            archives: Vec::new(),
            catalog_reads: 0,
            hold_catalog: None,
        })));
        Self { dir, route, client }
    }

    pub(super) fn start(&self) -> Module<Client> {
        Module::new(
            self.client.clone(),
            Settings::default(),
            Some(ContextDb::open(&self.dir.path().join("context.db")).unwrap()),
            Some(Store::open(&self.dir.path().join("sessions.db")).unwrap()),
        )
    }

    pub(super) fn reads(&self) -> (usize, usize) {
        let wire = self.client.0.lock().unwrap();
        (wire.projects, wire.agent_reads.len())
    }

    pub(super) fn folder_reads(&self) -> Vec<String> {
        self.client.0.lock().unwrap().folder_reads.clone()
    }

    pub(super) fn registry(&self, reply: Value) {
        self.client.0.lock().unwrap().registry = Some(reply);
    }

    pub(super) fn registry_reads(&self) -> usize {
        self.client.0.lock().unwrap().registry_reads
    }

    pub(super) fn workspace(&self, reply: Value) {
        self.client.0.lock().unwrap().workspace = Some(reply);
    }

    pub(super) fn agent_reads(&self) -> Vec<String> {
        self.client.0.lock().unwrap().agent_reads.clone()
    }

    pub(super) fn reply(&self, reply: Reply) {
        self.client.0.lock().unwrap().reply = reply;
    }

    pub(super) fn project_reply(&self, reply: Value) {
        self.client.0.lock().unwrap().project_reply = Some(reply);
    }

    pub(super) fn folder_reply(&self, folder: &str, reply: Option<Value>) {
        self.client
            .0
            .lock()
            .unwrap()
            .folder_replies
            .insert(folder.into(), reply);
    }

    pub(super) fn clear_folder_reply(&self, folder: &str) {
        self.client.0.lock().unwrap().folder_replies.remove(folder);
    }

    pub(super) fn agent_home_pack(&self, pack: Value) {
        let mut reply = Reply::NoPin.session();
        reply["result"]["project_pack"] = pack;
        self.client.0.lock().unwrap().session_reply = Some(reply);
    }

    pub(super) fn record(&self, value: Value) {
        let mut reply = Reply::NoPin.project().unwrap();
        reply["result"]["project_pack"] = value;
        self.project_reply(reply);
    }

    pub(super) fn registry_generation(&self, generation: u64) {
        self.client
            .0
            .lock()
            .unwrap()
            .project_reply
            .as_mut()
            .unwrap()["result"]["stamp"]["generation"] = json!(generation);
    }

    pub(super) fn serve(&self, built: Built) {
        self.client.0.lock().unwrap().archives.push(built);
    }

    pub(super) fn stop_serving(&self) {
        self.client.0.lock().unwrap().archives.clear();
    }

    pub(super) fn hold_catalog(&self) -> Arc<tokio::sync::Semaphore> {
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        self.client.0.lock().unwrap().hold_catalog = Some(hold.clone());
        hold
    }

    pub(super) fn catalog_reads(&self) -> usize {
        self.client.0.lock().unwrap().catalog_reads
    }

    pub(super) fn views(&self) -> Vec<Value> {
        self.client.0.lock().unwrap().views.clone()
    }

    pub(super) async fn setup(&self, module: &Module<Client>) -> SetupAnswer {
        self.setup_route(module, &self.route).await
    }

    pub(super) async fn setup_route(&self, module: &Module<Client>, route: &Route) -> SetupAnswer {
        self.setup_as(module, route, "head", None).await
    }

    async fn setup_as(
        &self,
        module: &Module<Client>,
        route: &Route,
        preset: &str,
        applied: Option<&View>,
    ) -> SetupAnswer {
        let mut request = SetupRequest::new(
            preset,
            ModelRef::new("test", "model"),
            100_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        request.applied_view = applied.map(View::applied);
        let setup = module.setup(route.clone(), request).unwrap();
        module.idle_foreground(&route.session).await.unwrap();
        setup
    }

    pub(super) fn row(&self) -> (i64, String) {
        rusqlite::Connection::open(self.dir.path().join("sessions.db"))
            .unwrap()
            .query_row(
                "SELECT rowid, context FROM memory_contexts WHERE session = ?1",
                [&self.route.session.session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    pub(super) async fn write(&self, module: &Module<Client>) -> Result<String, ModuleError> {
        module
            .tool(
                &self.route,
                "ctx_memory",
                json!({"action":"write","category":"PROJECT_RULES","content":"Use the test runner for checks."}),
            )
            .await
    }
}

pub(super) fn pack_identity(pack: &PackRef) -> Value {
    let scope = pack.id.name.split('/').next().unwrap();
    let publisher = if scope == "@cortexkit" {
        json!({"scope":scope,"first_party":true})
    } else {
        json!({"scope":scope})
    };
    json!({"name":pack.id.name,"version":pack.id.version,"manifest_sha256":pack.id.manifest_sha256,
        "archive_sha256":pack.archive_sha256,"publisher_fingerprint":"a".repeat(64),"publisher":publisher})
}

pub(super) fn record(pack: &PackRef, local: bool) -> Value {
    json!({"state":"set","project_id":PROJECT,"pack":pack_identity(pack),"local":local,
        "dependencies":[],"status":{"blocked":false,"state":"available"}})
}

/// Capture first-Setup output to compare the module before and after context
/// retries. Only `session_read_incomplete` may differ in the stored context.
#[tokio::test(start_paused = true)]
async fn record_first_memory_context() {
    let mut cases = Vec::new();
    for reply in [
        Reply::Unavailable,
        Reply::ProjectMissing,
        Reply::SessionBusy,
        Reply::Compiled,
    ] {
        let fixture = Fixture::new(reply);
        let module = fixture.start();
        let setup = fixture.setup(&module).await;
        let (_, row) = fixture.row();
        let context = serde_json::from_str(&row).unwrap();
        let prompts = crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
        let tool = fixture.write(&module).await;
        assert_eq!(tool.is_err(), matches!(reply, Reply::Unavailable));
        let reads = fixture.reads();
        assert_eq!(reads, (1, 1));
        let catalog = module
            .catalog(
                None,
                &serde_json::from_str(include_str!(
                    "../catalog/fixtures/tool-catalog/head-full.request.json"
                ))
                .unwrap(),
            )
            .unwrap();
        let views = fixture.client.0.lock().unwrap().views.clone();
        assert!(!views.is_empty(), "the runner must receive an initial view");
        let placed = module.context_store().unwrap().with_connection(|conn| {
            let mut query = conn.prepare("SELECT id, content, category, level, owner_id, origin_profile, origin_category FROM memories ORDER BY id").unwrap();
            query.query_map([], |r| Ok(json!([
                r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?
            ]))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        });
        assert_eq!(placed.len(), usize::from(tool.is_ok()));
        cases.push(json!({
            "case":format!("{reply:?}"), "setup":setup, "views":views, "reads":reads,
            "row":row, "pack":crate::app_read::memory_packs(Some(&context)),
            "catalog":String::from_utf8(catalog).unwrap(), "historian_system":prompts.system,
            "historian_turn_one":prompts.turn_one, "historian_turn_two":prompts.turn_two(&[1]),
            "tool":tool.unwrap_or_else(|error| match error {
                ModuleError::Tool(message) => message,
                other => panic!("{other:?}"),
            }),
            "memory_writes":placed,
        }));
    }
    if let Some(path) = std::env::var_os("MC_RECORD_MEMORY_CONTEXT") {
        std::fs::write(path, serde_json::to_vec_pretty(&cases).unwrap()).unwrap();
    }
}

async fn project_pack_setup(reply: Value) -> (String, Vec<u8>) {
    let mut fixture = Fixture::new(Reply::NoPin);
    fixture.route.agent_id = None;
    fixture.route.project.as_mut().unwrap().id =
        reply["result"]["project_id"].as_str().unwrap().to_owned();
    fixture.client.0.lock().unwrap().project_reply = Some(reply);
    let module = fixture.start();
    let setup = fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (1, 0));

    let (_, row) = fixture.row();
    let context: crate::memory_profile::MemoryContext = serde_json::from_str(&row).unwrap();
    assert_eq!(
        context.profile.name.as_deref(),
        Some("@cortexkit/memory-swe")
    );
    assert_eq!(context.profile.state, "resolved");
    assert_eq!(
        context.profile.resolution.as_deref(),
        Some("bundled_default")
    );
    let prompts = crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
    let catalog = module
        .catalog(
            None,
            &serde_json::from_str(include_str!(
                "../catalog/fixtures/tool-catalog/head-full.request.json"
            ))
            .unwrap(),
        )
        .unwrap();
    let views = fixture.client.0.lock().unwrap().views.clone();
    assert!(!views.is_empty(), "the runner must receive an initial view");
    let output = serde_json::to_vec(&json!({
        "setup": setup,
        "views": views,
        "pack": crate::app_read::memory_packs(Some(&context)),
        "catalog": String::from_utf8(catalog).unwrap(),
        "historian_system": prompts.system,
        "historian_turn_one": prompts.turn_one,
        "historian_turn_two": prompts.turn_two(&[1]),
    }))
    .unwrap();
    (row, output)
}

async fn assert_project_pack_ignored(case: &str) {
    use sha2::{Digest, Sha256};

    let reply = crate::memory_context::project_pack_tests::project_pack_reply(case);
    let mut without = reply.clone();
    without["result"]
        .as_object_mut()
        .unwrap()
        .remove("project_pack");
    let (old_row, old_output) = project_pack_setup(without).await;
    let (row, output) = project_pack_setup(reply).await;
    assert_eq!(row, old_row, "stored context for {case}");
    assert_eq!(output, old_output, "Setup and prompt bytes for {case}");
    let mut classic_output: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let mut classic_catalog: serde_json::Value =
        serde_json::from_str(classic_output["catalog"].as_str().unwrap()).unwrap();
    let mut opt_ins = Vec::new();
    for tool in classic_catalog["tools"].as_array_mut().unwrap() {
        tool.as_object_mut().unwrap().remove("version");
        if let Some(modes) = tool.as_object_mut().unwrap().remove("modes") {
            assert_eq!(modes, json!(["classic", "codemode"]));
            opt_ins.push(tool["name"].as_str().unwrap());
        }
    }
    opt_ins.sort_unstable();
    assert_eq!(
        opt_ins,
        ["ctx_expand", "ctx_memory", "ctx_note", "ctx_search"]
    );
    // Pin the stored context and both outputs: the legacy catalog and the
    // live catalog with codemode and tool versions.
    let fields = classic_catalog.as_object_mut().unwrap();
    fields.remove("catalog_digest");
    fields.remove("generation");
    let digest = format!("{:x}", Sha256::digest(serde_jcs::to_vec(fields).unwrap()));
    fields.insert("catalog_digest".into(), json!(digest));
    fields.insert("generation".into(), json!(digest));
    classic_output["catalog"] = json!(serde_jcs::to_string(&classic_catalog).unwrap());
    assert_eq!(
        (
            format!("{:x}", Sha256::digest(row.as_bytes())),
            format!("{:x}", Sha256::digest(serde_json::to_vec(&classic_output).unwrap())),
            format!("{:x}", Sha256::digest(&output)),
        ),
        (
            "5183b2a86929f632ed59c3b259f30090daadfdfe4e7858d57875efdbbcdbeb50".to_owned(),
            "ad9429237aead0cebf2899724c2ccffcf366e32ff296b38ec6eaa56a4d3a5085".to_owned(),
            "9cafe45f8efe7e4c47dd5e639a4faf62db8a68d09a87899ffbab92c5be719d79".to_owned(),
        ),
        "Stored context hash, then the combined Setup, view, catalog and historian prompt hash (legacy, then live) for bundled SWE 1.3.2 when there is no project pack"
    );

    if let Some(dir) = std::env::var_os("MC_ROUND2_STORE_ROWS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::write(dir.join(format!("{case}.json")), &row).unwrap();
        std::fs::write(dir.join(format!("{case}.without.json")), old_row).unwrap();
        println!(
            "round2 case {case}: identical Setup and prompt bytes: {} bytes, SHA256 {:x}",
            output.len(),
            Sha256::digest(output)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn round2_setup_unset() {
    assert_project_pack_ignored("unset").await;
}
