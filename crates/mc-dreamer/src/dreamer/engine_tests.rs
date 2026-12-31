use std::sync::Arc;

use cortexkit_role_llm_runner::run::{states, RunReason, RunStatus};
use rusqlite::params;
use serde_json::json;

use super::*;
use crate::dreamer::cron;
use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};
use crate::dreamer::task::{Applied, Batch, Task, TaskContext};
use crate::summary::fit::Window;

#[cfg(unix)]
#[path = "engine_restart_tests.rs"]
pub mod restart_tests;

#[path = "engine_put_aside_tests.rs"]
mod put_aside_tests;

const PROJECT: &str = "pj-test";
/// A folder that exists, for a project whose tasks read none of its files:
/// a run starts only in a folder that exists.
pub(super) const FOLDER: &str = env!("MC_MODULE_MANIFEST_DIR");

/// A classify-memories stand-in: `batches` batches, each accepting only the
/// reply `"ok"` and writing one row naming its run when applied.
struct Fake {
    batches: usize,
}

struct FakeBatch(usize);

impl Task for Fake {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok((0..self.batches)
            .map(|index| Box::new(FakeBatch(index)) as Box<dyn Batch>)
            .collect())
    }
}

impl run::TaskInput for FakeBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some(format!("batch {}", self.0))
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        (reply == "ok")
            .then_some(())
            .ok_or_else(|| format!("not ok: {reply}"))
    }
}

impl Batch for FakeBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        run: i64,
    ) -> Result<Applied, String> {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS applied_batches(run INTEGER, batch INTEGER)")
            .and_then(|_| {
                tx.execute(
                    "INSERT INTO applied_batches(run, batch) VALUES (?1, ?2)",
                    params![run, self.0 as i64],
                )
            })
            .map_err(|error| error.to_string())?;
        Ok(Applied {
            proposed: 2,
            applied: 1,
            dropped: vec![crate::dreamer::dropped::Dropped::unclassified(format!(
                "batch {} dropped one",
                self.0
            ))],
        })
    }
}

fn store() -> (tempfile::TempDir, Arc<ContextDb>) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, Arc::new(db))
}

fn engine(batches: usize) -> Arc<Engine> {
    Arc::new(
        Engine::new("this", vec![Box::new(Fake { batches })])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    )
}

fn profile() -> Arc<Profile> {
    Arc::new(crate::memory_profile::prompt_profile(None).unwrap())
}

#[test]
fn the_summary_only_key_cannot_enter_the_nightly_project_list() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY as KEY;
    let (_dir, db) = store();
    let engine = engine(1);
    engine.see_refused_project(KEY, "no project");
    assert!(!engine.refused.lock().unwrap().contains_key(KEY));
    engine.see_project(&db, KEY, FOLDER, profile(), &Settings::default(), 1);
    assert!(!engine.projects.lock().unwrap().contains_key(KEY));
    let schedules: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM dream_schedules", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(schedules, 0);
}

/// Make every schedule due now.
fn make_due(db: &ContextDb) {
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET next_due_at = 1", []))
        .unwrap();
}

fn schedule(db: &ContextDb) -> (String, Option<String>, Option<String>, Option<i64>) {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT task, last_status, last_error, next_due_at FROM dream_schedules",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
    })
    .unwrap()
}

/// Each run's task, outcome, proposed and applied counts, and dropped list.
type RunRow = (String, Option<String>, i64, i64, Option<String>);

fn runs(db: &ContextDb) -> Vec<RunRow> {
    db.with_connection(|conn| {
        conn.prepare("SELECT task, outcome, proposed, applied, dropped_json FROM dream_task_runs ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
    })
    .unwrap()
}

fn locks(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.query_row("SELECT COUNT(*) FROM dream_locks", [], |row| row.get(0))
    })
    .unwrap()
}

#[tokio::test]
async fn pack_switch_during_second_batch_admission_replans_with_remaining_budget() {
    let (_dir, db) = store();
    let engine = engine(2);
    let old = profile();
    let context = crate::memory_profile::visibility_tests::coding_child_context().await;
    let new = Arc::new(crate::memory_profile::prompt_profile(Some(&context)).unwrap());
    assert_ne!(old.digest, new.digest);
    let settings = Settings {
        budget_tokens: 100_000,
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, old, &settings, 1);
    make_due(&db);
    let mut client = Client::new(
        &["p/a"],
        &[Ends::Spent("ok", 45_000), Ends::Spent("ok", 55_000)],
    );
    let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    client.before_child_temperature = Some(Box::new({
        let (engine, db, settings, probes) =
            (engine.clone(), db.clone(), settings.clone(), probes.clone());
        move |_| {
            if probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                engine.see_project(&db, PROJECT, FOLDER, new.clone(), &settings, now_ms());
            }
        }
    }));
    let client = Arc::new(client);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(
        client.sends.lock().unwrap().len(),
        1,
        "the held second input was sent"
    );
    assert_eq!(runs(&db)[0].1.as_deref(), Some("pack_changed"));
    assert_eq!(runs(&db)[0].3, 1, "the committed first batch was lost");
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms() + 1)
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 2);
    assert_eq!(runs(&db)[1].1.as_deref(), Some("budget_stopped"));
    assert_eq!(runs(&db)[1].3, 1);
}

#[test]
fn a_project_gets_a_schedule_for_each_task_its_profile_declares_and_the_module_runs() {
    let (_dir, db) = store();
    let engine = engine(1);
    let now = now_ms();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), now);
    let (task, status, _, due) = schedule(&db);
    // The bundled profile declares many tasks; only the one this engine
    // implements is scheduled, at its default time.
    assert_eq!((task.as_str(), status), ("swe:classify-memories", None));
    assert_eq!(
        due,
        cron::next_due(default_schedule("classify-memories"), now)
    );

    // A person's schedule replaces the default; "" switches the task off.
    let mut settings = Settings::default();
    settings
        .schedules
        .insert("classify-memories".into(), String::new());
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
    assert_eq!(schedule(&db).3, None);
}

#[tokio::test]
async fn a_new_person_task_carrier_waits_until_its_pack_is_checked() {
    use crate::dreamer::tasks::review_user_memories::ReviewUserMemories;

    let (_dir, db) = store();
    let engine = Arc::new(Engine::new("this", vec![Box::new(ReviewUserMemories)]));
    let settings = Settings::default();
    let now = now_ms();
    for project in ["first", "second"] {
        engine.see_project(&db, project, FOLDER, profile(), &settings, now);
    }
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET next_due_at=?1 WHERE level='global'",
            [now],
        )
    })
    .unwrap();
    let due = engine.due_packs(&db, &settings, now).unwrap();
    assert_eq!(due.projects, BTreeSet::from(["first".into()]));
    engine.see_refused_project("first", "the pack is blocked");
    let client = Arc::new(Client::new(&[], &[]));
    engine.tick_checked(&db, &client, &settings, now, Some(&due.projects));
    assert!(
        !engine
            .running
            .lock()
            .unwrap()
            .contains_key(&OwnerKey::global()),
        "the replacement has not been checked this round"
    );
    let next = engine.due_packs(&db, &settings, now).unwrap();
    assert_eq!(next.projects, BTreeSet::from(["second".into()]));
    engine.tick_checked(&db, &client, &settings, now, Some(&next.projects));
    assert!(engine
        .running
        .lock()
        .unwrap()
        .contains_key(&OwnerKey::global()));
}

#[tokio::test]
async fn compress_cues_sends_work_only_when_the_projects_mural_is_enabled() {
    use crate::dreamer::tasks::compress_cues::CompressCues;

    for enabled in [false, true] {
        let (_dir, db) = store();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                                      normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (1, 'project', ?1, 'swe:architecture', 'ARCHITECTURE', 'Gate deploys on a review.', 'test', 0, 0, 0, 0)",
                [PROJECT],
            )
        }).unwrap();
        let engine = Arc::new(
            Engine::new("this", vec![Box::new(CompressCues)])
                .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
                .with_mural_enabled(Arc::new(move |root, project| {
                    assert_eq!((root, project), (FOLDER, PROJECT));
                    enabled
                })),
        );
        let client = Arc::new(Client::new(
            &["p/a"],
            &[Ends::Reply(
                "<cues><cue id=\"1\">Review before deploy</cue></cues>",
            )],
        ));
        let settings = Settings::default();
        engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
        make_due(&db);
        DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
            .settled(&engine)
            .await;

        assert_eq!(client.children().len(), usize::from(enabled));
        if !enabled {
            let (outcome, error): (String, String) = db
                .with_connection(|conn| {
                    conn.query_row("SELECT outcome, error FROM dream_task_runs", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                })
                .unwrap();
            assert_eq!(
                (outcome.as_str(), error.as_str()),
                ("nothing_to_do", "mural is not enabled")
            );
        }
    }
}

#[tokio::test]
async fn compress_cues_repairs_only_refused_cues_in_the_same_child() {
    let (_dir, db, engine) = due_cue_run(&["Review changes.", "Gate deploys on a review."]);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent(
                "<cues><cue id=\"1\">Review changes</cue><cue id=\"2\">abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz</cue></cues>",
                100,
            ),
            Ends::Spent("<cues><cue id=\"2\">Review before deploy</cue></cues>", 200),
        ],
    ));
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].0.session, sends[1].0.session);
    assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
    assert_eq!(
        sends[1].1.runner_params["system"],
        sends[0].1.runner_params["system"]
    );
    assert!(sends[1].1.runner_params.get("tools").is_none());
    let prompt = sends[1].1.prompt.as_deref().unwrap();
    assert!(prompt.contains("memory 2: over-budget 52>50"), "{prompt}");
    assert!(!prompt.contains("memory 1") && !prompt.contains("Review changes"));
    assert_eq!(
        cue_run_rows(&db),
        [
            (1, Some("Review changes".into()), 0),
            (2, Some("Review before deploy".into()), 0)
        ]
    );
    let (proposed, applied, input): (i64, i64, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT proposed, applied, input_tokens FROM dream_task_runs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!((proposed, applied, input), (2, 2, 300));
}

#[tokio::test]
async fn compress_cues_stops_after_two_refused_repairs_and_counts_one_night() {
    let (_dir, db, engine) = due_cue_run(&["Never publish unfinished reviews."]);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Reply("<cues><cue id=\"1\">abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz</cue></cues>"),
            Ends::Reply("<cues><cue id=\"1\">Never publish</cue></cues>"),
            Ends::Reply("<cues><cue id=\"1\">⊘publish</cue></cues>"),
        ],
    ));
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 3);
    assert!(sends
        .iter()
        .all(|(child, _)| child.session == sends[0].0.session));
    assert_ne!(sends[1].1.send_id, sends[2].1.send_id);
    let second = sends[2].1.prompt.as_deref().unwrap();
    assert!(
        second.contains("memory 1: prohibition-missing-marker"),
        "{second}"
    );
    assert_eq!(cue_run_rows(&db), [(1, None, 1)]);
    let dropped: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT dropped_json FROM dream_task_runs", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert!(dropped.contains("polarity-missing-mechanism"), "{dropped}");
}

