//! The workspace level in the second turn: when the request carries the
//! workspace rule and shows the workspace's memories, and how a decision is
//! stored with and without it.

use serde_json::{json, Value};

use super::*;
use crate::memory_levels::Authority;
use crate::memory_writes::{self, SaveLevel, Writer};
use crate::ports_joined_tests::workspace_members::answer;
use crate::summary::run::session_class_tests::Client;

pub(super) const PROJECT: &str = "project";
/// The second turn's child: the first turn's.
pub(super) const CHILD: &str = "summary-child";
const AGENT: &str = "agent_0000000000000002";

fn staged_head() -> Job {
    let mut context = crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::NotAnswering,
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    );
    context.workspace_head = Some(crate::memory_context::WorkspaceHead {
        agent: AGENT.into(),
        workspace: "wk-summary".into(),
    });
    let mut job = job(Authority::from_context(&context));
    job.project = crate::memory_levels::agent_staging_key(AGENT);
    job.agent_id = Some(AGENT.into());
    job
}

/// A writer authority as Entorhinal's context gives one for a project with
/// no domain (the bundled software profile), placed in `workspace`.
pub(in crate::summary) fn authority(workspace: Option<&str>) -> Authority {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut result = records[0]["reply"]["result"].clone();
    result["domain"] = Value::Null;
    let context = crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(serde_json::from_value(result).unwrap()),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    );
    let mut authority = Authority::from_context(&context).unwrap();
    authority.project_id = Some("pj-self".into());
    authority.workspace_id = workspace.map(str::to_owned);
    authority
}

pub(in crate::summary) fn job(authority: Option<Authority>) -> Job {
    Job {
        owner: SessionRef::new("runner", "pi", "head"),
        project: PROJECT.into(),
        project_root: Some("/project".into()),
        continuation: Continuation {
            telemetry: None,
            prompts: crate::summary::prompts::SummaryPrompts::bundled(),
            keep_child: false,
            child: crate::client::Child {
                session: SessionRef::new("runner", "pi", CHILD),
                project_root: Some("/project".into()),
            },
            model: ModelRef::new("provider", "model"),
            decision_id: "decision".into(),
            output_tokens: 1_000,
            history: None,
            language: None,
            publication_id: "publication".into(),
        },
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority,
        agent_id: None,
    }
}

/// A store with one committed publication holding one candidate fact (id
/// 1), a project memory and a memory of `workspace` that both share its
/// words. Returns the two memories' ids.
pub(super) fn store(workspace: &str) -> (tempfile::TempDir, ContextDb, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('publication', 'project', 'head', 1, 0);
             INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                 VALUES ('project', 'publication', 0, 'CONSTRAINTS', 'Releases need two reviewers.');",
        )
    })
    .unwrap();
    let authority = authority(Some(workspace));
    let who = Writer {
        harness: "pi",
        session: "head",
        project: PROJECT,
        authority: Some(&authority),
        line: None,
    };
    let save = |level, content: &str| {
        db.with_connection(|conn| memory_writes::save_at(conn, &who, level, "CONSTRAINTS", content))
            .unwrap()
            .memory_id
            .unwrap()
    };
    let own = save(
        SaveLevel::Project,
        "Releases need two reviewers before tagging.",
    );
    let shared = save(
        SaveLevel::Workspace,
        "Releases need two reviewers in every repository.",
    );
    (dir, db, own, shared)
}

/// Entorhinal's answer: `workspace`, named CortexKit, holding `projects`.
fn entorhinal(workspace: &str, projects: &[&str]) -> Value {
    let listed: Vec<(String, String)> = projects
        .iter()
        .enumerate()
        .map(|(index, name)| (format!("pj-{index}"), (*name).to_owned()))
        .collect();
    let projects: Vec<(&str, &str, Option<&str>, &str)> = listed
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str(), Some(workspace), "local"))
        .collect();
    answer(&[(workspace, "CortexKit")], &projects)
}

pub(super) fn client(entorhinal: Option<Value>, reply: Option<Value>) -> Client {
    let mut client = Client::new(false);
    client.entorhinal = entorhinal;
    client.reply = reply.map(|reply| reply.to_string());
    client
}

