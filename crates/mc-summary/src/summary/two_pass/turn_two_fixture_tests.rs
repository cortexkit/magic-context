use super::*;

pub fn resolver_for_placement<'a, C>(
    client: &'a C,
    db: &'a ContextDb,
    job: &Job,
) -> Resolver<'a, C> {
    Resolver {
        client,
        db,
        carrier: Carrier::of(job),
        memory_enabled: true,
        auto_promote: true,
        authority: None,
        expected_pack: Expected::default(),
        line: None,
    }
}

pub fn coding_choice() -> crate::memory_profile::MemoryContext {
    let reply = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(
            serde_json::from_value(reply["result"].clone()).unwrap(),
        ),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    )
}

pub fn job(child_harness: &str) -> Job {
    Job {
        owner: SessionRef::new("runner", "pi", "head"),
        project: "project".into(),
        project_root: Some("/project".into()),
        continuation: Continuation {
            telemetry: None,
            prompts: crate::summary::prompts::SummaryPrompts::bundled(),
            keep_child: false,
            child: Child {
                session: SessionRef::new("runner", child_harness, "summary-child"),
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
        authority: None,
        agent_id: None,
    }
}

/// A store holding one committed publication with two candidate facts, as a
/// first turn leaves it for its second turn.
pub fn store_with_candidates() -> (tempfile::TempDir, ContextDb, Job) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut job = job("pi");
    // Recovery claims stage keys process-wide, even for separate test databases.
    job.continuation.publication_id = format!(
        "turn-two-test-{}",
        dir.path().file_name().unwrap().to_string_lossy()
    );
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES (?1, 'project', 'head', 1, ?2)",
            params![job.continuation.publication_id, crate::memory_writes::now_ms()],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content)
                 VALUES ('project', ?1, 0, 'CONSTRAINTS', 'Releases need two reviewers.'),
                        ('project', ?1, 1, 'NAMING', 'Crates are named mc-*.')",
            [&job.continuation.publication_id],
        )?;
        Ok(())
    })
    .unwrap();
    (dir, db, job)
}

/// Each candidate fact's state, attempts and reserving stage.
pub type FactLedger = Vec<(String, i64, Option<String>)>;

/// Every candidate's state, attempts and reservation, and every second-turn
/// stage's state.
pub fn ledger(db: &ContextDb) -> (FactLedger, Vec<String>) {
    db.with_connection(|conn| {
        let facts = conn
            .prepare("SELECT state, fact_attempts, reserved_stage_key FROM memory_pending_facts ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let stages = conn
            .prepare("SELECT state FROM memory_stage_attempts WHERE stage = 'turn_two' ORDER BY run_attempt")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        (facts, stages)
    })
}

/// The request and reply the store's one second-turn stage holds, and its
/// state.
pub fn only_stage(db: &ContextDb) -> StageRow {
    db.with_connection(|conn| {
        let key: String = conn
            .query_row(
                "SELECT stage_key FROM memory_stage_attempts WHERE stage = 'turn_two'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        stage_row(conn, &key).unwrap().unwrap()
    })
}

pub fn assert_recovery_applied_once(db: &ContextDb) {
    assert_eq!(
        ledger(db),
        (
            vec![("applied".into(), 0, None); 2],
            vec!["resolved".into()]
        )
    );
    db.with_connection(|conn| {
        let receipts: Vec<(i64, String)> = conn
            .prepare("SELECT fact_id, json_extract(receipt_json, '$.state') FROM memory_decision_receipts ORDER BY fact_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(receipts, [(1, "applied".into()), (2, "applied".into())]);
    });
}

pub fn assert_same_send(
    first: &(Child, cortexkit_role_llm_runner::send::SendRequest),
    repeated: &(Child, cortexkit_role_llm_runner::send::SendRequest),
) {
    assert_eq!(first.0, repeated.0);
    assert_eq!(
        serde_json::to_vec(&first.1).unwrap(),
        serde_json::to_vec(&repeated.1).unwrap()
    );
}

/// The hold of a stage that is not in the store, for a check run by itself.
pub fn a_reservation() -> Reservation {
    Reservation {
        stage_key: "stage".into(),
        fact_id: 1,
        project: "project".into(),
        attempts: 0,
    }
}