pub async fn compress_cues_reports_written_cues_as_changes_without_undo_history(
    read: fn(
        std::path::PathBuf,
    )
        -> futures_util::future::BoxFuture<'static, (serde_json::Value, serde_json::Value)>,
) {
    use crate::mural::content_hash;

    const CONTENT: &str = "Review staged changes before release.";
    const LONG_CUE: &str = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz";
    let (_dir, db, engine) = due_cue_run(&[CONTENT; 23]);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET mural_cue_hash = ?1, mural_cue_rejection_count = 2 WHERE id = 17",
            [content_hash(CONTENT)],
        )
    })
    .unwrap();
    let manifest = |ids: std::ops::RangeInclusive<i64>| -> &'static str {
        let body = ids
            .map(|id| {
                let cue = if id <= 16 {
                    "Review before release"
                } else {
                    LONG_CUE
                };
                format!("<cue id=\"{id}\">{cue}</cue>")
            })
            .collect::<String>();
        Box::leak(format!("<cues>{body}</cues>").into_boxed_str())
    };
    let repair = manifest(17..=23);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent(manifest(1..=23), 100),
            Ends::Spent(repair, 150),
            Ends::Spent(repair, 200),
        ],
    ));
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    db.with_connection(|conn| conn.execute_batch(
        "UPDATE dream_task_runs SET started_at = 1700020000000, ended_at = 1700020001000;
         INSERT INTO dream_task_runs (id, task, kind, level, owner_id, profile, started_at, ended_at,
                                      outcome, proposed, applied, dropped_json, batches_json, input_tokens, output_tokens)
         SELECT 2, task, kind, level, owner_id, profile, started_at, ended_at,
                outcome, proposed + 1, applied + 1, dropped_json, batches_json, input_tokens, output_tokens
         FROM dream_task_runs WHERE id = 1;
         INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json)
         SELECT owner_id, 'dream-run:2:curate:0', 'curate', '{}', 1700020000500,
                '{\"rows\":[{\"memoryId\":24,\"before\":{\"status\":\"active\",\"content\":\"Old rule\"},\"after\":{\"status\":\"active\",\"content\":\"New rule\"}}]}'
         FROM dream_task_runs WHERE id = 2;",
    )).unwrap();
    let (cue_only, mixed) = read(db.path.clone()).await;
    db.with_connection(|conn| {
        use crate::memory_writes::person::{plan_run_undo, OwnerRef};
        let owner = OwnerRef {
            level: "project".into(),
            owner_id: PROJECT.into(),
        };
        let plan = plan_run_undo(conn, &owner, 1).unwrap();
        assert!(plan.restore.is_empty() && plan.mappings.is_empty());
    });
    let run = &cue_only["run"];
    assert_eq!(
        (run["applied"].as_i64(), run["proposed"].as_i64()),
        (Some(17), Some(23))
    );
    assert_eq!(cue_run_rows(&db)[16], (17, Some(CONTENT.into()), 0));
    assert_eq!(
        run["changed_memory_ids"],
        json!((1..=17).collect::<Vec<_>>())
    );
    assert_eq!(
        run["changes"],
        json!({"written": 0, "merged": 0, "archived": 0})
    );
    assert_eq!(run["changed_memories"][0], json!({"id": 1}));
    let fallback = &run["changed_memories"][16];
    assert_eq!(fallback["id"], 17);
    assert!(fallback.get("action").is_none());
    let note = fallback["note"].as_str().unwrap();
    assert!(
        note.contains("fallback") && note.contains("over-budget 52>50"),
        "{note}"
    );
    let dropped: Vec<_> = run["dropped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["memory_id"].as_i64().unwrap())
        .collect();
    assert_eq!(dropped, (18..=23).collect::<Vec<_>>());
    let mixed_run = &mixed["run"];
    assert_eq!(
        mixed_run["changes"],
        json!({"written": 1, "merged": 0, "archived": 0})
    );
    assert_eq!(
        mixed_run["changed_memory_ids"],
        json!((1..=17).chain([24]).collect::<Vec<_>>())
    );
    assert_eq!(mixed_run["changed_memories"][16], *fallback);
    assert_eq!(
        mixed_run["changed_memories"][17],
        json!({"id": 24, "action": "rewritten"})
    );

    if let Some(dir) = std::env::var_os("MC_CUE_RUN_SAMPLE_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, id, result) in [("cue-only", 1, cue_only), ("mixed", 2, mixed)] {
            let sample = json!({
                "name": name,
                "request": {"method": "dreamer.run", "params": {"id": id}},
                "response": {"result": result},
            });
            std::fs::write(dir.join(format!("{name}.json")), format!("{sample:#}\n")).unwrap();
        }
    }
}

#[tokio::test]
async fn compress_cues_does_not_send_a_repair_after_spending_the_budget() {
    let (_dir, db, engine) = due_cue_run(&["Review changes."]);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Spent(
            "<cues><cue id=\"1\">abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz</cue></cues>",
            150,
        )],
    ));
    let settings = Settings {
        budget_tokens: 100,
        ..Settings::default()
    };
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

    assert_eq!(client.children().len(), 1);
    assert_eq!(runs(&db)[0].1.as_deref(), Some("budget_stopped"));
    assert_eq!(cue_run_rows(&db), [(1, None, 0)]);
}

fn due_cue_run(contents: &[&str]) -> (tempfile::TempDir, Arc<ContextDb>, Arc<Engine>) {
    use crate::dreamer::tasks::compress_cues::CompressCues;

    let (dir, db) = store();
    db.with_connection(|conn| -> rusqlite::Result<()> {
        for (index, content) in contents.iter().enumerate() {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                                      normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, 'swe:architecture', 'ARCHITECTURE', ?3, ?1, 0, 0, 0, 0)",
                rusqlite::params![index as i64 + 1, PROJECT, content],
            )?;
        }
        Ok(())
    }).unwrap();
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(CompressCues)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
            .with_mural_enabled(Arc::new(|_, _| true)),
    );
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    (dir, db, engine)
}

fn cue_run_rows(db: &ContextDb) -> Vec<(i64, Option<String>, i64)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT id, mural_cue, mural_cue_rejection_count FROM memories ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

#[tokio::test]
async fn a_due_task_sends_each_batch_and_applies_each_accepted_reply() {
    let (_dir, db) = store();
    let engine = engine(2);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Reply("ok"), Ends::Reply("ok")],
    ));
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);

    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    // Each batch had a child of its own, named after the run and the batch.
    assert_eq!(client.children(), ["mc-dream:1.0:0.0", "mc-dream:1.1:0.0"]);
    let applied: Vec<(i64, i64)> = db
        .with_connection(|conn| {
            conn.prepare("SELECT run, batch FROM applied_batches ORDER BY batch")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
        })
        .unwrap();
    assert_eq!(applied, [(1, 0), (1, 1)]);
    assert_eq!(
        runs(&db),
        [(
            "swe:classify-memories".into(),
            Some("applied".into()),
            4,
            2,
            Some(json!(["batch 0 dropped one", "batch 1 dropped one"]).to_string())
        )]
    );
    let (_, status, error, due) = schedule(&db);
    assert_eq!((status.as_deref(), error), (Some("applied"), None));
    assert!(due.unwrap() > now_ms());
    assert_eq!(locks(&db), 0);
}

#[tokio::test]
async fn a_nightly_send_refused_outcome_unknown_is_not_due_until_the_next_slot() {
    const CRON: &str = "0 3 * * *";

    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a", "p/b"], &[Ends::Reply("ok")]));
    client
        .send_errors
        .lock()
        .unwrap()
        .push_back(crate::client::ClientError::refused(
            crate::client::OUTCOME_UNKNOWN,
            "the runner cannot recover the outcome",
        ));
    let settings = Settings::default();
    let now = now_ms();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET schedule = ?1, next_due_at = ?2",
            params![CRON, now],
        )
    })
    .unwrap();
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;

    assert_eq!(
        client.sends.lock().unwrap().len(),
        1,
        "no other route repeats the request"
    );
    let (_, status, error, due) = schedule(&db);
    assert_eq!(status.as_deref(), Some("failed"));
    assert!(error.unwrap().contains("outcome_unknown"));
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let failed_at: i64 =
            conn.query_row("SELECT ended_at FROM dream_task_runs", [], |row| row.get(0))?;
        let slot = cron::next_due(CRON, failed_at).unwrap();
        assert_eq!(due, Some(slot));
        assert!(store::due(conn, slot - 1)?.is_empty());
        assert_eq!(store::due(conn, slot)?.len(), 1);
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn a_lost_named_nightly_run_waits_for_the_next_slot() {
    use cortexkit_role_llm_runner::run::RunResult;

    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(
        &["p/a", "p/b"],
        &[
            Ends::Result(Box::new(RunResult::new("run", "unknown"))),
            Ends::Reply("ok"),
        ],
    ));
    let settings = Settings::default();
    let now = now_ms();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    assert_eq!(
        client.children().len(),
        1,
        "no other route repeats the batch after the accepted run was lost: {:?}",
        client.children()
    );
    assert_eq!(schedule(&db).1.as_deref(), Some("failed"));
}

/// A memory task whose one batch journals a decision about a memory of
/// [`PROJECT`], as every memory task's apply does.
struct Journaling;

struct JournalingBatch;

impl Task for Journaling {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(JournalingBatch)])
    }
}

impl run::TaskInput for JournalingBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

impl Batch for JournalingBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        run: i64,
    ) -> Result<Applied, String> {
        tx.execute(
            "INSERT INTO memory_journal(project_path, decision_key, operation, receipt_json, applied_at)
             VALUES (?1, ?2, 'classify', '{}', 1)",
            params![PROJECT, format!("dream:{run}")],
        )
        .map_err(|error| error.to_string())?;
        Ok(Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

pub async fn apply_journaling_task(db: Arc<ContextDb>) -> &'static str {
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(Journaling)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("applied"));
    PROJECT
}

#[tokio::test]
async fn an_unseen_project_or_one_already_running_starts_nothing() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    // A due task of a project no session has set up in this process waits.
    engine.projects.lock().unwrap().clear();
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(schedule(&db).1, None);
}

#[tokio::test]
async fn another_writers_lock_leaves_the_slot_due_without_a_record() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    db.with_connection(|conn| {
        store::lock(
            conn,
            &OwnerKey::project(PROJECT),
            "other",
            "swe:curate",
            now_ms(),
            now_ms() + 60_000,
        )
    })
    .unwrap();

    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());
    let (_, status, error, due) = schedule(&db);
    assert_eq!((status, error, due), (None, None, Some(1)));
    // The other writer's lock stays.
    assert_eq!(locks(&db), 1);

    // Once that writer is done, the next round runs the same slot.
    db.with_connection(|conn| store::unlock(conn, &OwnerKey::project(PROJECT), "other"))
        .unwrap();
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(runs(&db)[0].1.as_deref(), Some("applied"));
}

#[tokio::test]
async fn a_spent_budget_stops_the_run_before_its_next_batch() {
    let (_dir, db) = store();
    let engine = engine(2);
    let client = Arc::new(Client::new(&["p/a"], &[]));
    let settings = Settings {
        budget_tokens: 0,
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(runs(&db)[0].1.as_deref(), Some("budget_stopped"));
    assert_eq!(schedule(&db).1.as_deref(), Some("budget_stopped"));
}

#[tokio::test]
async fn a_settled_attempt_that_spends_the_budget_cannot_send_a_fallback() {
    let (_dir, db) = store();
    let engine = engine(1);
    let settings = Settings {
        budget_tokens: 60_000,
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    let client = Arc::new(Client::new(
        &["p/a", "p/b"],
        &[Ends::Spent("no", 70_000), Ends::Spent("ok", 30_000)],
    ));
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.children().len(), 1);
    let (outcome, input): (String, u64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT outcome, input_tokens FROM dream_task_runs",
                [],
                |row| Ok((row.get(0)?, mc_base::storage_values::read_unsigned(row, 1)?)),
            )
        })
        .unwrap();
    assert_eq!((outcome.as_str(), input), ("budget_stopped", 70_000));
}