/// The second turn's prompt as it was sent, and its stage's request.
fn sent(client: &Client, db: &ContextDb) -> (String, Value) {
    let sends = client.sends.lock().unwrap();
    let (_, request) = sends
        .iter()
        .find(|(child, _)| child.session.session == CHILD)
        .expect("a second turn was sent");
    let stored: String = db.with_connection(|conn| {
        conn.query_row(
            "SELECT request_json FROM memory_stage_attempts WHERE stage = 'turn_two'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    (
        request.prompt.clone().expect("a prompt"),
        serde_json::from_str(&stored).unwrap(),
    )
}

/// The second turn's reply: `decision` for fact 1.
pub(super) fn reply(decision: Value) -> Value {
    let mut decision = decision;
    decision["fact_id"] = json!(1);
    decision["check"] = json!("U settles it at [3]. Passes.");
    json!({"result": {"step": "turn_two", "decisions": [decision]}})
}

#[tokio::test]
async fn workspace_head_facts_choose_own_or_shared_memory_and_not_a_project() {
    const AGENT: &str = "agent_0000000000000002";
    const TEAM: &str = "wk-summary";
    let staging = crate::memory_levels::agent_staging_key(AGENT);
    for shared in [false, true] {
        let (_dir, db, _, _) = store(TEAM);
        db.with_connection(|conn| {
            conn.execute("UPDATE memory_publications SET project_path=?1", [&staging])?;
            conn.execute("UPDATE memory_pending_facts SET project_path=?1", [&staging])?;
            conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,carrier,state,request_json,started_at) VALUES
                ('first', ?1,'publication',1,'turn_one','head','ck-mc:runner','published',json_object('agentMemoryOwner',?2),1)", params![staging, AGENT])?;
            conn.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at) VALUES
                ('old-project',?1,'older-project-chat',2,1)", [&staging])?;
            conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content) VALUES
                (?1,'old-project',0,'CONSTRAINTS','Do not read a legacy project fact.')", [&staging])?;
            conn.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,sensitive,first_seen_at,created_at,updated_at,last_seen_at) VALUES
                (41,'agent',?1,'swe:constraints','CONSTRAINTS','Releases need two reviewers before shipping.', 's41',0,1,1,1,1),
                (42,'agent',?1,'unloaded:people','PEOPLE','Releases need two private reviewers.', 's42',1,1,1,1,1)", [AGENT])?;
            Ok::<_, rusqlite::Error>(())
        }).unwrap();
        let mut context = crate::memory_profile::resolve(
            &crate::memory_context::ContextAnswer::NotAnswering,
            &crate::memory_context::ContextAnswer::NotAnswering,
            &[],
        );
        context.workspace_head = Some(crate::memory_context::WorkspaceHead {
            agent: AGENT.into(),
            workspace: TEAM.into(),
        });
        let mut job = job(Authority::from_context(&context));
        job.project = staging.clone();
        job.agent_id = Some(AGENT.into());
        job.continuation.prompts =
            crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
        let mut decision = json!({"action":"new"});
        if shared {
            decision["level"] = json!("workspace");
        }
        let client = client(
            Some(entorhinal(TEAM, &["one", "two"])),
            Some(reply(decision)),
        );
        run(&client, &db, &job).await;
        let id = fact(&db).2.unwrap();
        let expected = if shared {
            ("workspace", TEAM)
        } else {
            ("agent", AGENT)
        };
        let (level, owner, source, _) = memory(&db, id);
        assert_eq!(
            (level.as_str(), owner.as_str(), source),
            (expected.0, expected.1, None)
        );
        let (prompt, request) = sent(&client, &db);
        assert!(
            prompt.contains("workspace head with no project")
                && prompt.contains("this Fonso, the agent this session belongs to")
                && prompt.contains("holds for every one"),
            "{prompt}"
        );
        assert!(
            prompt.contains("before shipping") && prompt.contains("in every repository"),
            "{prompt}"
        );
        for excluded in ["before tagging", "private reviewers", "legacy project fact"] {
            assert!(!prompt.contains(excluded), "{excluded}: {prompt}");
        }
        assert_eq!(request["agentMemoryOwner"], json!(AGENT));
    }
}

