//! A run's planning write, what a task's planning found without a model,
//! that fails in the store ends the run failed with the failure class
//! `input`, the class of every other failure while planning: maintain-docs'
//! commit, reflect's watermark, refresh-primers' promotion and the person's
//! review's decay of observations that waited too long. Each test has the
//! store refuse that one write with a trigger.

use std::sync::Arc;

use rusqlite::params;

use super::*;
use crate::dreamer::run::tests::reading_client;
use crate::dreamer::task::Task;

const PROJECT: &str = "pj-planning";
/// What the triggers below abort a planning write with.
const REFUSED: &str = "the test store refuses this write";

fn store() -> (tempfile::TempDir, Arc<ContextDb>) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, Arc::new(db))
}

/// Have the store abort every statement that `on` (a trigger's timing,
/// event and table, with an optional `WHEN`) describes.
fn refuse(db: &ContextDb, on: &str) {
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "CREATE TRIGGER refuse_planning_write {on}
             BEGIN SELECT RAISE(ABORT, '{REFUSED}'); END;"
        ))
    })
    .unwrap();
}

/// A watermark write: one that changes a schedule's stored watermark. The
/// engine's own settling of the schedule keeps it as it is.
const WATERMARK: &str = "BEFORE UPDATE OF watermark_json ON dream_schedules
     WHEN NEW.watermark_json IS NOT OLD.watermark_json";

/// One due run of `task` through the engine for [`PROJECT`] in `root`, the
/// task switched on in the bundled profile. Nothing is sent. Returns the
/// run's outcome, failure class and error.
async fn run_once(
    task: Box<dyn Task>,
    db: &Arc<ContextDb>,
    root: &str,
) -> (String, Option<String>, Option<String>) {
    let kind = task.kind();
    let engine = Arc::new(
        Engine::new("this", vec![task])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    let mut profile = crate::memory_profile::prompt_profile(None).unwrap();
    for declaration in profile.body["tasks"].as_array_mut().unwrap() {
        if declaration["kind"] == kind {
            declaration["enabled"] = serde_json::json!(true);
        }
    }
    let now = now_ms();
    engine.see_project(db, PROJECT, root, Arc::new(profile), &settings, now);
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET next_due_at = 1", []))
        .unwrap();
    let client = Arc::new(reading_client(&["p/a"], &[]));
    engine.tick(db, &client, &settings, now);
    for _ in 0..500 {
        if engine.is_idle_for_tests() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(client.children().is_empty(), "{kind}");
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT outcome, failure_class, error FROM dream_task_runs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    })
    .unwrap()
}

fn assert_failed_on_input(run: (String, Option<String>, Option<String>)) {
    let (outcome, class, error) = run;
    assert_eq!(
        (outcome.as_str(), class.as_deref()),
        ("failed", Some("input")),
        "{error:?}"
    );
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains(REFUSED)),
        "{error:?}"
    );
}

/// Docs upkeep's first run records the checkout's commit, and nothing else.
#[tokio::test]
async fn a_docs_commit_the_store_refuses_fails_the_run_on_its_input() {
    use crate::dreamer::checkout::tests::Repo;
    use crate::dreamer::tasks::maintain_docs::MaintainDocs;
    let repo = Repo::new(&[("ARCHITECTURE.md", "# Architecture\n")]);
    let (_dir, db) = store();
    refuse(&db, WATERMARK);
    let run = run_once(
        Box::new(MaintainDocs::default()),
        &db,
        repo.path().to_str().unwrap(),
    )
    .await;
    assert_failed_on_input(run);
}

/// One event of the project, too few for a pattern: reflect only moves its
/// watermark past it.
#[tokio::test]
async fn a_reflect_watermark_the_store_refuses_fails_the_run_on_its_input() {
    use crate::dreamer::tasks::reflect_events::ReflectEvents;
    let (dir, db) = store();
    let now = now_ms();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO session_projects(session_id, harness, project_path, updated_at)
             VALUES ('event-head', 'pi', ?1, ?2)",
            params![PROJECT, now],
        )?;
        conn.execute(
            "INSERT INTO compartment_events(id, session_id, compartment_id, kind, at_compartment,
                                            fields_json, created_at, harness)
             VALUES (1, 'event-head', NULL, 'causal_incident', 1, ?1, ?2, 'pi')",
            params![
                r#"{"summary":"One event","affected_surface":"test","symptom":"test","cause_summary":"test","disposition":"workaround","evidence":"test"}"#,
                now - 1000
            ],
        )
    })
    .unwrap();
    refuse(&db, WATERMARK);
    let run = run_once(Box::new(ReflectEvents), &db, dir.path().to_str().unwrap()).await;
    assert_failed_on_input(run);
}

/// Two recent candidates asking the same question make a primer, and an
/// old one is pruned: the run's promotion, which the store refuses at the
/// new primer.
#[tokio::test]
async fn a_primer_promotion_the_store_refuses_fails_the_run_on_its_input() {
    use crate::dreamer::tasks::refresh_primers::promote::{tests::insert_candidate, Candidate};
    use crate::dreamer::tasks::refresh_primers::RefreshPrimers;
    let (dir, db) = store();
    let day = 24 * 60 * 60 * 1000;
    let now = now_ms();
    db.with_connection(|conn| {
        for (id, time) in [(1, now - 20 * day), (2, now - 10 * day), (3, 1)] {
            insert_candidate(
                conn,
                &Candidate {
                    id,
                    project: PROJECT.into(),
                    harness: "opencode".into(),
                    session: "ses-1".into(),
                    question: "How do leases expire".into(),
                    normalized: "how do leases expire".into(),
                    compartment_start: Some(10),
                    compartment_end: Some(20),
                    start_message_id: format!("m{id}a"),
                    end_message_id: format!("m{id}b"),
                    source_time: time,
                    embedding: None,
                    model: None,
                },
            );
        }
    });
    refuse(&db, "BEFORE INSERT ON primers");
    let run = run_once(Box::new(RefreshPrimers), &db, dir.path().to_str().unwrap()).await;
    assert_failed_on_input(run);
}

/// One observation about the person that waited past thirty days: the
/// review only takes it out of review.
#[tokio::test]
async fn an_observation_decay_the_store_refuses_fails_the_run_on_its_input() {
    use crate::dreamer::tasks::review_user_memories::{ReviewUserMemories, OBSERVATION_TTL_MS};
    let (dir, db) = store();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_observations(id, content, session_id, created_at)
             VALUES (1, 'Prefers short replies', 'ses_a', ?1)",
            [now_ms() - OBSERVATION_TTL_MS - 24 * 60 * 60 * 1000],
        )
    })
    .unwrap();
    refuse(&db, "BEFORE UPDATE OF consumed_at ON memory_observations");
    let run = run_once(
        Box::new(ReviewUserMemories),
        &db,
        dir.path().to_str().unwrap(),
    )
    .await;
    assert_failed_on_input(run);
}