#[tokio::test]
async fn fallback_and_unsuccessful_batches_count_in_the_run_total() {
    for (ends, budget_tokens, expected) in [
        (
            vec![Ends::Spent("no", 70_000), Ends::Spent("ok", 30_000)],
            90_000,
            "budget_stopped",
        ),
        (
            vec![Ends::Spent("no", 70_000), Ends::Spent("also no", 30_000)],
            110_000,
            "failed",
        ),
        (
            vec![Ends::SpentFull((now_ms() + 120_000) as u64, 100_000)],
            90_000,
            "waiting",
        ),
    ] {
        let (_dir, db) = store();
        let engine = engine(2);
        let settings = Settings {
            budget_tokens,
            ..Settings::default()
        };
        engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
        make_due(&db);
        let client = Arc::new(Client::new(&["p/a", "p/b"], &ends));
        DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
            .settled(&engine)
            .await;
        let (outcome, input): (String, u64) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, input_tokens FROM dream_task_runs",
                    [],
                    |row| Ok((row.get(0)?, mc_base::storage_values::read_unsigned(row, 1)?)),
                )
            })
            .unwrap();
        assert_eq!((outcome.as_str(), input), (expected, 100_000));
        assert_eq!(client.children().len(), ends.len());
    }
}

#[tokio::test]
async fn account_waits_share_the_scheduled_occurrences_token_budget() {
    use chrono::Timelike;

    let (_dir, db) = store();
    let engine = engine(3);
    // Leave enough time before the next cron slot for the account to reset.
    let hour = (chrono::Local::now().hour() + 2) % 24;
    let settings = Settings {
        budget_tokens: 20_000_000,
        schedules: [("classify-memories".into(), format!("0 {hour} * * *"))].into(),
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    let spent = || {
        db.with_connection(|conn| {
            conn.prepare(
                "SELECT outcome, input_tokens + output_tokens FROM dream_task_runs ORDER BY id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    mc_base::storage_values::read_unsigned::<u64>(row, 1)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
    };

    let now = now_ms();
    let reset = now + 5 * 60_000;
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::SpentFull(reset as u64, 12_000_000)],
    ));
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    assert_eq!(spent(), [("waiting".into(), 12_000_000)]);
    assert_eq!(schedule(&db).3, Some(reset));

    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent("ok", 8_000_000),
            Ends::Spent("ok", 8_000_000),
            Ends::Spent("ok", 8_000_000),
        ],
    ));
    DispatchFence::tick(&engine, &db, &client, &settings, schedule(&db).3.unwrap())
        .settled(&engine)
        .await;
    let expected = [
        ("waiting".into(), 12_000_000),
        ("budget_stopped".into(), 8_000_000),
    ];
    assert_eq!(spent(), expected);
    assert_eq!(client.children().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn account_reroute_waits_until_routing_reset_then_selects_again() {
    use chrono::Timelike;

    let (_dir, db) = store();
    let engine = engine(1);
    // A waiting task is due at its next cron slot or at the reset, whichever
    // comes first. Put the slot at least an hour away, so the default slot
    // cannot fall inside the ten-minute wait when the test runs just before it.
    let hour = (chrono::Local::now().hour() + 2) % 24;
    let settings = Settings {
        schedules: [("classify-memories".into(), format!("0 {hour} * * *"))].into(),
        ..Settings::default()
    };
    let now = now_ms();
    let reset = now + 10 * 60_000;
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
    make_due(&db);
    let client = Arc::new(Client::new(&[], &[Ends::Reply("ok")]));
    client
        .send_errors
        .lock()
        .unwrap()
        .push_back(run::tests::long_account_limit());
    client.route_script.lock().unwrap().extend([
        Ok("p/a"),
        Err(crate::routing::RouteError {
            code: "no_route".into(),
            message: "every rung is walled".into(),
            detail: Some(json!({"reason": "quota_or_cooldown", "reset_at_ms": reset})),
        }),
        Ok("p/b"),
    ]);
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    assert_eq!(schedule(&db).3, Some(reset));
    assert_eq!(client.selects.lock().unwrap().len(), 2);
    DispatchFence::tick(&engine, &db, &client, &settings, reset - 1)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 2);
    DispatchFence::tick(&engine, &db, &client, &settings, reset)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 3);
    assert_eq!(
        *client.reports.lock().unwrap(),
        ["decision-a cancelled", "decision-b completed"]
    );
}

#[tokio::test(start_paused = true)]
async fn route_retry_only_brings_forward_an_initial_no_model_wait() {
    use chrono::Timelike;

    for (after_send, reason, hint, retired, early) in [
        (false, "no_available_model", true, false, true),
        (false, "no_available_model", false, false, false),
        (true, "no_available_model", true, false, false),
        (false, "quota_or_cooldown", true, false, false),
        (false, "no_available_model", true, true, false),
    ] {
        let (_dir, db) = store();
        let engine = engine(1);
        let hour = (chrono::Local::now().hour() + 4) % 24;
        let settings = Settings {
            schedules: [("classify-memories".into(), format!("0 {hour} * * *"))].into(),
            ..Settings::default()
        };
        let now = now_ms();
        let reset = now + 10 * 60_000;
        engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
        make_due(&db);
        let client = Arc::new(Client::new(&[], &[Ends::Reply("ok")]));
        let refusal = Err(crate::routing::RouteError {
            code: "no_route".into(),
            message: "no adequate route".into(),
            detail: Some(json!({"reason": reason, "reset_at_ms": reset})),
        });
        if after_send {
            client
                .send_errors
                .lock()
                .unwrap()
                .push_back(run::tests::long_account_limit());
            client.route_script.lock().unwrap().push_back(Ok("p/a"));
        }
        client
            .route_script
            .lock()
            .unwrap()
            .extend([refusal, Ok("p/b")]);
        DispatchFence::tick(&engine, &db, &client, &settings, now)
            .settled(&engine)
            .await;
        assert_eq!(schedule(&db).3, Some(reset));
        let prior_selects = client.selects.lock().unwrap().len();
        assert_eq!(prior_selects, if after_send { 2 } else { 1 });
        let receipt = now_ms() + 1;
        if hint {
            engine.retry_routes(&db, receipt);
            assert_eq!(
                schedule(&db).3,
                Some(reset),
                "the notice alone moved the slot"
            );
            assert_eq!(client.selects.lock().unwrap().len(), prior_selects);
        }

        let cycle = receipt + 60_000;
        let checked = engine.due_packs(&db, &settings, cycle).unwrap().projects;
        assert_eq!(checked.contains(PROJECT), early || retired);
        assert_eq!(
            schedule(&db).3,
            Some(reset),
            "checking the pack moved the timer"
        );
        if retired {
            engine.see_refused_project(PROJECT, "the former carrier no longer has a pack");
        }
        let (dispatch, fence) = DispatchFence::observe(&client);
        engine.tick_checked(&db, &dispatch, &settings, cycle, Some(&checked));
        drop(dispatch);
        fence.settled(&engine).await;
        assert_eq!(
            client.selects.lock().unwrap().len(),
            prior_selects + usize::from(early)
        );
        if retired {
            assert_eq!(schedule(&db).3, Some(reset));
            engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, cycle);
        }

        DispatchFence::tick(&engine, &db, &client, &settings, reset)
            .settled(&engine)
            .await;
        assert_eq!(client.selects.lock().unwrap().len(), prior_selects + 1);
        assert_eq!(runs(&db).len(), 2);
        assert_eq!(runs(&db)[1].1.as_deref(), Some("applied"));
    }
}

#[tokio::test(start_paused = true)]
async fn route_retry_serializes_waits_sharing_an_owner() {
    use chrono::Timelike;

    let (_dir, db) = store();
    let kinds = ["classify-memories", "curate"];
    let engine = Arc::new(
        Engine::new(
            "this",
            kinds
                .map(|kind| Box::new(Kinded(kind)) as Box<dyn Task>)
                .into(),
        )
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let hour = (chrono::Local::now().hour() + 4) % 24;
    let settings = Settings {
        schedules: kinds
            .into_iter()
            .map(|kind| (kind.into(), format!("0 {hour} * * *")))
            .collect(),
        ..Settings::default()
    };
    let now = now_ms();
    let fallback = now + 10 * 60_000;
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, now);
    make_due(&db);
    let mut client = Client::new(&[], &[]);
    client.refuse = Some(crate::routing::RouteError {
        code: "no_route".into(),
        message: "no available model".into(),
        detail: Some(json!({"reason": "no_available_model", "reset_at_ms": fallback})),
    });
    let client = Arc::new(client);
    for _ in 0..2 {
        DispatchFence::tick(&engine, &db, &client, &settings, now)
            .settled(&engine)
            .await;
    }
    let tasks = || {
        runs(&db)
            .into_iter()
            .map(|(task, outcome, ..)| {
                assert_eq!(outcome.as_deref(), Some("waiting"));
                task
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(tasks(), ["swe:classify-memories", "swe:curate"]);

    // Both waits already exist, but a different task holds the owner at receipt.
    let owner = OwnerKey::project(PROJECT);
    assert!(engine.claim(std::slice::from_ref(&owner), "swe:other-task"));
    let receipt = now_ms() + 1;
    assert!(db
        .with_connection(|conn| store::lock(
            conn,
            &owner,
            "other",
            "swe:other-task",
            receipt - 1,
            fallback
        ))
        .unwrap());
    engine.retry_routes(&db, receipt);
    DispatchFence::tick(&engine, &db, &client, &settings, receipt + 60_000)
        .ended()
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 2);
    db.with_connection(|conn| store::unlock(conn, &owner, "other"))
        .unwrap();
    engine.release(std::slice::from_ref(&owner));

    for (minutes, selects) in [(2, 3), (3, 4), (4, 4)] {
        let cycle = receipt + minutes * 60_000;
        let checked = engine.due_packs(&db, &settings, cycle).unwrap().projects;
        let (dispatch, fence) = DispatchFence::observe(&client);
        engine.tick_checked(&db, &dispatch, &settings, cycle, Some(&checked));
        drop(dispatch);
        fence.settled(&engine).await;
        assert_eq!(
            client.selects.lock().unwrap().len(),
            selects,
            "round {minutes}"
        );
    }
    assert_eq!(
        tasks(),
        [
            "swe:classify-memories",
            "swe:curate",
            "swe:classify-memories",
            "swe:curate"
        ]
    );
    assert!(client.sends.lock().unwrap().is_empty());
}

fn own_app_curate_fixture(db: &ContextDb) -> Arc<Engine> {
    db.with_connection(|conn| {
        for id in 1..=4_i64 {
            let content = format!("Made-up rule {id}.");
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                      first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, 'swe:project-rules', 'PROJECT_RULES', ?3, ?4, 0, 0, 0, 0)",
                params![id, PROJECT, content, crate::memory_writes::normalized_hash(&content)],
            )?;
        }
        Ok::<(), rusqlite::Error>(())
    }).unwrap();
    Arc::new(
        Engine::new(
            "this",
            vec![Box::new(crate::dreamer::tasks::curate::Curate)],
        )
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    )
}

