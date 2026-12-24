use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use mc_module::{
    agent_data::Journal,
    context_db::ContextDb,
    import::{
        run::RunEngine,
        wire::{Request, RunParams},
    },
};
use rusqlite::params;

const DIGEST: &str = "saved-run-digest";
const REPLY: &[u8] = include_bytes!("../testdata/mc-import-v1/run.done.reply.json");

async fn replay(engine: &Arc<RunEngine>, request: RunParams) -> Result<Vec<u8>, Refusal> {
    engine
        .run(
            request,
            DIGEST.into(),
            || async { panic!("a stored receipt or a closed destination must not read the list") },
            |_| panic!("a stored receipt or a closed destination must not rebuild the view"),
        )
        .await
}

#[tokio::test]
async fn closed_destination_cannot_replay_a_stored_run_reply() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(RunEngine {
        old_store_path: dir.path().join("context.db"),
        module: Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap()),
        session_store: dir.path().join("sessions.db"),
        journal: Arc::new(Journal::in_memory()),
        copies: Default::default(),
    });
    let Request::Run(request) =
        Request::decode(include_bytes!("../testdata/mc-import-v1/run.request.json")).unwrap()
    else {
        panic!("expected a run request");
    };
    engine.module.with_connection(|db| {
        db.execute(
            "INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
             destination_session, destination_runner, state, import_id, agent_id, session_ref,
             completed_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, 'done', ?6, ?7, ?8, 1)",
            params![request.source.harness, request.source.session, request.destination.harness,
                request.destination.session, request.destination.runner, request.import_id,
                request.agent_id, request.destination.session_ref],
        ).unwrap();
        db.execute(
            "INSERT INTO mc_import_replies (op, import_id, key_scope, key_session,
             destination_session, request_digest, reply) VALUES ('import.run', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![request.import_id, request.source.harness, request.source.session,
                request.destination.session, DIGEST, REPLY],
        ).unwrap();
    });
    assert_eq!(replay(&engine, request.clone()).await.unwrap(), REPLY);

    // Closing a chat must stop replay before the scrub has run, including
    // after a restart when the persistent fence is the only one in place.
    for state in ["deleting", "deleted", "parked"] {
        engine.module.with_connection(|db| {
            db.execute(
                "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES (?1, ?2, ?3, 2)
                 ON CONFLICT (session) DO UPDATE SET state = excluded.state",
                params![request.destination.session, request.agent_id, state],
            ).unwrap();
        });
        assert_eq!(
            replay(&engine, request.clone()).await.unwrap_err().code,
            "chat_retired",
            "{state}"
        );
        let mut retargeted = request.clone();
        retargeted.destination.session = "other".into();
        assert_eq!(
            replay(&engine, retargeted).await.unwrap_err().code,
            "chat_retired",
            "{state}"
        );

        let mut fresh = request.clone();
        fresh.source.session = "not-yet-imported".into();
        let refusal = engine
            .load_reply(&fresh)
            .await
            .err()
            .expect("closed target must be refused even without a receipt");
        assert_eq!(refusal.code, "chat_retired", "{state}");
    }
}
