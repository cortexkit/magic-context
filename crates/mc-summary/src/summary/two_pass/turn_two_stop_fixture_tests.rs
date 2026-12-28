use super::test_support::*;
use super::*;
use crate::summary::run::never_ran_tests::completed;
use cortexkit_role_llm_runner::run::RunResult;

pub fn new_reply(ids: &[i64]) -> RunResult {
    completed(
        json!({"result":{"step":"turn_two","decisions": ids.iter().map(|id|
        json!({"fact_id": id, "action":"new", "check":"new fact"})
    ).collect::<Vec<_>>()}})
        .to_string(),
    )
}

pub fn other_publication(db: &ContextDb, job: &Job) -> Job {
    let mut other = job.clone();
    other.owner.session = "other".into();
    other.continuation.publication_id = format!("{}-other", job.continuation.publication_id);
    other.continuation.child.session.session = "other-summary".into();
    db.with_connection(|conn| conn.execute(
        "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
         SELECT ?1, 'project', 'other', MAX(commit_order) + 1, ?2 FROM memory_publications",
        params![other.continuation.publication_id, crate::memory_writes::now_ms()],
    )).unwrap();
    other
}

pub fn candidate(db: &ContextDb, job: &Job, content: &str) -> i64 {
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content) VALUES ('project', ?1, 0, 'CONSTRAINTS', ?2)", params![job.continuation.publication_id, content])?;
        Ok::<i64, rusqlite::Error>(conn.last_insert_rowid())
    }).unwrap()
}

pub async fn reserve_for_recovery(db: &ContextDb, job: &Job, order: i64) -> String {
    let facts = turn_facts(db, job).unwrap();
    let reserved = prepare(db, job, &Carrier::of(job), &facts, None, None)
        .await
        .unwrap()
        .unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET started_at = ?1 WHERE stage_key = ?2",
            params![order, reserved.stage],
        )
    })
    .unwrap();
    reserved.stage
}

pub fn fact_reason(db: &ContextDb, id: i64) -> Option<String> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT reason FROM memory_pending_facts WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
    })
    .unwrap()
}

pub const EVIDENCE: &str = "Releases do not need one reviewer any more.";
pub const KEPT: &str = "Release notes go in the changelog.";

pub fn check_fixture() -> (tempfile::TempDir, ContextDb, Job) {
    let (dir, db, job) = store_with_candidates();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
              VALUES (42, 'project', 'project', 'swe:constraints', 'CONSTRAINTS', ?1, 'old', 1, 1, 1, 1)",
            [format!("Releases need one reviewer.\n{KEPT}")],
        ).unwrap();
        conn.execute(
            "INSERT INTO memory_fact_blocks(publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
             VALUES (?1, 'head', 1, 1, 'user', ?2, ?3)",
            params![job.continuation.publication_id, json!([EVIDENCE]).to_string(), EVIDENCE],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO memory_fact_block_links(fact_id, block_id) VALUES (2, 1);
             UPDATE memory_pending_facts SET anchor_known = 1, category = 'CONSTRAINTS' WHERE id = 2;",
        ).unwrap();
    });
    (dir, db, job)
}

pub fn check_stage_reply(fact_one: bool) -> RunResult {
    let mut decisions = vec![];
    if fact_one {
        decisions.push(json!({"fact_id": 1, "action": "new", "check": "new fact"}));
    }
    decisions.push(
        json!({"fact_id": 2, "action": "edit", "check": "remove an outdated rule", "target_id": 42,
        "revision": 1, "removed": [{"memory_id": 42, "clause": 1, "block": 1, "excerpt": EVIDENCE}],
        "kept": [{"memory_id": 42, "clause": 2}], "final_text": KEPT}),
    );
    completed(json!({"result":{"step":"turn_two","decisions":decisions}}).to_string())
}

/// The verdicts that let the edit of [`check_stage_reply`] pass: the removed
/// clause is disproved, the kept one is not.
pub fn check_verdicts() -> Vec<RunResult> {
    vec![
        completed(r#"{"verdicts":[{"id":"[42,1,1]","verdict":"yes"}]}"#),
        completed(r#"{"verdicts":[{"id":"[42,1,2]","verdict":"no"}]}"#),
    ]
}
