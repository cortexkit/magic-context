//! A candidate fact belongs to the memory profile whose summarizer
//! extracted it. The second turn offers and applies only facts under one of
//! its own profile's fact categories; the rest of the project's backlog
//! stays as it was, untried, for a session whose profile has the category.

use serde_json::{json, Value};

use super::workspace_tests::{authority, client, job, reply, store, PROJECT};
use super::*;
use crate::memory_levels::Authority;
use crate::memory_profile::desk_tests;

/// A fact's state, attempts, reservation and reason.
type FactState = (String, i64, Option<String>, Option<String>);

fn fact_state(db: &ContextDb, id: i64) -> FactState {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT state, fact_attempts, reserved_stage_key, reason FROM memory_pending_facts WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    })
}

fn untried() -> FactState {
    ("retryable".into(), 0, None, None)
}

/// The memories stored with `content`: their category id, tag and writing
/// profile.
fn stored(db: &ContextDb, content: &str) -> Vec<(String, String, Option<String>)> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT category, origin_category, origin_profile FROM memories WHERE content = ?1",
        )?
        .query_map([content], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
    .unwrap()
}

/// Add an earlier committed publication holding one fact under `tag` (id 2),
/// as a session of another profile's first turn leaves it.
fn earlier_fact(db: &ContextDb, tag: &str, content: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('earlier', ?1, 'other-head', 0, 0)",
            [PROJECT],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(id, project_path, publication_id, fact_index, category, content)
                 VALUES (2, ?1, 'earlier', 0, ?2, ?3)",
            rusqlite::params![PROJECT, tag, content],
        )
    })
    .unwrap();
}

/// A second-turn job of a session with the desk profile.
fn desk_job() -> Job {
    let context = desk_tests::context();
    let mut job = job(Some(Authority::from_context(&context).unwrap()));
    job.continuation.prompts =
        crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
    job
}

/// The second turn's reply: a `new` decision for fact `id`.
fn new_for(id: i64) -> Value {
    json!({"result": {"step": "turn_two", "decisions": [
        {"action": "new", "fact_id": id, "check": "U settles it at [3]. Passes."}
    ]}})
}

const PERSON: &str = "Dana Reyes keeps the blue ledger.";

#[tokio::test]
async fn a_coding_second_turn_leaves_a_desk_fact_in_the_backlog_untried() {
    let (_dir, db, _, _) = store("ws-none");
    // The coding session's own fact is applied; the desk fact is neither
    // sent nor admitted, even if the reply names it.
    earlier_fact(&db, "PEOPLE", PERSON);
    let client = client(None, Some(reply(json!({"action": "new"}))));
    run(&client, &db, &job(Some(authority(None)))).await;
    let sends = client.sends.lock().unwrap();
    assert!(!sends.is_empty());
    for (_, request) in sends.iter() {
        let prompt = request.prompt.clone().unwrap_or_default();
        assert!(!prompt.contains(PERSON), "{prompt}");
    }
    assert!(stored(&db, PERSON).is_empty());
    assert_eq!(fact_state(&db, 2), untried());
    assert_eq!(fact_state(&db, 1).0, "applied");
}

#[tokio::test]
async fn a_desk_second_turn_leaves_a_coding_fact_in_the_backlog_untried() {
    let (_dir, db, _, _) = store("ws-none");
    // The fact `store` leaves is under a coding category; here it is an
    // earlier publication's, and this session's own publication has none.
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('coding', 'project', 'coding-head', 0, 0);
             UPDATE memory_pending_facts SET publication_id = 'coding' WHERE id = 1;",
        )
    })
    .unwrap();
    let client = client(None, Some(reply(json!({"action": "new"}))));
    let outcome = run(&client, &db, &desk_job()).await;
    assert_eq!(outcome, Outcome::NothingToSend);
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(stored(&db, "Releases need two reviewers.").is_empty());
    assert_eq!(fact_state(&db, 1), untried());
}

#[tokio::test]
async fn a_fact_left_untried_is_applied_by_a_later_session_of_its_profile() {
    let (_dir, db, _, _) = store("ws-none");
    earlier_fact(&db, "PEOPLE", PERSON);
    let coding = client(None, Some(reply(json!({"action": "new"}))));
    run(&coding, &db, &job(Some(authority(None)))).await;
    assert_eq!(fact_state(&db, 2), untried());

    let desk = client(None, Some(new_for(2)));
    run(&desk, &db, &desk_job()).await;
    assert_eq!(
        stored(&db, PERSON),
        [(
            "test.desk:people".to_owned(),
            "PEOPLE".to_owned(),
            Some("@test/memory-desk".to_owned())
        )]
    );
    assert_eq!(fact_state(&db, 2).0, "applied");
}