#[tokio::test]
async fn personal_guard_unrecordable_dispatch_never_asks_the_app() {
    use mc_ports::own_app::{test_support::Owner, OwnApp, Target};

    let (_dir, db) = store();
    let engine = Arc::new(own_app_curate_fixture(&db).for_personal_projects());
    let profile = profile();
    let settings = Settings::default();
    let now = now_ms();
    assert!(engine.learn_personal_project(&db, PROJECT, FOLDER, profile.clone(), &settings, now));
    make_due(&db);
    db.with_connection(|conn| conn.execute_batch(
        "CREATE TRIGGER replace_run_holder AFTER INSERT ON dream_task_runs BEGIN
             UPDATE dream_task_runs SET batches_json=json_set(batches_json,'$[0].scheduled_run.holder','other-holder') WHERE id=NEW.id;
         END;",
    )).unwrap();
    let owner = Arc::new(Owner::new(|_, _| {
        Ok(json!({"result":{"none":{"code":"app_closed","message":"closed","retryable":true}}}))
    }));
    let chat = cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "night");
    let app = OwnApp::new(
        owner.clone(),
        Target::Chat(chat),
        "magic-context.dream.curate",
    );
    let due = db
        .with_connection(|conn| store::due(conn, now))
        .unwrap()
        .remove(0);
    engine
        .run_due(
            &db,
            &app,
            &settings,
            due,
            PROJECT,
            FOLDER,
            &profile,
            DueStart::Scheduled,
        )
        .await;
    assert!(
        owner.calls().is_empty(),
        "the app was asked without a dispatch record"
    );
    assert_eq!(runs(&db)[0].1.as_deref(), Some("lock_lost"));
}

#[test]
fn personal_guard_declarations_admit_only_scheduled_project_tasks() {
    let profile = profile();
    let managed = Engine::new("managed", crate::dreamer::tasks());
    let personal = managed.for_personal_projects();
    let kinds = |engine: &Engine| {
        engine
            .declarations(&profile)
            .into_iter()
            .map(|task| task["kind"].as_str().unwrap())
            .collect::<Vec<_>>()
    };
    let managed_kinds = kinds(&managed);
    let personal_kinds = kinds(&personal);
    for kind in [
        "review-user-memories",
        "curate-workspace",
        "lift-workspace",
        "keeper",
    ] {
        assert!(managed_kinds.contains(&kind), "fixture must declare {kind}");
        assert!(
            !personal_kinds.contains(&kind),
            "personal nights must not declare {kind}"
        );
    }
    assert!(personal_kinds.contains(&"curate"));
}

#[tokio::test]
async fn own_app_curate_applies_its_batch_before_ending_the_conversation() {
    use mc_ports::own_app::{test_support::Owner, OwnApp, Target};

    let (_dir, db) = store();
    let engine = own_app_curate_fixture(&db);
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    let written = db.clone();
    let owner = Arc::new(Owner::new(move |method, params| {
        Ok(match method {
            "personal.task_model" => {
                assert_eq!(
                    params,
                    &json!({"task":"magic-context.dream.curate","chat":"nightly-fixture","tried":[]})
                );
                json!({"result":{"choice":{"provider":"test","model":"model","sign_in":"fixture", "context":400_000,"output":4_000,"source":"configured"}}})
            }
            "personal.task_run" => {
                assert_eq!(params["max_output_tokens"], 4_000);
                assert!(params["messages"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Made-up rule 1."));
                assert!(params.get("tools").is_none());
                json!({"result":{"task_id":params["task_id"],"state":"running"}})
            }
            "personal.task_result" => json!({"result":{"task_id":params["task_id"],"state":"done",
            "text":"<curate><archive id=\"1\" reason=\"one-off\" why=\"one fictitious room\"/></curate>","cut":false}}),
            "personal.task_end" => {
                let status: String = written
                    .with_connection(|conn| {
                        conn.query_row("SELECT status FROM memories WHERE id = 1", [], |row| {
                            row.get(0)
                        })
                    })
                    .unwrap();
                assert_eq!(
                    status, "archived",
                    "the conversation was deleted before the batch committed"
                );
                json!({"result":{"ended":true}})
            }
            _ => panic!("unexpected call {method}"),
        })
    }));
    let client = Arc::new(OwnApp::new(
        owner.clone(),
        Target::Chat(cortexkit_role_compaction::read::SessionRef::new(
            "thalamus-harness",
            "pi",
            "nightly-fixture",
        )),
        "magic-context.dream.curate",
    ));
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(
        owner
            .calls()
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        [
            "personal.task_model",
            "personal.task_run",
            "personal.task_result",
            "personal.task_end",
        ]
    );
    assert_eq!(runs(&db)[0].1.as_deref(), Some("applied"));
}

#[tokio::test]
async fn own_app_offline_for_an_hour_is_asked_at_most_four_times_for_curate() {
    app_curate_waits("offline", [0, 900_000, 1_800_000, 2_700_000].as_slice()).await;
}

#[tokio::test]
async fn own_app_closed_does_not_poll_for_a_night_and_only_its_notice_rearms() {
    app_curate_waits("app_closed", &[0]).await;
}

#[tokio::test]
async fn personal_nightly_cancellation_leaves_the_next_slot_and_does_not_open_a_role() {
    use cortexkit_role_compaction::read::SessionRef;
    use mc_ports::own_app::test_support::Owner;

    let (_dir, db) = store();
    let managed = own_app_curate_fixture(&db);
    let engine = Arc::new(managed.for_personal_projects());
    let settings = Settings::default();
    let now = now_ms();
    let chat = SessionRef::new("thalamus-harness", "pi", "deleted");
    let targets = [(PROJECT.to_owned(), chat.clone())].into_iter().collect();
    let client = Arc::new(Owner::new(|method, params| {
        assert_eq!(method, "personal.task_model");
        assert!(matches!(
            params["chat"].as_str(),
            Some("deleted" | "survivor")
        ));
        Ok(
            json!({"result":{"none":{"code":"chat_deleted","message":"The chat was deleted.","retryable":false}}}),
        )
    }));
    assert!(engine.learn_personal_project(&db, PROJECT, FOLDER, profile(), &settings, now));
    make_due(&db);
    let task = "swe:curate";
    let owner = OwnerKey::project(PROJECT);
    assert!(db
        .with_connection(|conn| store::lock(conn, &owner, "other-process", task, now, now + 60_000))
        .unwrap());
    engine.tick_personal(&db, &client, &settings, now, &targets, |_, _| true);
    while !engine.running.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    assert!(client.calls().is_empty());
    db.with_connection(|conn| store::unlock(conn, &owner, "other-process"))
        .unwrap();
    engine.tick_personal(&db, &client, &settings, now, &targets, |_, _| true);
    engine.tick_personal(&db, &client, &settings, now, &targets, |_, _| true);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !engine.running.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(client.calls().len(), 1);
    assert_eq!(client.calls()[0].1["chat"], "deleted");
    assert!(engine.app_chat_deleted(&db, &chat));
    assert_eq!(runs(&db)[0].1.as_deref(), Some("cancelled"));
    let due = db
        .with_connection(|conn| store::schedule_of(conn, &owner, task))
        .unwrap()
        .unwrap();
    assert_eq!(due.failures, 0);
    assert!(due.next_due_at > now);
    engine.tick_personal(
        &db,
        &client,
        &settings,
        due.next_due_at,
        &targets,
        |_, _| true,
    );
    assert!(engine.running.lock().unwrap().is_empty());
    assert_eq!(client.calls().len(), 1);
    let alternate = [(
        PROJECT.to_owned(),
        SessionRef::new("thalamus-harness", "opencode", "survivor"),
    )]
    .into_iter()
    .collect();
    engine.tick_personal(
        &db,
        &client,
        &settings,
        due.next_due_at,
        &alternate,
        |_, _| true,
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !engine.running.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(client.calls().len(), 2);
    assert_eq!(client.calls()[1].1["chat"], "survivor");
}

async fn app_curate_waits(code: &'static str, expected: &[i64]) {
    use crate::summary::account_wait::TEST_NOW_MS;
    use mc_ports::own_app::{test_support::Owner, OwnApp, Target};

    let (_dir, db) = store();
    let engine = own_app_curate_fixture(&db);
    let profile = profile();
    let settings = Settings::default();
    let start = now_ms();
    engine.see_project(&db, PROJECT, FOLDER, profile.clone(), &settings, start);
    make_due(&db);
    db.with_connection(|conn| {
        conn.execute("UPDATE dream_schedules SET schedule = '*/5 * * * *'", [])
    })
    .unwrap();
    let owner = Arc::new(Owner::new(move |method, _| {
        assert_eq!(method, "personal.task_model");
        Ok(json!({"result":{"none":{"code":code,"message":"Pi is unavailable","retryable":true}}}))
    }));
    let client = OwnApp::new(
        owner.clone(),
        Target::Chat(cortexkit_role_compaction::read::SessionRef::new(
            "thalamus-harness",
            "pi",
            "nightly-fixture",
        )),
        "magic-context.dream.curate",
    );
    let mut tried_at = Vec::new();
    let window = if code == "app_closed" { 12 } else { 1 } * 60 * 60_000;
    for offset in (0..window).step_by(30_000) {
        let at = start + offset;
        let due = db.with_connection(|conn| store::due(conn, at)).unwrap();
        for due in due {
            tried_at.push(offset);
            assert!(
                tried_at.len() <= expected.len(),
                "app was polled at {tried_at:?}"
            );
            TEST_NOW_MS
                .scope(
                    at,
                    engine.run_due(
                        &db,
                        &client,
                        &settings,
                        due,
                        PROJECT,
                        FOLDER,
                        &profile,
                        DueStart::Scheduled,
                    ),
                )
                .await;
        }
    }
    assert_eq!(tried_at, expected);
    assert_eq!(owner.calls().len(), tried_at.len());
    assert!(runs(&db)
        .iter()
        .all(|run| run.1.as_deref() == Some("waiting")));
    if code == "app_closed" {
        let at = start + window;
        let reopened = engine.for_personal_projects();
        reopened.load_app_waits(&db);
        assert!(reopened.app_closed_waiting("pi"));
        assert!(!reopened.app_closed_waiting("opencode2"));
        reopened.app_activity(&db, "opencode2", true, at);
        reopened.app_activity(&db, "opencode2", false, at);
        assert!(db
            .with_connection(|conn| store::due(conn, at))
            .unwrap()
            .is_empty());
        reopened.app_activity(&db, "pi", false, at);
        assert!(!reopened.app_closed_waiting("pi"));
        reopened.app_activity(&db, "pi", false, at + 1);
        let due = db.with_connection(|conn| store::due(conn, at)).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].next_due_at, at);
    }
}

#[test]
fn a_changed_setting_releases_the_holds_that_wait_for_one_and_no_other() {
    let (_dir, db) = store();
    let held = [
        ("model", r#"{"code":"cost_unknown","own_app_setup":"pi"}"#),
        (
            "tools",
            r#"{"code":"tools_unsupported","own_app_setup":"opencode2"}"#,
        ),
        ("closed", r#"{"code":"app_closed","own_app_setup":"pi"}"#),
        ("limit", r#"{"code":"account_limit"}"#),
        ("off", r#"{"code":"cost_unknown","own_app_setup":"pi"}"#),
        ("newer", r#"{"code":"cost_unknown","own_app_setup":"pi"}"#),
    ];
    db.with_connection(|conn| {
        let run = |project: &str, batch: &str| {
            conn.execute(
                "INSERT INTO dream_task_runs(level, owner_id, task, kind, profile, started_at, outcome, batches_json)
                 VALUES ('project', ?1, 'curate', 'curate', 'swe', 1, 'waiting', '[' || ?2 || ']')",
                [project, batch],
            )
            .unwrap();
        };
        for (project, batch) in held {
            conn.execute(
                "INSERT INTO dream_schedules(level, owner_id, task, schedule, last_status, next_due_at)
                 VALUES ('project', ?1, 'curate', ?2, 'waiting', NULL)",
                [project, if project == "off" { "" } else { "0 3 * * *" }],
            )
            .unwrap();
            run(project, batch);
        }
        run("newer", r#"{"code":"account_limit"}"#);
    });
    own_app_curate_fixture(&db).app_settings_changed(&db, 77);
    let released: Vec<(String, i64)> = db.with_connection(|conn| {
        conn.prepare(
            "SELECT owner_id, next_due_at FROM dream_schedules
              WHERE next_due_at IS NOT NULL ORDER BY owner_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    });
    assert_eq!(released, [("model".into(), 77), ("tools".into(), 77)]);
}

#[tokio::test]
async fn a_curate_run_stopped_by_its_budget_resumes_at_its_next_part() {
    let (_dir, db) = store();
    // Sixty-one rules make two parts of their category; one name makes a
    // part of a later category.
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for id in 1..=62_i64 {
            let (category, tag) = if id <= 61 {
                ("swe:project-rules", "PROJECT_RULES")
            } else {
                ("swe:naming", "NAMING")
            };
            let content = format!("Rule {id}.");
            tx.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                      first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0)",
                params![
                    id,
                    PROJECT,
                    category,
                    tag,
                    content,
                    crate::memory_writes::normalized_hash(&content)
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    });
    let engine = Arc::new(
        Engine::new(
            "this",
            vec![Box::new(crate::dreamer::tasks::curate::Curate)],
        )
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let spent = Settings {
        budget_tokens: 100,
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, profile(), &spent, 1);
    make_due(&db);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Spent(
            "<curate><archive id=\"1\" reason=\"one-off\" why=\"a room id\"/></curate>",
            150,
        )],
    ));
    DispatchFence::tick(&engine, &db, &client, &spent, now_ms())
        .settled(&engine)
        .await;

    // The first part was sent and applied; the tokens it used stop the run
    // before the second.
    assert_eq!(client.children(), ["mc-dream:1.0:0.0"]);
    let status: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT status FROM memories WHERE id = 1", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(status, "archived");
    let first = &runs(&db)[0];
    assert_eq!(
        (first.0.as_str(), first.1.as_deref(), first.2, first.3),
        ("swe:curate", Some("budget_stopped"), 1, 1)
    );
    assert_eq!(schedule(&db).1.as_deref(), Some("budget_stopped"));
    let watermark = || -> Option<Value> {
        db.with_connection(|conn| {
            conn.query_row("SELECT watermark_json FROM dream_schedules", [], |row| {
                row.get::<_, Option<String>>(0)
            })
        })
        .unwrap()
        .map(|text| serde_json::from_str(&text).unwrap())
    };
    assert_eq!(
        watermark(),
        Some(json!({"category": "swe:project-rules", "part": 2, "after": 60}))
    );

    // The next run starts at the second part and goes on to the end.
    make_due(&db);
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Reply("<curate></curate>"),
            Ends::Reply("<curate></curate>"),
        ],
    ));
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    let prompts: Vec<String> = client
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|(_, request)| request.prompt.clone().unwrap())
        .collect();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[0].contains("<memories part=\"2 of 2\">\n[61]\nRule 61.\n</memories>"),
        "{}",
        prompts[0]
    );
    assert!(prompts[1].starts_with("## Curate the `NAMING` memories"));
    assert!(prompts[1].contains("<memories part=\"1 of 1\">\n[62]\nRule 62.\n</memories>"));
    assert_eq!(runs(&db)[1].1.as_deref(), Some("nothing_to_do"));
    // Its last part leaves no resume point: the next run starts over.
    assert_eq!(watermark(), None);
}

