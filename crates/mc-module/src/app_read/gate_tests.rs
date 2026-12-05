use super::{Module, Settings};
use crate::agent_data::journal::{Journal, Moving, MovingState};
use crate::child_scopes::ChildScopes;
use crate::move_in::fence_key;
use crate::transport::SubcRunnerClient;
use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn module(dir: &Path, journal: Journal) -> Module<SubcRunnerClient> {
    Module::with_journal(
        SubcRunnerClient::new(
            dir.join("no-daemon.json"),
            Arc::new(ChildScopes::new("test")),
        ),
        Settings::default(),
        None,
        None,
        Arc::new(journal),
        false,
    )
}

fn named() -> Value {
    json!({"harness":"mock", "session":"old-chat", "runner":"app-alias", "extra":"keep this"})
}

fn destination() -> Value {
    json!({"harness":"claude-code", "session":"new-chat", "runner":"destination-runner"})
}

fn moved_journal() -> Journal {
    let journal = Journal::in_memory();
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .unwrap();
    let mut record = destination();
    record["state"] = json!("moved");
    for key in [
        fence_key("mock", "old-chat"),
        fence_key("claude-code", "new-chat"),
    ] {
        db.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
            params![key, record.to_string()],
        )
        .unwrap();
    }
    journal.gate().load_local_moves(&db).unwrap();
    journal
}

fn assert_moved(refusal: Refusal, named: Value) {
    assert_eq!(refusal.code, "session_moved");
    let detail = refusal.detail.unwrap();
    assert_eq!(detail["moved_to"], destination());
    assert_eq!(
        detail["session"], named,
        "refusal must echo the named session"
    );
}

#[tokio::test]
async fn app_gate_names_top_level_session() {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path(), moved_journal());
    let refusal = module
        .app_request(
            "session_data.read",
            json!({"session":named(), "section":"meta"}),
        )
        .await
        .unwrap_err();
    assert_moved(refusal, named());
}

#[tokio::test]
async fn summarizer_read_refuses_a_moved_chat() {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path(), moved_journal());
    let refusal = module
        .app_request(
            "session_data.read",
            json!({"session":named(), "section":"summarizer"}),
        )
        .await
        .unwrap_err();
    assert_moved(refusal, named());
}

#[tokio::test]
async fn app_gate_names_scoped_session() {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path(), moved_journal());
    let named = json!({"harness":"mock", "session":"old-chat"});
    let refusal = module
        .app_request(
            "context.search",
            json!({"query":"hello", "scope":{"session":named}}),
        )
        .await
        .unwrap_err();
    assert_moved(refusal, named);
}

async fn assert_watch_names_moved_session(index: usize) {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path(), moved_journal());
    let mut sessions = vec![
        json!({"harness":"mock", "session":"chat-1"}),
        json!({"harness":"mock", "session":"chat-2"}),
        json!({"harness":"mock", "session":"chat-3"}),
    ];
    sessions[index] = named();
    let refusal = module
        .app_watch("test-app".into(), json!({"sessions":sessions}))
        .await
        .err()
        .expect("watch accepted a moved session");
    assert_moved(refusal, named());
}

#[tokio::test]
async fn app_gate_names_first_of_three_watch_sessions() {
    assert_watch_names_moved_session(0).await;
}

#[tokio::test]
async fn app_gate_names_middle_of_three_watch_sessions() {
    assert_watch_names_moved_session(1).await;
}

#[tokio::test]
async fn app_gate_names_last_of_three_watch_sessions() {
    assert_watch_names_moved_session(2).await;
}

#[tokio::test]
async fn app_gate_names_moving_session_and_keeps_cut() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::in_memory();
    journal
        .change(|contents| {
            contents
                .session_mut("actual-runner", "mock", "old-chat")
                .moving = Some(Moving {
                cut: "active-cut".into(),
                state: MovingState::Frozen,
            });
        })
        .unwrap();
    let module = module(dir.path(), journal);
    let refusal = module
        .app_request(
            "session_data.read",
            json!({"session":named(), "section":"meta"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "session_moving");
    assert_eq!(
        refusal.detail,
        Some(json!({"cut":"active-cut", "session":named()}))
    );
}

#[tokio::test]
async fn app_gate_names_session_when_journal_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.json");
    std::fs::write(&path, "not JSON").unwrap();
    let journal = Journal::load(path);
    assert!(journal.contents().is_none());
    let module = module(dir.path(), journal);
    let refusal = module
        .app_request(
            "session_data.read",
            json!({"session":named(), "section":"meta"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "session_moving");
    assert_eq!(refusal.detail, Some(json!({"session":named()})));
}

#[tokio::test]
async fn app_gate_names_first_refused_reference_across_request_locations() {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path(), moved_journal());
    let with_runner =
        |runner: &str| json!({"harness":"mock", "session":"old-chat", "runner":runner});
    let mut params = json!({
        "session":named(),
        "scope":{"session":with_runner("scope")},
        "sessions":[with_runner("first"), with_runner("second")],
    });
    assert_moved(module.app_gate(&params).unwrap_err(), named());
    params.as_object_mut().unwrap().remove("session");
    assert_moved(module.app_gate(&params).unwrap_err(), with_runner("scope"));
    params.as_object_mut().unwrap().remove("scope");
    assert_moved(module.app_gate(&params).unwrap_err(), with_runner("first"));
}
