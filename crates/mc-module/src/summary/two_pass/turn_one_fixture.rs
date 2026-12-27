//! The send record of a first turn, as a module process leaves it that ended
//! while the runner worked on the turn.

use cortexkit_role_compaction::read::SessionRef;

use super::{allocate, dispatched, FloorLift, SendInput, Sent, Shape};
use crate::context_db::ContextDb;
use crate::memory_profile::MemoryContext;

/// Keep a first turn over the messages of `chunk` whose run the runner named,
/// for a run that was (`wrapup`) a "Summarize history" attempt and that spent
/// `floor_lift` to start.
pub(crate) fn keep_dispatched(
    db: &ContextDb,
    level: &str,
    key: &SessionRef,
    context: Option<&MemoryContext>,
    chunk: (u64, u64),
    wrapup: bool,
    floor_lift: Option<FloorLift>,
) {
    let prompts = crate::summary::prompts::SummaryPrompts::for_context(context).unwrap();
    let shape = Shape {
        chunk_tokens: 10_000,
        memory_enabled: true,
        route_key: "test/model".into(),
        child_harness: key.harness.clone(),
        context_window: 400_000,
        output_tokens: 32_000,
        memory_pack: prompts.categories.pack().map(str::to_owned),
        memory_pack_digest: Some(prompts.digest.clone()),
        source_digest: "digest".into(),
        wrapup,
        floor_lift,
        ..Shape::default()
    };
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let send = allocate(
            conn,
            &SendInput {
                project: level,
                session: &key.session,
                harness: &key.harness,
                carrier: &format!("ck-mc:{}", key.runner),
                chunk,
                model: serde_json::json!({"provider": "test", "model": "model", "variant": null, "decision": "d"}),
                child: "child",
                shape: &shape,
            },
            crate::summary::run::now_ms(),
        )?;
        dispatched(
            conn,
            &send.stage_key,
            "child",
            "run-1",
            "identity",
            &Sent::default(),
        )?;
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    // A new process starts: it reads which chats have one open.
    crate::summary::follow::read_at_start(db);
}

/// How many processes have begun to follow the one record of `db`.
pub(crate) fn visits(db: &ContextDb) -> Option<i64> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts",
            [],
            |row| row.get(0),
        )
    })
    .unwrap()
}
