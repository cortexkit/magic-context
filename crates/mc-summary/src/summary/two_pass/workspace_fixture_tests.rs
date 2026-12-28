//! The workspace level in the second turn: when the request carries the
//! workspace rule and shows the workspace's memories, and how a decision is
//! stored with and without it.

use serde_json::{json, Value};

use super::*;
use crate::memory_levels::Authority;
use crate::memory_writes::{self, SaveLevel, Writer};
use crate::summary::run::session_class_tests::Client;
use crate::summary::workspace_fixture::answer;

pub const PROJECT: &str = "project";
/// The second turn's child: the first turn's.
pub const CHILD: &str = "summary-child";
#[cfg(test)]
pub(super) const AGENT: &str = "agent_0000000000000002";

#[cfg(test)]
pub(super) fn staged_head() -> Job {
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
pub fn authority(workspace: Option<&str>) -> Authority {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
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

pub fn job(authority: Option<Authority>) -> Job {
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
                payer: crate::client::Payer::Unnamed,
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
pub fn store(workspace: &str) -> (tempfile::TempDir, ContextDb, i64, i64) {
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
pub fn entorhinal(workspace: &str, projects: &[&str]) -> Value {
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

pub fn client(entorhinal: Option<Value>, reply: Option<Value>) -> Client {
    let mut client = Client::new(false);
    client.entorhinal = entorhinal;
    client.reply = reply.map(|reply| reply.to_string());
    client
}

/// The second turn's prompt as it was sent, and its stage's request.
#[cfg(test)]
pub(super) fn sent(client: &Client, db: &ContextDb) -> (String, Value) {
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
pub fn reply(decision: Value) -> Value {
    let mut decision = decision;
    decision["fact_id"] = json!(1);
    decision["check"] = json!("U settles it at [3]. Passes.");
    json!({"result": {"step": "turn_two", "decisions": [decision]}})
}

pub fn memory(db: &ContextDb, id: i64) -> (String, String, Option<String>, String) {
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
pub fn fact(db: &ContextDb) -> (String, String, Option<i64>) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, reason, matched_memory_id FROM memory_pending_facts WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    })
}