#[test]
fn workspace_head_stages_are_released_unapplied_at_a_module_start() {
    let (_dir, db, _, _) = store("wk-restart");
    let scope = crate::memory_levels::agent_staging_key("agent_0000000000000002");
    db.with_connection(|conn| conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,carrier,state,request_json,started_at) VALUES
        ('own-stage',?1,'publication',1,'turn_two','own-chat','ck-mc:runner','replied','{}',1),
        ('project-stage','project','publication',1,'turn_two','project-chat','ck-mc:runner','replied','{}',1)", [&scope])).unwrap();
    db.with_connection(release_at_restart).unwrap();
    let states: Vec<(String, String)> = db
        .with_connection(|conn| {
            conn.prepare("SELECT stage_key, state FROM memory_stage_attempts ORDER BY stage_key")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(
        states,
        [
            ("own-stage".into(), RELEASED_AT_RESTART.into()),
            ("project-stage".into(), RELEASED_AT_RESTART.into()),
        ]
    );
}

#[test]
fn workspace_head_first_turn_does_not_reuse_or_supersede_legacy_project_attempts() {
    use super::super::turn_one::{allocate_for_owner, SendInput, Shape};

    let (_dir, db, ..) = store("wk-turn-one");
    let scope = crate::memory_levels::agent_staging_key(AGENT);
    db.with_connection(|conn| {
        let input = SendInput {
            project: &scope,
            session: "head",
            harness: "pi",
            carrier: "ck-mc:runner",
            chunk: (1, 3),
            model: json!({}),
            child: CHILD,
            shape: &Shape::default(),
        };
        let legacy = allocate_for_owner(conn, &input, 1, None)?;
        let own = allocate_for_owner(conn, &input, 2, Some(AGENT))?;
        let resumed = allocate_for_owner(conn, &input, 3, Some(AGENT))?;
        assert_ne!(own.publication_id, legacy.publication_id);
        assert_eq!(resumed.publication_id, own.publication_id);
        assert_eq!(
            stage_row(conn, &legacy.stage_key)?.unwrap().state,
            "sending"
        );
        assert_eq!(
            stage_row(conn, &own.stage_key)?.unwrap().state,
            "superseded"
        );
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}

#[test]
fn workspace_head_current_publication_facts_require_its_agent_marker() {
    let (_dir, db, ..) = store("wk-turn-two");
    let job = staged_head();
    db.with_connection(|conn| {
        conn.execute("UPDATE memory_publications SET project_path = ?1", [&job.project])?;
        conn.execute("UPDATE memory_pending_facts SET project_path = ?1", [&job.project])?;
        conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,carrier,state,request_json,started_at) VALUES
            ('first',?1,'publication',1,'turn_one','head','ck-mc:runner','published','{}',1)", [&job.project])?;
        let select = || select_facts(conn, &job.project, "publication", crate::memory_categories::Categories::bundled(), None, None, job.own_agent());
        assert!(select()?.is_empty());
        conn.execute("UPDATE memory_stage_attempts SET request_json=json_object('agentMemoryOwner',?1)", [AGENT])?;
        assert_eq!(select()?.len(), 1);
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
}

fn held_stage(db: &ContextDb, job: &Job) {
    db.with_connection(|conn| conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at) VALUES
            ('held',?1,'publication',1,'turn_two',?2,?3,'ck-mc:runner','replied','{}',1)",
        params![job.project, job.owner.session, job.owner.harness],
    )).unwrap();
}

#[test]
fn workspace_head_recovery_ownership_rechecks_the_marker_on_a_held_stage() {
    let (_dir, db, ..) = store("wk-held");
    let job = staged_head();
    held_stage(&db, &job);
    let mut row = db
        .with_connection(|conn| stage_row(conn, "held"))
        .unwrap()
        .unwrap();
    assert!(!owned_by(&row, &job));
    row.request["agentMemoryOwner"] = json!("other-agent");
    assert!(!owned_by(&row, &job));
    row.request["agentMemoryOwner"] = json!(AGENT);
    assert!(owned_by(&row, &job));
}

#[test]
fn workspace_head_applier_refuses_an_agent_staging_key_without_authority() {
    let (_dir, db, ..) = store("wk-unowned");
    let project = crate::memory_levels::agent_staging_key(AGENT);
    let authority = authority(None);
    let receipt = db
        .with_connection(|conn| {
            applier::admit(
                conn,
                &applier::Admission {
                    key: "unowned-agent-stage",
                    operation: "new",
                    project: &project,
                    category: "CONSTRAINTS",
                    content: "Not a fact this historian owns.",
                    source_session: "head",
                    memory_enabled: true,
                    auto_promote: true,
                    conflict_target: None,
                    fact_id: 1,
                    reservation: None,
                    authority: Some(&authority),
                    owner: None,
                    expires: None,
                    line: None,
                },
            )
        })
        .unwrap();
    assert_eq!(
        (
            receipt.state.as_str(),
            receipt.reason.as_str(),
            receipt.memory_id
        ),
        ("decided_pending", "owner_unavailable", None)
    );
}

/// A request without the rule is the one sent before the workspace level
/// existed: a project in no workspace, a workspace of one project, and a
/// workspace Entorhinal says nothing about all send the same bytes, which
/// neither name the workspace nor show its memories.
#[tokio::test]
async fn without_a_workspace_of_several_projects_the_request_is_unchanged() {
    let send = |workspace: Option<&'static str>, entorhinal: Option<Value>| async move {
        let (_dir, db, _, _) = store(workspace.unwrap_or("ws-none"));
        let client = client(entorhinal, None);
        run(&client, &db, &job(Some(authority(workspace)))).await;
        sent(&client, &db)
    };
    let (plain, plain_request) = {
        let (_dir, db, _, _) = store("ws-none");
        let client = client(None, None);
        run(&client, &db, &job(None)).await;
        sent(&client, &db)
    };
    assert!(!plain.contains("(workspace)"), "{plain}");
    assert!(!plain.contains("\n6. "), "{plain}");
    assert!(plain_request.get("workspace").is_none());
    for (workspace, entorhinal) in [
        (None, None),
        (
            Some("ws-alone"),
            Some(entorhinal("ws-alone", &["magic-context"])),
        ),
        (Some("ws-quiet"), None),
    ] {
        let (prompt, request) = send(workspace, entorhinal).await;
        assert_eq!(prompt, plain, "{workspace:?}");
        assert_eq!(request, plain_request, "{workspace:?}");
    }
    // The same store in a workspace of two projects is sent the rule.
    let (prompt, _) = send(
        Some("ws-pair"),
        Some(entorhinal("ws-pair", &["magic-context", "subc"])),
    )
    .await;
    assert_ne!(prompt, plain);
}

#[tokio::test]
async fn a_workspace_of_several_projects_gets_the_rule_and_its_memories() {
    let (_dir, db, own, shared) = store("ws-multi");
    let client = client(
        Some(entorhinal(
            "ws-multi",
            &["subc", "entorhinal", "magic-context"],
        )),
        None,
    );
    run(&client, &db, &job(Some(authority(Some("ws-multi"))))).await;
    let (prompt, request) = sent(&client, &db);
    // The rule follows the decisions frame's last rule, its markers filled.
    assert!(
        prompt.contains(
            "Only that fact's neighbours are eligible targets.\n6. This project belongs to the workspace CortexKit, which holds 3 projects: entorhinal, magic-context, subc. "
        ),
        "{prompt}"
    );
    assert!(!prompt.contains('\u{27e6}'), "{prompt}");
    // Both memories are neighbours; only the workspace's is marked.
    assert!(prompt.contains(&format!(
        "- #{own} rev 1 [CONSTRAINTS]\n  c1: Releases need two reviewers before tagging."
    )));
    assert!(prompt.contains(&format!(
        "- #{shared} rev 1 [CONSTRAINTS] (workspace)\n  c1: Releases need two reviewers in every repository."
    )));
    assert_eq!(request["workspace"], json!("ws-multi"));
}

/// A stored memory's level, owner, source project and text.
pub(super) fn memory(db: &ContextDb, id: i64) -> (String, String, Option<String>, String) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT level, owner_id, source_project_id, content FROM memories WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    })
}