/// A send another session made and this one recovers can carry a fact of a
/// profile this session doesn't have: whatever the reply decided for it,
/// the fact goes back untried, rather than being filed under an id the
/// profile never declared or set aside for good by this session.
#[tokio::test]
async fn a_recovered_send_returns_a_fact_of_another_profile_untried() {
    for action in ["new", "abstain"] {
        let (dir, db, _, _) = store("ws-none");
        earlier_fact(&db, "PEOPLE", PERSON);
        // Stage keys are claimed process-wide, so this one is the test's own.
        let stage = format!("desk-stage-{}", dir.path().display());
        let request = json!({
            "model": {"provider": "provider", "model": "model", "decision": "d", "outputTokens": 1000},
            "factAttempts": {"2": 0},
            "items": [],
            "lexicalOnly": false,
            "prompt": "prompt",
        });
        let decided = json!({"result": {"step": "turn_two", "decisions": [
            {"action": action, "fact_id": 2, "check": "U settles it at [3]. Passes."}
        ]}});
        let replied =
            json!({"text": decided.to_string(), "lengthCapped": false, "toolActivity": false});
        db.with_connection(|conn| -> rusqlite::Result<()> {
            conn.execute(
                "INSERT INTO memory_stage_attempts
                    (stage_key, project_path, publication_id, run_attempt, stage, session_id, harness,
                     child_session_id, carrier, state, classification_watermark, request_json, reply_json, started_at)
                 VALUES (?1, ?2, 'earlier', 1, 'turn_two', 'desk-head', 'pi', 'desk-child', 'ck-mc:runner',
                         'replied', 0, ?3, ?4, 0)",
                rusqlite::params![stage, PROJECT, request.to_string(), replied.to_string()],
            )?;
            conn.execute(
                "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = ?1 WHERE id = 2",
                [&stage],
            )?;
            // This session's own publication has nothing left to send.
            conn.execute("UPDATE memory_pending_facts SET state = 'covered' WHERE id = 1", [])?;
            Ok(())
        })
        .unwrap();
        let client = client(None, None);
        let outcome = run(&client, &db, &job(Some(authority(None)))).await;
        assert_eq!(outcome, Outcome::NothingToSend, "{action}");
        assert!(stored(&db, PERSON).is_empty(), "{action}");
        assert_eq!(
            fact_state(&db, 2),
            (
                "retryable".into(),
                0,
                None,
                Some(applier::NOT_IN_PROFILE.into())
            ),
            "{action}"
        );
    }
}

/// Admission itself refuses a new row under a tag the writer's profile
/// files no facts under, whoever calls it. Otherwise the row would be filed
/// under the coding id the store upgrade froze for that tag, or under
/// `mc:unmapped` when it has none, and named as the writer profile's.
#[test]
fn admission_returns_a_fact_its_profile_does_not_declare_untried() {
    let desk = Authority::from_context(&desk_tests::context()).unwrap();
    let coding = authority(None);
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for (authority, tag) in [
        (Some(&coding), "PEOPLE"),
        (None, "PEOPLE"),
        (Some(&desk), "ARCHITECTURE"),
        (Some(&coding), "NOT_A_CATEGORY"),
    ] {
        let key = format!("foreign:{tag}:{}", authority.is_some());
        let receipt = applier::admit(
            &mut conn,
            &Admission {
                key: &key,
                operation: "new",
                project: PROJECT,
                category: tag,
                content: "A fact of another profile.",
                source_session: "s1",
                memory_enabled: true,
                auto_promote: true,
                conflict_target: None,
                fact_id: 1,
                reservation: None,
                authority,
                owner: None,
                expires: None,
                line: None,
            },
        )
        .unwrap();
        assert_eq!(
            (receipt.state.as_str(), receipt.reason.as_str()),
            ("retryable", applier::NOT_IN_PROFILE),
            "{tag}"
        );
    }
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

/// A session's own fact is filed under the id its categories give the tag:
/// the view the session built for its memory context is the one source of
/// both the tags it may write and their ids. A lookup on the writer that
/// lacks the tag changes nothing; the row never lands under `mc:unmapped`.
#[tokio::test]
async fn a_new_fact_takes_its_id_from_the_sessions_categories_not_its_lookup() {
    let (_dir, db, _, _) = store("ws-none");
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_pending_facts SET category = 'PEOPLE', content = ?1 WHERE id = 1",
            [PERSON],
        )
    })
    .unwrap();
    let mut desk = desk_job();
    desk.authority
        .as_mut()
        .unwrap()
        .category_ids
        .remove("PEOPLE");
    let client = client(None, Some(reply(json!({"action": "new"}))));
    let outcome = run(&client, &db, &desk).await;
    assert_eq!(outcome, Outcome::Resolved);
    assert_eq!(
        stored(&db, PERSON),
        [(
            "test.desk:people".to_owned(),
            "PEOPLE".to_owned(),
            Some("@test/memory-desk".to_owned())
        )]
    );
}

/// A desk session whose chosen pack can't be written with here (its stored
/// lookup is partial or missing, or the pack it names is gone) runs no
/// second turn: nothing is sent, no fact is filed under the desk ids or under
/// the coding ones the bundled fallback has, and every fact stays as it was.
#[tokio::test]
async fn a_session_whose_pack_cant_be_written_with_sends_and_saves_nothing() {
    const CODING_FACT: &str = "Releases need two reviewers.";
    for (shape, context) in desk_tests::unwritable_contexts() {
        let (_dir, db, _, _) = store("ws-none");
        earlier_fact(&db, "PEOPLE", PERSON);
        let mut job = job(Authority::from_context(&context));
        job.continuation.prompts =
            crate::summary::prompts::SummaryPrompts::for_context(Some(&context)).unwrap();
        let before = (fact_state(&db, 1), fact_state(&db, 2));
        let decided = json!({"result": {"step": "turn_two", "decisions": [
            {"action": "new", "fact_id": 1, "check": "U settles it at [3]. Passes."},
            {"action": "new", "fact_id": 2, "check": "U settles it at [3]. Passes."}
        ]}});
        let client = client(None, Some(decided));
        let outcome = run(&client, &db, &job).await;
        assert_eq!(outcome, Outcome::Skipped("memory_refused"), "{shape}");
        assert!(client.sends.lock().unwrap().is_empty(), "{shape}");
        assert!(stored(&db, PERSON).is_empty(), "{shape}");
        assert!(stored(&db, CODING_FACT).is_empty(), "{shape}");
        assert_eq!((fact_state(&db, 1), fact_state(&db, 2)), before, "{shape}");
    }
}