#[tokio::test]
async fn an_account_wait_ends_the_run_as_a_wait_due_when_it_ends() {
    let capture = crate::test_log::capture();
    let (_dir, db) = store();
    let engine = engine(1);
    let mut client = Client::new(&["p/a"], &[]);
    // Inside the one-hour cap a routing wait has.
    let reset = now_ms() + 30 * 60_000;
    client.refuse = Some(crate::routing::RouteError {
        code: "no_route".into(),
        message: "every account is out".into(),
        detail: Some(json!({"reason": "quota_or_cooldown", "reset_at_ms": reset})),
    });
    let client = Arc::new(client);
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("waiting"));
    // The log names the reason, but not the other program's sentence.
    let log = capture.text();
    let ended = log
        .lines()
        .find(|line| line.contains("a task run ended"))
        .unwrap();
    assert!(ended.contains("outcome=waiting"), "{ended}");
    assert!(ended.contains("reason=no_route"), "{ended}");
    assert!(!ended.contains("every account is out"), "{ended}");
    let (_, status, _, due) = schedule(&db);
    assert_eq!(status.as_deref(), Some("waiting"));
    // Due when the wait ends, unless the next slot comes first.
    let slot = cron::next_due(default_schedule("classify-memories"), now_ms()).unwrap();
    assert_eq!(due, Some(slot.min(reset)));
}

#[tokio::test(start_paused = true)]
async fn a_spending_limit_ends_the_night_as_a_wait_that_names_it() {
    use cortexkit_role_llm_runner::run::{states, RunStatus};

    let (_dir, db) = store();
    let engine = engine(1);
    let reset = now_ms() + 9 * 60 * 60_000;
    let paused = crate::summary::spend_limit_fixture::paused(reset, None);
    let mut client = Client::new(&["p/a"], &[Ends::Result(Box::new(paused))]);
    client.status = Some(RunStatus::new(states::PAUSED));
    let client = Arc::new(client);
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
        .unwrap();
    let before = now_ms();
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), before)
        .settled(&engine)
        .await;
    let after = now_ms();
    let (outcome, error, failure_class, batches): (String, String, Option<String>, String) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT outcome, error, failure_class, batches_json FROM dream_task_runs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        })
        .unwrap();
    assert_eq!(
        (outcome.as_str(), error.as_str(), failure_class),
        ("waiting", "spend_limit", None)
    );
    let batches: serde_json::Value = serde_json::from_str(&batches).unwrap();
    assert_eq!(batches[0]["code"], "spend_limit");
    let next_try = batches[0]["wait_until"].as_i64().unwrap();
    assert!((before + 60 * 60_000..=after + 60 * 60_000).contains(&next_try));
    let slot = cron::next_due(default_schedule("classify-memories"), after).unwrap();
    let (_, status, _, due) = schedule(&db);
    assert_eq!(status.as_deref(), Some("waiting"));
    assert_eq!(due, Some(slot.min(next_try)));
    let failures: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT failures FROM dream_schedules", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(failures, 2, "neither counted nor reset");
    assert_eq!(locks(&db), 0);
    assert_eq!(client.cancels.lock().unwrap().len(), 1);
    assert_eq!(*client.reports.lock().unwrap(), ["decision-a cancelled"]);
}