/// The fact's state, reason and the memory it resolved to.
pub(super) fn fact(db: &ContextDb) -> (String, String, Option<i64>) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, reason, matched_memory_id FROM memory_pending_facts WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    })
}

#[tokio::test]
async fn a_new_memory_for_the_workspace_is_owned_by_it_with_this_project_as_source() {
    let (_dir, db, _, _) = store("ws-new");
    let client = client(
        Some(entorhinal("ws-new", &["magic-context", "subc"])),
        Some(reply(json!({"action": "new", "level": "workspace"}))),
    );
    run(&client, &db, &job(Some(authority(Some("ws-new"))))).await;
    let (state, reason, id) = fact(&db);
    assert_eq!((state.as_str(), reason.as_str()), ("applied", "inserted"));
    let id = id.unwrap();
    assert_eq!(
        memory(&db, id),
        (
            "workspace".into(),
            "ws-new".into(),
            Some(PROJECT.into()),
            "Releases need two reviewers.".into()
        )
    );
    // Its history row names the summary run: the decision's stage, which is
    // the publication's second turn.
    let key: String = db.with_connection(|conn| {
        conn.query_row(
            "SELECT decision_key FROM memory_history WHERE memory_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    });
    let key: Value = serde_json::from_str(&key).unwrap();
    assert_eq!(
        key[5],
        json!(json!([PROJECT, "publication", 1, "turn_two"]).to_string())
    );
}

#[tokio::test]
async fn a_reply_saved_before_a_restart_files_a_workspace_decision_in_the_workspace() {
    let (_dir, db, _, _) = store("ws-restart");
    let client = client(Some(entorhinal("ws-restart", &["one", "two"])), None);
    let job = job(Some(authority(Some("ws-restart"))));
    let carrier = Carrier::of(&job);
    let rule = workspace_rule(&client, &job).await.unwrap();
    let saved = prepare(
        &db,
        &job,
        &carrier,
        &turn_facts(&db, &job).unwrap(),
        Some(&rule),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts
             SET request_json = json_remove(request_json, '$.visibilityProcess')
             WHERE stage_key = ?1",
            [&saved.stage],
        )?;
        record_reply(
            conn,
            &saved.stage,
            &carrier,
            &run::Reply {
                text: reply(json!({"action": "new", "level": "workspace"})).to_string(),
                length_capped: false,
                steps: None,
            },
        )
    })
    .unwrap();

    db.with_connection(release_at_restart).unwrap();

    // At start there is no live workspace authority. The fact waits for its
    // chat rather than be stored at a different level.
    let waiting: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT state FROM memory_pending_facts WHERE id = 1",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(waiting, "in_flight");
    assert_eq!(recover(&client, &db, &job).await.unwrap(), None);
    let (state, _, id) = fact(&db);
    assert_eq!(state, "applied");
    let (level, owner, ..) = memory(&db, id.unwrap());
    assert_eq!(
        (level.as_str(), owner.as_str()),
        ("workspace", "ws-restart")
    );
}

#[tokio::test]
async fn without_the_rule_a_new_memory_asking_for_the_workspace_stays_with_the_project() {
    let (_dir, db, _, _) = store("ws-single");
    let client = client(
        Some(entorhinal("ws-single", &["magic-context"])),
        Some(reply(json!({"action": "new", "level": "workspace"}))),
    );
    run(&client, &db, &job(Some(authority(Some("ws-single"))))).await;
    let (state, _, id) = fact(&db);
    assert_eq!(state, "applied");
    let (level, owner, ..) = memory(&db, id.unwrap());
    assert_eq!((level.as_str(), owner.as_str()), ("project", PROJECT));
}

#[tokio::test]
async fn an_unknown_level_is_an_invalid_decision() {
    let (_dir, db, _, _) = store("ws-invalid");
    let client = client(
        Some(entorhinal("ws-invalid", &["magic-context", "subc"])),
        Some(reply(json!({"action": "new", "level": "team"}))),
    );
    run(&client, &db, &job(Some(authority(Some("ws-invalid"))))).await;
    assert_eq!(
        fact(&db),
        ("decided_pending".into(), "malformed_decision".into(), None)
    );
    let historian: i64 = db.with_connection(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE source_type = 'historian'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    assert_eq!(historian, 0);
}

#[test]
fn level_belongs_to_new_and_names_the_project_or_the_workspace() {
    let parsed = |decision: Value| {
        let text = reply(decision).to_string();
        let envelope = envelope::parse(&text, false, false).unwrap();
        match &envelope.decisions[&1] {
            Entry::Decision(decision) => Some(decision.level.clone()),
            Entry::Malformed => None,
        }
    };
    assert_eq!(parsed(json!({"action": "new"})), Some(None));
    assert_eq!(
        parsed(json!({"action": "new", "level": "project"})),
        Some(Some("project".into()))
    );
    assert_eq!(
        parsed(json!({"action": "new", "level": "workspace"})),
        Some(Some("workspace".into()))
    );
    assert_eq!(parsed(json!({"action": "new", "level": "global"})), None);
    assert_eq!(parsed(json!({"action": "new", "level": true})), None);
    assert_eq!(
        parsed(json!({"action": "abstain", "level": "workspace"})),
        None
    );
}

#[tokio::test]
async fn a_merge_of_memories_at_different_levels_is_refused() {
    let (_dir, db, own, shared) = store("ws-merge");
    let client = client(
        Some(entorhinal("ws-merge", &["magic-context", "subc"])),
        Some(reply(json!({
            "action": "merge",
            "sources": [{"id": own, "revision": 1}, {"id": shared, "revision": 1}],
            "survivor_id": own,
            "kept": [{"memory_id": own, "clause": 1}],
            "removed": [{"memory_id": shared, "clause": 1, "block": 1, "excerpt": "every repository"}],
            "final_text": "Releases need two reviewers before tagging.",
        }))),
    );
    run(&client, &db, &job(Some(authority(Some("ws-merge"))))).await;
    assert_eq!(
        fact(&db),
        ("decided_pending".into(), "merge_mixed_levels".into(), None)
    );
    // Nothing was merged or archived, and no check was sent.
    let rows: Vec<(i64, String, i64)> = db.with_connection(|conn| {
        conn.prepare("SELECT id, status, revision FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    });
    assert_eq!(
        rows,
        [(own, "active".into(), 1), (shared, "active".into(), 1)]
    );
    assert_eq!(client.sends.lock().unwrap().len(), 1);
}

#[test]
fn a_source_is_in_scope_at_its_own_level() {
    let source = |level: &str, owner: &str| gates::Source {
        id: 1,
        revision: 1,
        level: level.into(),
        owner: owner.into(),
        status: "active".into(),
        content: String::new(),
    };
    assert!(gates::in_scope(&source("project", "p"), "p", None, None));
    assert!(!gates::in_scope(
        &source("project", "q"),
        "p",
        Some("w"),
        None
    ));
    assert!(gates::in_scope(
        &source("workspace", "w"),
        "p",
        Some("w"),
        None
    ));
    assert!(!gates::in_scope(&source("workspace", "w"), "p", None, None));
    assert!(!gates::in_scope(
        &source("workspace", "v"),
        "p",
        Some("w"),
        None
    ));
    assert!(!gates::in_scope(
        &source("global", "p"),
        "p",
        Some("w"),
        None
    ));
    assert!(gates::mixed_levels(&[
        source("project", "p"),
        source("workspace", "w")
    ]));
    assert!(!gates::mixed_levels(&[
        source("workspace", "w"),
        source("workspace", "w")
    ]));
}

/// An edit or a replacement of a workspace memory keeps it at the
/// workspace, owned by the workspace; without the workspace in scope the
/// memory isn't the decision's to change.
#[test]
fn a_revised_workspace_memory_stays_at_the_workspace() {
    let (_dir, db, _, shared) = store("ws-edit");
    let revision = |key: &str, action: &str, workspace: Option<&str>, read: i64| Revision {
        key: key.into(),
        action: action.into(),
        project: PROJECT.into(),
        workspace: workspace.map(str::to_owned),
        expected: vec![(shared, read)],
        survivor: shared,
        final_text: format!("Releases need two reviewers, revised by {key}."),
        changes: Vec::new(),
        added: Vec::new(),
        expires: None,
    };
    let plan = gates::Plan {
        checks: Vec::new(),
        kept: Vec::new(),
        spans: Vec::new(),
    };
    let authority = authority(Some("ws-edit"));
    let commit = |revision: &Revision| {
        db.with_connection(|conn| {
            applier::commit_revision(conn, revision, &plan, 1, None, Some(&authority), None)
        })
        .unwrap()
    };
    // Out of scope: the request showed no workspace.
    let refused = commit(&revision("outside", "edit", None, 1));
    assert_eq!(
        (refused.state.as_str(), refused.reason.as_str()),
        ("retryable", "cas_loss")
    );
    let edited = commit(&revision("edit", "edit", Some("ws-edit"), 1));
    assert_eq!(edited.state, "applied");
    assert_eq!(edited.memory_id, Some(shared));
    let (level, owner, _, content) = memory(&db, shared);
    assert_eq!(
        (level.as_str(), owner.as_str(), content.as_str()),
        (
            "workspace",
            "ws-edit",
            "Releases need two reviewers, revised by edit."
        )
    );
    let replaced = commit(&revision("replace", "replaces", Some("ws-edit"), 2));
    assert_eq!(replaced.state, "applied");
    let successor = replaced.memory_id.unwrap();
    assert_ne!(successor, shared);
    assert_eq!(
        memory(&db, successor),
        (
            "workspace".into(),
            "ws-edit".into(),
            Some(PROJECT.into()),
            "Releases need two reviewers, revised by replace.".into()
        )
    );
}

/// A fact the second turn admits is captured for the user's other
/// computers: one outbox row for the new memory ([`crate::replica`]).
#[tokio::test]
async fn an_admitted_memory_is_queued_once() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let (_dir, db, _, _) = store("ws-capture");
    let client = client(
        Some(entorhinal("ws-capture", &["magic-context", "subc"])),
        Some(reply(json!({"action": "new", "level": "workspace"}))),
    );
    let before = db.with_connection(|conn| {
        mark_sent(conn);
        state(conn)
    });
    run(&client, &db, &job(Some(authority(Some("ws-capture"))))).await;
    let id = fact(&db).2.unwrap();
    let changed = db.with_connection(|conn| assert_changes_captured(conn, &before));
    assert_eq!(changed, [format!("memory:{id}")]);
}

/// The second turn's revisions are captured: an edit queues the memory
/// once, and a replacement queues the memory it replaces and its successor
/// once each, each sent memory's revision raised once ([`crate::replica`]).
#[test]
fn a_revision_by_the_second_turn_queues_each_memory_it_writes_once() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let (_dir, db, _, shared) = store("ws-revise");
    let revision = |key: &str, action: &str, read: i64| Revision {
        key: key.into(),
        action: action.into(),
        project: PROJECT.into(),
        workspace: Some("ws-revise".into()),
        expected: vec![(shared, read)],
        survivor: shared,
        final_text: format!("Releases need two reviewers, revised by {key}."),
        changes: Vec::new(),
        added: Vec::new(),
        expires: None,
    };
    let plan = gates::Plan {
        checks: Vec::new(),
        kept: Vec::new(),
        spans: Vec::new(),
    };
    let authority = authority(Some("ws-revise"));
    let commit = |revision: &Revision| {
        db.with_connection(|conn| {
            let before = {
                mark_sent(conn);
                state(conn)
            };
            let outcome =
                applier::commit_revision(conn, revision, &plan, 1, None, Some(&authority), None)
                    .unwrap();
            assert_eq!(outcome.state, "applied", "{}", revision.key);
            (outcome.memory_id, assert_changes_captured(conn, &before))
        })
    };
    let (_, edited) = commit(&revision("edit", "edit", 1));
    assert_eq!(edited, [format!("memory:{shared}")]);
    let (successor, replaced) = commit(&revision("replace", "replaces", 2));
    let mut expected = vec![
        format!("memory:{shared}"),
        format!("memory:{}", successor.unwrap()),
    ];
    expected.sort();
    assert_eq!(replaced, expected);
}

/// Whether a new fact may be stored for the workspace is decided with the
/// id it will be filed under, from the session's categories, as the agent's
/// memory tool decides it; not with the stored lookup, which serves rows
/// that already exist. Here the lookup names an id no level allows, and the
/// fact is still stored for the workspace.
#[tokio::test]
async fn the_workspace_level_is_decided_with_the_id_the_fact_is_filed_under() {
    let (_dir, db, _, _) = store("ws-live-view");
    let mut authority = authority(Some("ws-live-view"));
    authority
        .category_ids
        .insert("CONSTRAINTS".into(), "legacy:constraints".into());
    let client = client(
        Some(entorhinal("ws-live-view", &["magic-context", "subc"])),
        Some(reply(json!({"action": "new", "level": "workspace"}))),
    );
    assert_eq!(
        run(&client, &db, &job(Some(authority))).await,
        Outcome::Resolved
    );
    let (_, _, id) = fact(&db);
    let saved: (String, String) = db.with_connection(|conn| {
        conn.query_row(
            "SELECT level, category FROM memories WHERE id = ?1",
            [id.unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    });
    assert_eq!(saved, ("workspace".into(), "swe:constraints".into()));
}
