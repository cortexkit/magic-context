use std::{sync::Arc, time::Duration};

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
use cortexkit_role_compaction::{read::SessionRef, view::View};

#[tokio::test(start_paused = true)]
async fn import_refuses_a_live_worker_then_claims_after_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("mc.db");
    let session_store = dir.path().join("sessions.db");
    let module = Module::new(
        SubcRunnerClient::new(
            dir.path().join("unused"),
            Arc::new(ChildScopes::new("magic-context")),
        ),
        Settings::default(),
        Some(ContextDb::create_for_tests(&context).unwrap()),
        Some(Store::open(&session_store).unwrap()),
    );
    let engine = Arc::new(RunEngine {
        old_store_path: dir.path().join("context.db"),
        module: module.import_context().unwrap(),
        session_store,
        journal: module.journal().clone(),
        copies: Default::default(),
    });
    let Request::Run(mut request) = Request::decode(include_bytes!(
        "../../testdata/mc-import-v1/run.request.json"
    ))
    .unwrap() else {
        panic!("expected import.run")
    };
    request.destination.session = "import-refuses-running-tools-only-worker".into();
    request.list.messages = 0;
    // The destination is reserved by id across every runner and harness.
    let key = SessionRef::new("other-runner", "pi", &request.destination.session);
    {
        let mut workers = module.inner.workers.lock().unwrap();
        module.worker_slot(&mut workers, &key).unwrap();
    }
    // Let the worker take a job without creating a chat or an app snapshot.
    // A worker that had created durable state would still own its destination
    // even after it stopped, independently of this admission check.
    module.idle_foreground(&key).await.unwrap();

    let refusal = engine
        .run_guarded(
            Some(module.clone()),
            request.clone(),
            "digest".into(),
            || async { panic!("a running destination must be refused before reading its list") },
            |_| panic!("a running destination must not be copied"),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "not_ready");
    assert!(
        engine
            .module
            .with_connection(|db| db.query_row(
                "SELECT count(*) FROM mc_import_records",
                [],
                |row| row.get::<_, i64>(0)
            ))
            .unwrap()
            == 0
    );
    assert!(
        engine.journal.gate().check(&key).is_ok(),
        "a refused claim must not leave a hold"
    );

    tokio::time::advance(Duration::from_secs(601)).await;
    for _ in 0..32 {
        if !module.has_worker(&key.harness, &key.session) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!module.has_worker(&key.harness, &key.session));
    engine
        .run_guarded(
            Some(module),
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
}