#[tokio::test(start_paused = true)]
async fn a_never_run_send_waits_until_its_deadline_without_counting_a_failure() {
    for (ends, replies, code, send_count) in [
        (vec![Ends::NeverRan], vec![], "handover_failed", 1),
        (
            vec![],
            vec![cortexkit_role_llm_runner::send::SendReply::new("not_delivered"); 2],
            "not_delivered",
            2,
        ),
    ] {
        let (_dir, db) = store();
        let engine = engine(1);
        let client = Arc::new(Client::new(&["p/a"], &ends));
        *client.send_replies.lock().unwrap() = replies.into();
        engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
        make_due(&db);
        db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
            .unwrap();
        let before = now_ms();
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), before)
            .settled(&engine)
            .await;
        let after = now_ms();
        let (outcome, failure_class, batches): (String, Option<String>, String) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, failure_class, batches_json FROM dream_task_runs",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap();
        assert_eq!(outcome, "waiting");
        assert_eq!(failure_class, None);
        let batches: serde_json::Value = serde_json::from_str(&batches).unwrap();
        assert_eq!(batches[0]["code"], code);
        let deadline = batches[0]["wait_until"].as_i64().unwrap();
        assert!(deadline >= before + 6_000 && deadline <= after + 8_000);
        let (_, status, _, due) = schedule(&db);
        assert_eq!(status.as_deref(), Some("waiting"));
        let slot = cron::next_due(default_schedule("classify-memories"), after).unwrap();
        assert_eq!(due, Some(slot.min(deadline)));
        let failures_in_a_row: i64 = db
            .with_connection(|conn| {
                conn.query_row("SELECT failures FROM dream_schedules", [], |row| row.get(0))
            })
            .unwrap();
        assert_eq!(failures_in_a_row, 2);
        assert_eq!(locks(&db), 0);
        assert_eq!(client.sends.lock().unwrap().len(), send_count);
        assert_eq!(*client.reports.lock().unwrap(), ["decision-a cancelled"]);
        assert!(client.ends.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_failed_model_counts_a_failure_and_releases_the_lock() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(
        &["p/a", "p/b", "p/c"],
        &[Ends::Reply("x"), Ends::Reply("y"), Ends::Reply("z")],
    ));
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("failed"));
    let failures: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT failures FROM dream_schedules", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(failures, 1);
    assert_eq!(locks(&db), 0);
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_nightly_refusal_waits_without_spending_an_attempt() {
    check_catalog_withdrawn_nightly(false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_nightly_paid_run_keeps_usage_then_waits() {
    check_catalog_withdrawn_nightly(true).await;
}

async fn check_catalog_withdrawn_nightly(paid: bool) {
    use crate::summary::run::catalog_withdrawn_tests::{refusal, vectors};
    let (_dir, db) = store();
    let engine = engine(1);
    let mut ends = vec![Ends::Reply("ok")];
    if paid {
        ends.insert(
            0,
            Ends::Result(Box::new(
                serde_json::from_value(vectors()["runs"][1]["result"].clone()).unwrap(),
            )),
        );
    }
    let client = Arc::new(Client::new(&["p/a", "p/b"], &ends));
    if !paid {
        client.send_errors.lock().unwrap().push_back(refusal(0));
    }
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
        .unwrap();
    let before = now_ms();
    DispatchFence::tick(&engine, &db, &client, &settings, before)
        .settled(&engine)
        .await;
    let (outcome, failure, input, output, batches): (String, Option<String>, i64, i64, String) = db.with_connection(|conn| {
        conn.query_row("SELECT outcome, failure_class, input_tokens, output_tokens, batches_json FROM dream_task_runs", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
    }).unwrap();
    assert_eq!(outcome, "waiting");
    assert_eq!(failure, None);
    assert_eq!((input, output), if paid { (17_400, 220) } else { (0, 0) });
    let batches: serde_json::Value = serde_json::from_str(&batches).unwrap();
    assert_eq!(batches[0]["code"], "catalog_withdrawn");
    let deadline = batches[0]["wait_until"].as_i64().unwrap();
    assert!((before + 60_000..=now_ms() + 60_000).contains(&deadline));
    let (failure_streak, last_run): (i64, Option<i64>) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT failures, last_run_at FROM dream_schedules",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!((failure_streak, last_run), (2, None));
    assert_eq!(client.selects.lock().unwrap().len(), 1);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    DispatchFence::tick(&engine, &db, &client, &settings, deadline)
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[1].1.as_deref(), Some("applied"));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].0.session, sends[1].0.session);
    assert_eq!(client.selects.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn routing_without_a_trusted_model_list_parks_a_nightly_task_without_a_failure() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    client
        .route_script
        .lock()
        .unwrap()
        .push_back(Err(crate::routing::RouteError {
            code: "catalog_withdrawn".into(),
            message: "the model list is not trusted now".into(),
            detail: Some(json!({"state": "withdrawn"})),
        }));
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
        .unwrap();

    let before = now_ms();
    DispatchFence::tick(&engine, &db, &client, &settings, before)
        .settled(&engine)
        .await;
    let after = now_ms();
    let (outcome, failure_class, batches): (String, Option<String>, String) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT outcome, failure_class, batches_json FROM dream_task_runs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!((outcome.as_str(), failure_class), ("waiting", None));
    let batches: serde_json::Value = serde_json::from_str(&batches).unwrap();
    assert_eq!(batches[0]["code"], "catalog_withdrawn");
    let deadline = batches[0]["wait_until"].as_i64().unwrap();
    assert!((before + 60_000..=after + 60_000).contains(&deadline));
    let failures: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT failures FROM dream_schedules", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(failures, 2, "the earlier failures stay as they were");
    assert!(client.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn routing_not_ready_parks_a_nightly_task_without_spending_an_attempt_or_budget() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    client
        .route_script
        .lock()
        .unwrap()
        .push_back(Err(crate::routing::RouteError {
            code: "routing_not_ready".into(),
            message: "waiting for the daemon's settings view; retry shortly".into(),
            detail: Some(json!({"retryable": true, "retry_after_ms": 1_500})),
        }));
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
        .unwrap();

    let before = now_ms();
    DispatchFence::tick(&engine, &db, &client, &settings, before)
        .settled(&engine)
        .await;
    let after = now_ms();
    let (outcome, failure_class, input, output, batches) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT outcome, failure_class, input_tokens, output_tokens, batches_json
                 FROM dream_task_runs",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
        })
        .unwrap();
    assert_eq!(outcome, "waiting");
    assert_eq!(failure_class, None);
    assert_eq!((input, output), (0, 0));
    let batches: serde_json::Value = serde_json::from_str(&batches.unwrap()).unwrap();
    assert_eq!(batches[0]["code"], "routing_not_ready");
    let deadline = batches[0]["wait_until"].as_i64().unwrap();
    assert!((before + 1_500..=after + 1_500).contains(&deadline));
    let (failure_streak, last_run): (i64, Option<i64>) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT failures, last_run_at FROM dream_schedules",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!((failure_streak, last_run), (2, None));
    assert_eq!(locks(&db), 0);
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(client.reports.lock().unwrap().is_empty());

    let (_, status, _, next) = schedule(&db);
    assert_eq!(status.as_deref(), Some("waiting"));
    let slot = cron::next_due(default_schedule("classify-memories"), after).unwrap();
    let next = next.unwrap();
    assert_eq!(next, slot.min(deadline));
    DispatchFence::tick(&engine, &db, &client, &settings, next - 1)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 1);
    assert_eq!(runs(&db).len(), 1);

    // The module calls tick again after the regular dreamer sleep. Model
    // that tick without sleeping for a minute or overriding the schedule.
    let next_tick = after + TICK.as_millis() as i64;
    assert!(next_tick >= deadline);
    DispatchFence::tick(&engine, &db, &client, &settings, next_tick)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 2);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(runs(&db)[1].1.as_deref(), Some("applied"));
}

#[tokio::test(start_paused = true)]
async fn the_tenth_consecutive_nightly_routing_refusal_fails_until_the_next_slot() {
    let (_dir, db) = store();
    let engine = engine(1);
    let mut client = Client::new(&["p/a"], &[]);
    client.refuse = Some(crate::routing::RouteError {
        code: "routing_not_ready".into(),
        message: "waiting for the daemon's settings view; retry shortly".into(),
        detail: Some(json!({"retry_after_ms": 1_000})),
    });
    let client = Arc::new(client);
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);

    let mut tick = now_ms();
    for refusal in 1..=10 {
        DispatchFence::tick(&engine, &db, &client, &settings, tick)
            .settled(&engine)
            .await;
        let expected = if refusal == 10 { "failed" } else { "waiting" };
        let runs = runs(&db);
        assert_eq!(runs.len(), refusal);
        assert_eq!(
            runs.last().unwrap().1.as_deref(),
            Some(expected),
            "refusal {refusal}"
        );
        assert_eq!(client.selects.lock().unwrap().len(), refusal);
        let (failures, last_run, tokens): (i64, Option<i64>, i64) = db
            .with_connection(|conn| conn.query_row(
                "SELECT failures, last_run_at, (SELECT SUM(input_tokens + output_tokens) FROM dream_task_runs)
                 FROM dream_schedules", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))))
            .unwrap();
        assert_eq!(failures, i64::from(refusal == 10));
        assert_eq!(last_run.is_some(), refusal == 10);
        assert_eq!(tokens, 0);
        tick += TICK.as_millis() as i64;
    }
    let (_, status, error, next) = schedule(&db);
    assert_eq!(status.as_deref(), Some("failed"));
    assert!(error
        .as_deref()
        .is_some_and(|error| error.contains("routing_not_ready")));
    let next = next.unwrap();
    let after = now_ms();
    assert_eq!(
        next,
        cron::next_due(default_schedule("classify-memories"), after).unwrap()
    );
    DispatchFence::tick(&engine, &db, &client, &settings, next - 1)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 10);
    assert!(client.sends.lock().unwrap().is_empty());

    DispatchFence::tick(&engine, &db, &client, &settings, next)
        .settled(&engine)
        .await;
    assert_eq!(client.selects.lock().unwrap().len(), 11);
    assert_eq!(runs(&db)[10].1.as_deref(), Some("waiting"));
}

/// A run whose end can't be recorded would stay "running", and its slot due:
/// the same work would be paid for again. So a store that is busy at that
/// moment is asked again.
#[tokio::test]
async fn the_end_of_a_run_waits_for_a_busy_store() {
    use std::future::Future;

    let (dir, db) = store();
    let engine = engine(1);
    let kind = "classify-memories";
    let owner = OwnerKey::project(PROJECT);
    let due = store::Due {
        owner: owner.clone(),
        task: kind.into(),
        schedule: String::new(),
        next_due_at: 0,
        failures: 0,
        watermark: None,
    };
    let now = now_ms();
    db.with_connection(|conn| store::lock(conn, &owner, &engine.holder, kind, now, now + LOCK_MS))
        .unwrap();
    let claim = Some((&*engine.holder, engine.pid));
    let run_id = begin_run(&db, &due, kind, &profile(), claim).unwrap();
    let end = RunEnd {
        outcome: "failed".into(),
        error: Some("the runner went away".into()),
        ..RunEnd::default()
    };

    let writer = rusqlite::Connection::open(dir.path().join("context.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let finish = engine.finish_due(&db, &due, Some(run_id), &end, false);
    tokio::pin!(finish);
    let waits = std::future::poll_fn(|context| {
        std::task::Poll::Ready(finish.as_mut().poll(context).is_pending())
    })
    .await;
    assert!(waits);
    assert_eq!(runs(&db)[0].1, None);
    writer.execute_batch("ROLLBACK").unwrap();
    finish.await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("failed"));
}

#[tokio::test(start_paused = true)]
async fn nightly_restart_pause_is_cancelled_at_the_same_deadline_as_an_active_run() {
    for state in [states::ACTIVE, states::PAUSED] {
        let (_dir, db) = store();
        let engine = engine(1);
        let settings = Settings::default();
        let profile = profile();
        let kind = "classify-memories";
        let owner = OwnerKey::project(PROJECT);
        assert!(db
            .with_connection(|conn| {
                let now = now_ms();
                store::lock(conn, &owner, &engine.holder, kind, now, now + LOCK_MS)
            })
            .unwrap());
        let due = store::Due {
            owner: owner.clone(),
            task: kind.into(),
            schedule: String::new(),
            next_due_at: 0,
            failures: 0,
            watermark: None,
        };
        let run_id = begin_run(&db, &due, kind, &profile, None).unwrap();
        let (ends, reason) = if state == states::PAUSED {
            (
                vec![Ends::restart(vec![Ends::NoResult])],
                Some(RunReason::Restart),
            )
        } else {
            (vec![Ends::Active, Ends::NoResult], None)
        };
        let mut client = Client::new(&["p/a"], &ends);
        let mut status = RunStatus::new(state);
        status.reason = reason;
        client.status = Some(status);
        engine.see_project(
            &db,
            &owner.owner_id,
            FOLDER,
            profile.clone(),
            &settings,
            now_ms(),
        );
        let start = tokio::time::Instant::now();
        let end = engine
            .run_task(
                &db,
                &client,
                &settings,
                &due,
                &owner.owner_id,
                kind,
                &json!({}),
                FOLDER,
                &profile,
                run_id,
                None,
                std::slice::from_ref(&owner),
                None,
                &[],
                &RootProgress::default(),
            )
            .await;
        engine
            .finish_due(&db, &due, Some(run_id), &end, false)
            .await;
        let (outcome, class, error): (String, String, String) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, failure_class, error FROM dream_task_runs WHERE id = ?1",
                    [run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap();
        assert_eq!(outcome, "failed", "{state}");
        assert_eq!(class, "model", "{state}");
        let run_name = db
            .with_connection(|conn| store::runner_name(conn, &run_id.to_string()))
            .unwrap();
        let child = format!("mc-dream:{run_name}.0:0.0");
        assert_eq!(
            error,
            format!("the run did not finish in time (child {child})"),
            "{state}"
        );
        // The test client leaves the start time out of the names it lists.
        assert_eq!(
            client.children(),
            [run::tests::without_start(&child)],
            "{state}"
        );
        assert_eq!(
            *client.cancels.lock().unwrap(),
            [(child, "run".into(), start + run::RUN_TIMEOUT)],
            "{state}"
        );
        assert_eq!(
            *client.reports.lock().unwrap(),
            ["decision-a failed"],
            "{state}"
        );
    }
}

/// Routing's full capacity (`concurrency_full`) ends the run as a wait the
/// schedule retries when routing's reset comes: no failure is counted and
/// the project's lock is released.
#[tokio::test]
async fn a_full_capacity_refusal_ends_the_run_as_a_wait_with_no_failure_counted() {
    let (_dir, db) = store();
    let engine = engine(1);
    let mut client = Client::new(&["p/a"], &[]);
    // Within the one-hour limit on how long a routing refusal's wait lasts
    // (`MAX_ROUTING_WAIT_MS`), so the wait ends at routing's reset.
    let reset = now_ms() + 30 * 60_000;
    client.refuse = Some(crate::routing::RouteError {
        code: "no_route".into(),
        message: "every account on every adequate route is at its cap".into(),
        detail: Some(json!({"reason": "concurrency_full", "reset_at_ms": reset})),
    });
    let client = Arc::new(client);
    engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("waiting"));
    let (_, status, _, due) = schedule(&db);
    assert_eq!(status.as_deref(), Some("waiting"));
    let failures: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT failures FROM dream_schedules", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(failures, 0);
    assert_eq!(locks(&db), 0);
    // Due when the wait ends, unless the next slot comes first.
    let slot = cron::next_due(default_schedule("classify-memories"), now_ms()).unwrap();
    assert_eq!(due, Some(slot.min(reset)));
}

#[test]
fn a_reply_is_not_applied_once_the_lock_passed_to_another_writer() {
    let (_dir, db) = store();
    let owner = OwnerKey::project(PROJECT);
    db.with_connection(|conn| {
        store::lock(
            conn,
            &owner,
            "other",
            "swe:curate",
            now_ms(),
            now_ms() + 60_000,
        )
    })
    .unwrap();
    let reply = TaskReply {
        text: "ok".into(),
        model: cortexkit_role_compaction::setup::ModelRef::new("p", "a"),
        runner: "ra".into(),
        child: "c".into(),
        usage: None,
        steps: None,
        has_tool_result: false,
    };
    let engine = Engine::new("this", Vec::new());
    let gate = Gate {
        owner: &owner,
        carrier: PROJECT,
        locks: std::slice::from_ref(&owner),
        run_id: 1,
        gens: &[],
        window: &|| Ok(()),
        deletion_fence: None,
    };
    assert!(matches!(
        engine.commit(&db, &gate, |tx| FakeBatch(0).apply(tx, &reply, 1)),
        Gated::LockLost
    ));
    let written: bool = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'applied_batches')",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert!(!written);
}

