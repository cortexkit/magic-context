use std::sync::{atomic::Ordering, Arc};

use rusqlite::{params, Connection};

use crate::context_db::ContextDb;
use crate::upkeep::test_support::{add_memory, endpoint};

#[tokio::test]
async fn upkeep_embeds_workspace_facts_without_any_recent_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let (url, requests, inputs) = endpoint().await;
    let fact = add_memory(
        &db,
        "pj-dormant",
        "Use the shared check-in desk.",
        "permanent",
    );
    let archived = add_memory(
        &db,
        "pj-dormant",
        "The desk used to be downstairs.",
        "archived",
    );
    add_memory(
        &db,
        "pj-dormant",
        "The private project uses desk B.",
        "active",
    );
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET level='workspace', owner_id='team', source_project_id='pj-dormant'
             WHERE id IN (?1, ?2)",
            params![fact, archived],
        )
        .unwrap();
    });
    let config_path = dir.path().join("magic-context.jsonc");
    std::fs::write(
        &config_path,
        serde_json::json!({
            "embedding": {"provider": "openai-compatible", "endpoint": url, "model": "mock-embed"},
        })
        .to_string(),
    )
    .unwrap();
    let config = crate::config::Config::Files(
        crate::config::Loader::with_user_path(config_path).with_vault(crate::vault::Vault::none()),
    );
    let client = crate::transport::SubcRunnerClient::new(
        "unused-connection-file".into(),
        Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
    );
    let module = crate::module::Module::new(client, config, Some(db), None);
    assert!(
        module.run_upkeep().await.is_empty(),
        "no project upkeep ran"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(inputs.load(Ordering::SeqCst), 1);
    let conn = Connection::open(path).unwrap();
    let embedded: i64 = conn
        .query_row("SELECT memory_id FROM memory_embeddings", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(embedded, fact);
}
