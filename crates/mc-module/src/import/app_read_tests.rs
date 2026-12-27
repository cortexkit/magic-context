//! The app reads of a chat a legacy import installed, before the chat's
//! first Setup: they know the chat from the import on, also after a
//! restart, and answer its summaries from `mc.db`.

use std::{path::Path, sync::Arc};

use super::Module;
use crate::import::{
    list::ImportList,
    run::{FirstView, RunEngine, RunList},
    wire::Request,
};
use crate::{
    child_scopes::ChildScopes,
    context_db::ContextDb,
    pass::Settings,
    store::{Durable, Store},
    transport::SubcRunnerClient,
};
use cortexkit_role_compaction::view::View;
use serde_json::{json, Value};

fn module(dir: &Path) -> Module<SubcRunnerClient> {
    let context = dir.join("mc.db");
    let context = if context.exists() {
        ContextDb::open(&context).unwrap()
    } else {
        ContextDb::create_for_tests(&context).unwrap()
    };
    Module::new(
        SubcRunnerClient::new(
            dir.join("unused"),
            Arc::new(ChildScopes::new("magic-context")),
        ),
        Settings::default(),
        Some(context),
        Some(Store::open(&dir.join("sessions.db")).unwrap()),
    )
}

/// Import a chat with no messages from an empty legacy store, then write
/// two summaries for it, as an import of a chat with history writes them.
/// Answers the chat's reference as the reads name it.
async fn imported(dir: &Path, module: &Module<SubcRunnerClient>) -> Value {
    let engine = Arc::new(RunEngine {
        old_store_path: dir.join("context.db"),
        module: module.import_context().unwrap(),
        session_store: dir.join("sessions.db"),
        journal: module.journal().clone(),
        copies: Default::default(),
    });
    let Request::Run(mut request) = Request::decode(include_bytes!(
        "../../testdata/mc-import-v1/run.request.json"
    ))
    .unwrap() else {
        panic!("expected import.run")
    };
    request.list.messages = 0;
    let destination = request.destination.clone();
    engine
        .run_guarded(
            Some(module.clone()),
            request,
            "digest".into(),
            || async {
                Ok(RunList {
                    list: ImportList {
                        messages: vec![],
                        newest: None,
                        tag_floor: None,
                    },
                    opencode_db: None,
                })
            },
            |_| {
                Ok(FirstView {
                    view: View::seal(1, vec![]),
                    durable: Durable {
                        version: 1,
                        ..Durable::default()
                    },
                    queued_drops_applied: 0,
                })
            },
        )
        .await
        .unwrap();
    engine
        .module
        .with_connection(|db| {
            for sequence in [1_i64, 2] {
                db.execute(
                    "INSERT INTO compartments(session_id, sequence, start_message, end_message,
                        start_message_id, end_message_id, title, content, importance, created_at, harness)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'content', 60, 100, ?8)",
                    rusqlite::params![
                        destination.session,
                        sequence,
                        sequence * 10,
                        sequence * 10 + 9,
                        format!("first-{sequence}"),
                        format!("last-{sequence}"),
                        format!("summary {sequence}"),
                        destination.harness,
                    ],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
    json!({
        "runner": destination.runner,
        "harness": destination.harness,
        "session": destination.session,
    })
}

async fn assert_served_from_store(module: &Module<SubcRunnerClient>, session: &Value) {
    let states = module
        .app_request(
            "context.states",
            json!({"session": session, "message_ids": ["first-2", "unseen"]}),
        )
        .await
        .unwrap();
    assert_eq!(states["messages"][0]["state"], "summarized");
    assert_eq!(states["messages"][0]["compartment_id"], "2");
    assert_eq!(states["messages"][1]["state"], "outside");
    let compartment = module
        .app_request(
            "context.compartment",
            json!({"session": session, "compartment_id": "1"}),
        )
        .await
        .unwrap();
    assert_eq!(compartment["compartment"]["title"], "summary 1");
    let summarizer = module
        .app_request(
            "session_data.read",
            json!({"session": session, "section": "summarizer"}),
        )
        .await
        .unwrap();
    assert_eq!(summarizer["state"], "ready");
    for (method, params) in [
        (
            "session_data.read",
            json!({"session": session, "section": "meta"}),
        ),
        (
            "session_data.read",
            json!({"session": session, "section": "token_breakdown"}),
        ),
        ("context.cache_why", json!({"session": session})),
    ] {
        let refusal = module.app_request(method, params).await.unwrap_err();
        assert_eq!(refusal.code, "store_unavailable", "{method}");
        assert_eq!(
            refusal.detail,
            Some(json!({
                "reason": "waits_for_next_message",
                "causes": [{"code":"chat_ready_with_next_message", "group":"wait"}]
            })),
            "{method} needs the first Setup, which the next message starts"
        );
    }
}

#[tokio::test]
async fn app_reads_serve_an_imported_chat_before_its_first_setup() {
    let dir = tempfile::tempdir().unwrap();
    let module = module(dir.path());
    let session = imported(dir.path(), &module).await;
    assert_served_from_store(&module, &session).await;
}

#[tokio::test]
async fn app_reads_serve_an_imported_chat_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let session = {
        let module = module(dir.path());
        imported(dir.path(), &module).await
    };
    let restarted = module(dir.path());
    assert_served_from_store(&restarted, &session).await;
}