#[test]
fn a_task_reading_files_or_git_needs_them_on_this_machine() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let files = json!({"reads": ["memory-pool", "repo-files"]});
    let git = json!({"reads": ["repo-files", "git"]});
    assert_eq!(missing_evidence(&files, root), None);
    assert!(missing_evidence(&files, "/no/such/folder")
        .unwrap()
        .technical
        .contains("not on this machine"));
    assert!(missing_evidence(&git, root)
        .unwrap()
        .technical
        .contains("no git history"));
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    assert_eq!(missing_evidence(&git, root), None);
    assert_eq!(
        missing_evidence(&json!({"reads": ["memory-pool"]}), "/no/such/folder"),
        None
    );
}

/// A project whose folder is gone runs nothing, not even a task that reads
/// no files: a runner refuses to create a child session in a folder that
/// doesn't exist. The stored skip omits the path; a run the person starts
/// before a run record exists still names the missing folder.
#[tokio::test]
async fn a_project_whose_folder_is_gone_skips_every_task_and_sends_nothing() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let parent = tempfile::tempdir().unwrap();
    let gone = parent.path().join("removed");
    let root = gone.to_str().unwrap();
    engine.see_project(&db, PROJECT, root, profile(), &Settings::default(), 1);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());
    let (task, status, error, _) = schedule(&db);
    assert_eq!(task, "swe:classify-memories");
    assert_eq!(status.as_deref(), Some("skipped"));
    assert_eq!(
        error.as_deref(),
        Some("Skipped because the project's folder isn't on this computer.")
    );
    assert!(matches!(
        engine.run_now(
            &db,
            &client,
            &Settings::default(),
            PROJECT,
            "classify-memories",
            None,
        ),
        Err(RunNowRefused::Evidence(reason)) if reason.contains(root)
    ));
    assert!(client.sends.lock().unwrap().is_empty());
}

/// Seeing a project again with only its folder changed moves its next run
/// to the new folder and leaves its schedules as they were.
#[tokio::test]
async fn a_project_seen_again_in_another_folder_runs_there_on_the_same_schedule() {
    let (_dir, db) = store();
    let engine = engine(1);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let new_root = new.path().to_str().unwrap();
    let now = now_ms();
    engine.see_project(
        &db,
        PROJECT,
        old.path().to_str().unwrap(),
        profile(),
        &Settings::default(),
        now,
    );
    let due = schedule(&db).3;
    engine.see_project(
        &db,
        PROJECT,
        new_root,
        profile(),
        &Settings::default(),
        now + 1,
    );
    assert_eq!(schedule(&db).3, due);
    make_due(&db);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0.project_root.as_deref(), Some(new_root));
}

/// A one-batch stand-in for task kind `kind`, accepting the reply `"ok"`.
struct Kinded(&'static str);

impl Task for Kinded {
    fn kind(&self) -> &'static str {
        self.0
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(FakeBatch(0))])
    }
}

/// An engine running stand-ins for classify (reads no code), map and
/// verify (read code), for a project in a folder with git history.
fn reading_engine() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let engine = Arc::new(
        Engine::new(
            "this",
            vec![
                Box::new(Kinded("classify-memories")),
                Box::new(Kinded("map-memories")),
                Box::new(Kinded("verify")),
            ],
        )
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    (dir, engine)
}

/// Each schedule's task, last status, last error and failures in a row.
fn schedules(db: &ContextDb) -> Vec<(String, Option<String>, Option<String>, i64)> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT task, last_status, last_error, failures FROM dream_schedules ORDER BY task",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
    })
    .unwrap()
}

const NO_READER: &str = "Skipped because this computer could not read the project's code.";

#[tokio::test]
async fn without_a_tool_provider_that_reads_code_map_and_verify_are_skipped_and_classify_runs() {
    let (_dir, db) = store();
    let (folder, engine) = reading_engine();
    let root = folder.path().to_str().unwrap();
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.providers = Vec::new();
    let client = Arc::new(client);
    let profile = Arc::new(crate::memory_profile::legacy_swe());
    engine.see_project(&db, PROJECT, root, profile, &Settings::default(), 1);
    make_due(&db);
    // One run of a project at a time: a round per task.
    for _ in 0..3 {
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
            .settled(&engine)
            .await;
    }
    assert_eq!(
        schedules(&db),
        [
            (
                "swe:classify-memories".into(),
                Some("applied".into()),
                None,
                0
            ),
            (
                "swe:map-memories".into(),
                Some("skipped".into()),
                Some(NO_READER.into()),
                0
            ),
            (
                "swe:verify".into(),
                Some("skipped".into()),
                Some(NO_READER.into()),
                0
            ),
        ]
    );
    // Only classify ran: the skipped tasks left no run and sent nothing.
    let ran: Vec<String> = runs(&db).into_iter().map(|run| run.0).collect();
    assert_eq!(ran, ["swe:classify-memories"]);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(locks(&db), 0);
}

#[tokio::test]
async fn the_engine_preserves_the_next_occurrence_after_an_early_manual_run() {
    let (_dir, db) = store();
    let engine = engine(1);
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    // Keep the stored slot well ahead of the actual finish clock. A manual
    // run uses the finish clock; a scheduled run looks past the stored slot.
    let schedule = "* * * * *";
    let future = now_ms() + 24 * 60 * 60_000;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET schedule=?1,next_due_at=?2",
            params![schedule, future],
        )
    })
    .unwrap();
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let (dispatch, fence) = DispatchFence::observe(&client);
    let (_, run) = engine
        .run_now(
            &db,
            &dispatch,
            &settings,
            PROJECT,
            "classify-memories",
            None,
        )
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;

    let (outcome, ended, next) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT outcome, ended_at, next_due_at FROM dream_task_runs r
         JOIN dream_schedules s USING (level, owner_id, task) WHERE r.id=?1",
                [run],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
        })
        .unwrap();
    assert_eq!(outcome, "applied");
    assert!(ended < future);
    assert_eq!(next, crate::dreamer::cron::next_due(schedule, ended));
}

#[tokio::test]
async fn a_code_reading_run_reads_with_the_tool_provider_that_reads_code_whatever_its_id() {
    let (_dir, db) = store();
    let (folder, engine) = reading_engine();
    let root = folder.path().to_str().unwrap();
    let mut client = Client::new(&["p/a"], &[Ends::Reply("ok")]);
    client.plans = vec!["ra"];
    client.providers = vec!["code-reader"];
    client.catalog = Ok(vec![("cat", &["code.read/v1"][..])]);
    let client = Arc::new(client);
    let profile = Arc::new(crate::memory_profile::legacy_swe());
    engine.see_project(&db, PROJECT, root, profile, &Settings::default(), 1);
    let (dispatch, fence) = DispatchFence::observe(&client);
    let (task, _) = engine
        .run_now(
            &db,
            &dispatch,
            &Settings::default(),
            PROJECT,
            "verify",
            None,
        )
        .unwrap();
    drop(dispatch);
    assert_eq!(task, "swe:verify");
    fence.settled(&engine).await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    let plan = sends[0].1.plan.as_ref().expect("a plan");
    assert_eq!(
        plan["tool_items"],
        json!([{"params": {}, "preset": "reader", "provider": "code-reader"}])
    );
    assert_eq!(
        plan["composition"]["providers"][0]["provider"],
        "code-reader"
    );
}

/// A run the person starts on a stack without a reader ends as skipped:
/// not a failure, so nothing counts toward failing.
#[tokio::test]
async fn a_started_run_without_a_reader_ends_as_skipped_not_failed() {
    let (_dir, db) = store();
    let (folder, engine) = reading_engine();
    let root = folder.path().to_str().unwrap();
    let mut client = Client::new(&["p/a"], &[]);
    client.providers = Vec::new();
    let client = Arc::new(client);
    let profile = Arc::new(crate::memory_profile::legacy_swe());
    engine.see_project(&db, PROJECT, root, profile, &Settings::default(), 1);
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_now(
            &db,
            &dispatch,
            &Settings::default(),
            PROJECT,
            "map-memories",
            None,
        )
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;
    let run: (String, Option<String>, Option<String>, Option<String>) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT task, outcome, failure_class, error FROM dream_task_runs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        })
        .unwrap();
    assert_eq!(
        run,
        (
            "swe:map-memories".into(),
            Some("skipped".into()),
            None,
            Some(NO_READER.into())
        )
    );
    let map = schedules(&db)
        .into_iter()
        .find(|row| row.0 == "swe:map-memories")
        .unwrap();
    assert_eq!(
        map,
        (
            "swe:map-memories".into(),
            Some("skipped".into()),
            Some(NO_READER.into()),
            0
        )
    );
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(locks(&db), 0);
}

/// A batch that saves one project memory.
struct RememberingBatch;

impl run::TaskInput for RememberingBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

impl Batch for RememberingBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        _: i64,
    ) -> Result<Applied, String> {
        tx.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES ('project', ?1, 'swe:naming', 'NAMING', 'A dreamed rule.', 'h', 1, 1, 1, 1, 'dreamer')",
            params![PROJECT],
        )
        .map_err(|error| error.to_string())?;
        Ok(Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

/// What a dreamer run applies is captured as the dreamer's, with the run's
/// id and the generation of the role lease its batch was sent under, for
/// the user's other computers. The naming ends with the run's transaction.
#[test]
fn a_batch_the_dreamer_applies_names_its_run_in_the_outbox() {
    let (_dir, db) = store();
    let locks = [OwnerKey::project(PROJECT)];
    db.with_connection(|conn| {
        store::lock(
            conn,
            &locks[0],
            "this",
            "swe:curate",
            now_ms(),
            now_ms() + 60_000,
        )
    })
    .unwrap();
    let reply = TaskReply {
        text: "ok".into(),
        model: cortexkit_role_compaction::setup::ModelRef::new("p", "a"),
        runner: "r".into(),
        child: "c".into(),
        usage: None,
        steps: None,
        has_tool_result: false,
    };
    let engine = Engine::new("this", Vec::new());
    let gens = [(lease::role(&locks[0]), 3)];
    let gate = Gate {
        owner: &locks[0],
        carrier: PROJECT,
        locks: &locks,
        run_id: 9,
        gens: &gens,
        window: &|| Ok(()),
        deletion_fence: None,
    };
    let applied = engine.commit(&db, &gate, |tx| RememberingBatch.apply(tx, &reply, 9));
    assert!(matches!(applied, Gated::Written(_)));
    let (named, left): (String, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT actor || ' ' || run_id || ' ' || COALESCE(epoch, '-'),
                        (SELECT COUNT(*) FROM replica_writer)
                   FROM replica_outbox",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!((named.as_str(), left), ("dreamer 9 3", 0));
}

/// A coding project's calendar and its run, for one fixed input: the slot
/// it is first due at, nothing before that slot, one run at it. The same
/// vector as before a project's run was checked against its pack's refusal
/// before it starts and before it writes.
#[tokio::test]
async fn a_coding_projects_schedule_and_run_keep_their_vector() {
    let (_dir, db) = store();
    let engine = engine(1);
    let settings = Settings::default();
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let now = 1_700_000_000_000_i64;
    engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now);
    let first = schedule(&db);
    assert_eq!(
        first,
        (
            "swe:classify-memories".to_owned(),
            None,
            None,
            cron::next_due(default_schedule("classify-memories"), now)
        )
    );
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    assert!(client.children().is_empty());
    DispatchFence::tick(&engine, &db, &client, &settings, first.3.unwrap())
        .settled(&engine)
        .await;
    assert_eq!(client.children().len(), 1);
    assert_eq!(
        runs(&db),
        [(
            "swe:classify-memories".to_owned(),
            Some("applied".to_owned()),
            2,
            1,
            Some(json!(["batch 0 dropped one"]).to_string())
        )]
    );
}

async fn tick_settled(
    engine: &Arc<Engine>,
    db: &Arc<ContextDb>,
    client: &Arc<Client>,
    settings: &Settings,
) {
    DispatchFence::tick(engine, db, client, settings, now_ms())
        .settled(engine)
        .await;
}

/// Each stored skip has one diagnostic even when consecutive slots skip
/// for the same reason. A successful slot has no skip diagnostic.
#[tokio::test]
async fn each_missing_declaration_skip_logs_the_technical_reason_once() {
    let (_dir, db) = store();
    let engine = engine(1);
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    // The profile the engine runs with stops declaring the task: the
    // schedule stays, the declaration is gone. Swapped in directly so the
    // stored schedules survive the change.
    let mut bare = (*profile()).clone();
    bare.body["tasks"] = json!([]);
    let bare = Arc::new(bare);
    let see = |next: &Arc<Profile>| {
        engine
            .projects
            .lock()
            .unwrap()
            .get_mut(PROJECT)
            .unwrap()
            .profile = Arc::clone(next);
    };

    let capture = crate::test_log::capture();
    // The task runs: nothing is reported.
    tick_settled(
        &engine,
        &db,
        &Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")])),
        &settings,
    )
    .await;
    assert_eq!(runs(&db).len(), 1);
    assert_eq!(runs(&db)[0].1.as_deref(), Some("applied"));
    assert_eq!(capture.count("no longer declares"), 0);

    // Two slots skip without the declaration: one WARN line for each slot.
    see(&bare);
    make_due(&db);
    tick_settled(
        &engine,
        &db,
        &Arc::new(Client::new(&["p/a"], &[])),
        &settings,
    )
    .await;
    make_due(&db);
    tick_settled(
        &engine,
        &db,
        &Arc::new(Client::new(&["p/a"], &[])),
        &settings,
    )
    .await;
    let (_, status, error, _) = schedule(&db);
    assert_eq!(status.as_deref(), Some("skipped"));
    let technical = "the project's profile no longer declares swe:classify-memories";
    assert_eq!(capture.count(technical), 2);
    assert_eq!(
        error.as_deref(),
        Some("Skipped because the project's memory pack no longer includes this task.")
    );
    let line = capture
        .text()
        .lines()
        .find(|line| line.contains("no longer declares"))
        .unwrap()
        .to_owned();
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains(PROJECT), "{line}");
    assert!(line.contains("swe:classify-memories"), "{line}");

    // Restoring the declaration lets the task run without a skip diagnostic.
    see(&profile());
    make_due(&db);
    tick_settled(
        &engine,
        &db,
        &Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")])),
        &settings,
    )
    .await;
    assert_eq!(runs(&db).len(), 2);
    assert_eq!(runs(&db)[1].1.as_deref(), Some("applied"));
    assert_eq!(capture.count(technical), 2);

    // The declaration is gone again: the skip logs again.
    see(&bare);
    make_due(&db);
    tick_settled(
        &engine,
        &db,
        &Arc::new(Client::new(&["p/a"], &[])),
        &settings,
    )
    .await;
    assert_eq!(capture.count(technical), 3);
}

/// [`Fake`], but the call named in `panics_in` panics.
struct Faulty {
    panics_in: Arc<std::sync::Mutex<&'static str>>,
}

impl Faulty {
    fn may_panic(&self, call: &str) {
        // The lock is released first, so the test can still use it.
        let panics = *self.panics_in.lock().unwrap() == call;
        assert!(!panics, "the words of a memory");
    }
}

impl Task for Faulty {
    fn kind(&self) -> &'static str {
        self.may_panic("kind");
        "classify-memories"
    }
    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        self.may_panic("batches");
        Fake { batches: 1 }.batches(context)
    }
}

/// A run that panics is over: its project's tasks can start again, and the
/// run is recorded as failed, so its schedule moves on.
#[tokio::test]
async fn a_run_that_panicked_leaves_its_project_free_for_the_next_one() {
    let (_dir, db) = store();
    let panics_in = Arc::new(std::sync::Mutex::new(""));
    let task = Faulty {
        panics_in: panics_in.clone(),
    };
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(task)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    *panics_in.lock().unwrap() = "batches";
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[0].1.as_deref(), Some("failed"));
    let (_, status, error, due) = schedule(&db);
    assert_eq!(status.as_deref(), Some("failed"));
    assert_eq!(error.as_deref(), Some("the run panicked"));
    assert!(due.is_some_and(|due| due > 1));
    assert_eq!(locks(&db), 0);

    // Also when it panics before anything of the run is recorded.
    make_due(&db);
    *panics_in.lock().unwrap() = "";
    let fence = DispatchFence::tick(&engine, &db, &client, &settings, now_ms());
    *panics_in.lock().unwrap() = "kind";
    fence.settled(&engine).await;
    assert_eq!(runs(&db).len(), 1);

    *panics_in.lock().unwrap() = "";
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(runs(&db)[1].1.as_deref(), Some("applied"));
}

pub async fn a_spending_placement_change_ends_the_night_as_a_wait_with_sentence_and_next_slot<
    C: RunnerClient + Router + Send + Sync + 'static,
>(
    cases: Vec<(&str, C)>,
    observations: impl Fn(&C) -> (usize, bool, bool),
) {
    use crate::summary::placement;
    let text = placement::task_error_text();

    for (name, runner) in cases {
        let (_dir, db) = store();
        let engine = engine(1);
        let client = Arc::new(runner);
        engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
        make_due(&db);
        db.with_connection(|conn| conn.execute("UPDATE dream_schedules SET failures = 2", []))
            .unwrap();
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
            .settled(&engine)
            .await;

        let (outcome, error, failure_class, batches): (String, String, Option<String>, String) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, error, failure_class, batches_json FROM dream_task_runs",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
            })
            .unwrap();
        assert_eq!(outcome, "waiting", "{name}");
        assert_eq!(error, text, "{name}");
        assert_eq!(failure_class, None, "{name}");
        let batches: serde_json::Value = serde_json::from_str(&batches).unwrap();
        assert_eq!(batches[0]["code"], placement::CODE, "{name}");
        let batch_wait = batches[0]["wait_until"].as_i64().unwrap();

        let (last_status, last_error, due, failures): (
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
        ) = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT last_status, last_error, next_due_at, failures FROM dream_schedules",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
            })
            .unwrap();
        let (_, _, _, due2) = schedule(&db);
        assert_eq!(due, due2);
        assert_eq!(last_status.as_deref(), Some("waiting"), "{name}");
        assert_eq!(last_error.as_deref(), Some(text.as_str()), "{name}");
        let after = now_ms();
        let slot = cron::next_due(default_schedule("classify-memories"), after).unwrap();
        assert_eq!(
            due,
            Some(slot),
            "{name}: next scheduled slot, not an early retry"
        );
        assert_eq!(batch_wait, slot, "{name}: batch wait is the next slot");
        assert_eq!(
            failures, 2,
            "{name}: failure count neither incremented nor reset"
        );
        let (selects, no_cancels, only_cancelled) = observations(&client);
        assert_eq!(selects, 1, "{name}: no other model selected");
        assert!(no_cancels, "{name}");
        assert!(only_cancelled, "{name}");
    }
}

pub async fn a_spending_placement_wait_for_a_nightly_task_runs_at_its_next_scheduled_slot<
    C: RunnerClient + Router + Send + Sync + 'static,
>(
    runner: impl Fn() -> C,
    send_ids: impl Fn(&C) -> Vec<String>,
) {
    // Both a daily slot far away and a per-minute slot under ten minutes away
    // run at their next scheduled slot, never sooner and never later.
    for schedule_expr in ["0 5 * * *", "* * * * *"] {
        let (_dir, db) = store();
        let engine = engine(1);
        let client = Arc::new(runner());
        engine.see_project(&db, PROJECT, FOLDER, profile(), &Settings::default(), 1);
        make_due(&db);
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE dream_schedules SET schedule = ?1, failures = 3",
                rusqlite::params![schedule_expr],
            )
        })
        .unwrap();
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
            .settled(&engine)
            .await;
        let (_, _, _, due) = schedule(&db);
        let now = now_ms();
        let expected_slot = cron::next_due(schedule_expr, now).unwrap();
        assert_eq!(due, Some(expected_slot), "schedule {schedule_expr}");
        assert_ne!(
            due,
            Some(now + 10 * 60_000),
            "not the ten-minute summary floor"
        );
        assert_eq!(send_ids(&client).len(), 1);

        // Asking again before the next slot sends nothing.
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
            .settled(&engine)
            .await;
        assert_eq!(send_ids(&client).len(), 1, "not before next slot");

        // At the next slot a fresh request with a new id goes out.
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), expected_slot)
            .settled(&engine)
            .await;
        let sends = send_ids(&client);
        assert_eq!(sends.len(), 2, "next scheduled run sends ({schedule_expr})");
        assert_ne!(sends[0], sends[1], "fresh send id at next slot");
    }
}

/// Summaries ask for observations about the person while this review runs,
/// and take it to run when no schedule is set (`Settings::observes_person`).
/// Without a default schedule here, they would collect what nobody reads.
#[test]
fn a_review_that_summaries_count_on_runs_by_default() {
    assert!(!default_schedule("review-user-memories").is_empty());
}
