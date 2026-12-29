use super::*;

const OLD_HOLDER: &str = "ck-mc:2147483647";
const KIND: &str = tasks::classify::KIND;

struct FromApplied;

impl Task for FromApplied {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        let next: usize = context
            .db
            .with_connection(|conn| {
                conn.query_row("SELECT COUNT(*) FROM applied_batches", [], |row| {
                    mc_base::storage_values::read_unsigned(row, 0)
                })
            })
            .map_err(|error: rusqlite::Error| error.to_string())?;
        Ok((next..3)
            .map(|index| Box::new(FakeBatch(index)) as Box<dyn Batch>)
            .collect())
    }
}

fn restarting_engine(holder: &str, db: &ContextDb, settings: &Settings) -> Arc<Engine> {
    let mut engine = Engine::new(holder, vec![Box::new(FromApplied)])
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting());
    if holder == OLD_HOLDER {
        engine.pid = i32::MAX as u32;
    }
    let engine = Arc::new(engine);
    engine.see_project(db, PROJECT, FOLDER, profile(), settings, 1);
    engine
}

fn fixture() -> (tempfile::TempDir, Arc<ContextDb>) {
    let (dir, db) = store();
    db.with_connection(|conn| {
        conn.execute_batch("CREATE TABLE applied_batches(run INTEGER, batch INTEGER)")
    })
    .unwrap();
    (dir, db)
}

type Spend = (Option<String>, Option<i64>, i64, Option<String>);

fn spend(db: &ContextDb) -> Vec<Spend> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT outcome, ended_at, input_tokens, error FROM dream_task_runs ORDER BY id",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()
    })
    .unwrap()
}

pub async fn the_first_dreamer_round_starts_due_work_only_after_an_ordinary_start(
    open_sessions: fn(&std::path::Path),
    start: fn(&std::path::Path, std::path::PathBuf, bool, i64) -> ContextDb,
) {
    const NOW: i64 = 1_798_286_430_000;
    for restored in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("mc.db");
        let sessions = dir.path().join("sessions.db");
        let db = ContextDb::create_for_tests(&context).unwrap();
        open_sessions(&sessions);
        let engine = engine(1);
        let settings = Settings::default();
        engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, NOW);
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE dream_schedules SET schedule = '0 * * * *', next_due_at = 1",
                [],
            )
            .unwrap()
        });
        drop(db);
        let db = Arc::new(start(&context, sessions, restored, NOW));
        let client = Arc::new(Client::new(&["p/a"], &[Ends::Spent("ok", 1)]));
        DispatchFence::tick(&engine, &db, &client, &settings, NOW + 120_000)
            .settled(&engine)
            .await;
        assert_eq!(client.children().len(), usize::from(!restored));
    }
}

#[test]
fn restart_same_pid_does_not_mean_same_lock_holder() {
    let first = process_holder(1);
    let second = process_holder(1);
    assert_ne!(first, second);
    assert!(first.starts_with("ck-mc:") && second.starts_with("ck-mc:"));
}

#[tokio::test(start_paused = true)]
async fn restart_manual_retry_sends_only_with_its_remaining_budget() {
    let (_dir, db) = fixture();
    let settings = Settings {
        budget_tokens: 21,
        ..Settings::default()
    };
    let engine = restarting_engine("new", &db, &settings);
    make_due(&db);
    let now = now_ms();
    db.with_connection(|conn| {
        let due = store::due(conn, now).unwrap().remove(0);
        let old =
            restart::start_run(conn, &due, KIND, "swe", now, OLD_HOLDER, i32::MAX as u32).unwrap();
        conn.execute(
            "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
            [old],
        )
        .unwrap();
    });
    assert!(engine.start(&db, now));
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Spent("ok", 1), Ends::Active]));
    let approval = engine.run_now_check(&db, PROJECT, KIND, now).unwrap();
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_now(&db, &dispatch, &settings, PROJECT, KIND, Some(&approval))
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;
    let report = spend(&db);
    assert_eq!(report[1].0.as_deref(), Some("budget_stopped"));
    assert_eq!(report[0].2 + report[1].2, 21);
    assert_eq!(client.children().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn run_all_continues_the_interrupted_occurrence_with_its_remaining_budget() {
    let (_dir, db) = fixture();
    let settings = Settings {
        budget_tokens: 21,
        ..Settings::default()
    };
    let engine = restarting_engine("new", &db, &settings);
    make_due(&db);
    let now = now_ms();
    let old = db.with_connection(|conn| {
        let due = store::due(conn, now).unwrap().remove(0);
        let old =
            restart::start_run(conn, &due, KIND, "swe", now, OLD_HOLDER, i32::MAX as u32).unwrap();
        conn.execute(
            "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
            [old],
        )
        .unwrap();
        old
    });
    assert!(engine.start(&db, now));
    let retry = engine.run_now_check(&db, PROJECT, KIND, now).unwrap();
    assert_eq!(retry.retry, Some(old));
    let approved = engine.run_all_check(&db, &settings, PROJECT, now).unwrap();
    assert_eq!(approved.tasks.len(), 1);
    assert_eq!(approved.restarts.len(), 1);
    assert_eq!(approved.restarts.get(&retry.due.task), Some(&old));
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
        ],
    ));
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_all(&db, &dispatch, &settings, PROJECT, &approved)
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;

    let rows = spend(&db);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0.as_deref(), Some("interrupted"), "{rows:?}");
    assert_eq!(rows[1].0.as_deref(), Some("budget_stopped"), "{rows:?}");
    assert_eq!(rows[0].2 + rows[1].2, 21, "{rows:?}");
    assert_eq!(client.children().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn run_all_continuing_a_restart_early_keeps_the_next_regular_slot() {
    const MINUTE: i64 = 60_000;
    let (_dir, db) = fixture();
    // There is always a regular occurrence inside the two-minute recovery
    // delay with this schedule, regardless of the current time of day.
    let settings = Settings {
        schedules: [(KIND.to_owned(), "* * * * *".to_owned())].into(),
        ..Settings::default()
    };
    let engine = restarting_engine("new", &db, &settings);
    let now = now_ms();
    make_due(&db);
    let interrupted = db.with_connection(|conn| {
        let due = store::due(conn, now).unwrap().remove(0);
        restart::start_run(conn, &due, KIND, "swe", now, OLD_HOLDER, i32::MAX as u32).unwrap()
    });
    assert!(engine.start(&db, now));
    let approval = engine.run_all_check(&db, &settings, PROJECT, now).unwrap();
    let (task, _) = approval.tasks.first().unwrap();
    assert_eq!(approval.restarts.get(task), Some(&interrupted));
    let resume_at = schedule(&db).3.unwrap();
    assert_eq!(resume_at, now + restart::DELAY_MS);

    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
        ],
    ));
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_all(&db, &dispatch, &settings, PROJECT, &approval)
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;

    let rows = spend(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0.as_deref(), Some("applied"));
    let next_regular = rows[1].1.unwrap() / MINUTE * MINUTE + MINUTE;
    assert!(
        next_regular <= resume_at,
        "the early run must finish before the regular slot"
    );
    assert_eq!(
        schedule(&db).3,
        Some(next_regular),
        "Run All must not skip the next regular slot"
    );
}

#[tokio::test(start_paused = true)]
async fn restart_retries_recovery_before_dispatch_or_manual_admission() {
    let (_dir, db) = fixture();
    let settings = Settings::default();
    let engine = restarting_engine("new", &db, &settings);
    let now = now_ms();
    make_due(&db);
    let owner = OwnerKey::project(PROJECT);
    let old = db.with_connection(|conn| {
        let run = store::start_run(conn, &owner, KIND, KIND, "swe", now).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_interruption BEFORE UPDATE OF outcome ON dream_task_runs
              WHEN NEW.outcome = 'interrupted' BEGIN SELECT RAISE(ABORT, 'cut rejected'); END;",
        )
        .unwrap();
        run
    });
    let client = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
            Ends::Spent("ok", 1),
        ],
    ));
    let logs = crate::test_log::capture();
    assert!(!engine.start(&db, now));
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    assert!(matches!(
        engine.run_now_check(&db, PROJECT, KIND, now),
        Err(RunNowRefused::Recovering)
    ));
    assert!(matches!(
        engine.run_now(&db, &client, &settings, PROJECT, KIND, None),
        Err(RunNowRefused::Recovering)
    ));
    assert!(client.children().is_empty());
    assert_eq!(spend(&db), [(None, None, 0, None)]);
    let failure = "ck-mc: dreamer: closing interrupted runs failed";
    assert_eq!(logs.count(failure), 1);

    db.with_connection(|conn| conn.execute_batch("BEGIN IMMEDIATE;").unwrap());
    engine.tick(&db, &client, &settings, now);
    assert_eq!(
        logs.count(failure),
        2,
        "a different SQLite failure class is reported"
    );
    db.with_connection(|conn| {
        conn.execute_batch("ROLLBACK; DROP TRIGGER reject_interruption;")
            .unwrap()
    });
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;
    let rows = spend(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].0.as_deref(), rows[0].1),
        (Some("interrupted"), Some(now))
    );
    assert_eq!(rows[1].0.as_deref(), Some("applied"));
    assert_eq!(client.children().len(), 3);

    let later = db
        .with_connection(|conn| store::start_run(conn, &owner, KIND, KIND, "swe", now))
        .unwrap();
    assert_ne!(old, later);
    engine.tick(&db, &client, &settings, now);
    assert_eq!(
        spend(&db)[2],
        (None, None, 0, None),
        "a successful recovery must not be repeated"
    );
}

#[tokio::test(start_paused = true)]
async fn restart_carries_checkpointed_spend_and_stops_at_the_unbroken_budget() {
    let settings = Settings {
        budget_tokens: 200_000,
        ..Settings::default()
    };
    let (_baseline_dir, baseline) = fixture();
    let unbroken = restarting_engine("unbroken", &baseline, &settings);
    make_due(&baseline);
    let reference = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Spent("ok", 90_000), Ends::Spent("ok", 110_000)],
    ));
    DispatchFence::tick(&unbroken, &baseline, &reference, &settings, now_ms())
        .settled(&unbroken)
        .await;
    let reference_run = &spend(&baseline)[0];
    assert_eq!(reference_run.0.as_deref(), Some("budget_stopped"));
    assert_eq!(reference_run.2, 200_000);

    let (_dir, db) = fixture();
    let old = restarting_engine(OLD_HOLDER, &db, &settings);
    make_due(&db);
    let second_result = Arc::new(tokio::sync::Notify::new());
    let cut = Arc::new(Client::new(
        &["p/a"],
        &[
            Ends::Spent("ok", 90_000),
            Ends::HeldResult(Arc::clone(&second_result)),
        ],
    ));
    let mut work = {
        let db = db.clone();
        let cut = cut.clone();
        let settings = settings.clone();
        tokio::spawn(async move {
            let due = db
                .with_connection(|conn| store::due(conn, now_ms()))
                .unwrap()
                .remove(0);
            old.run_due(
                &db,
                &*cut,
                &settings,
                due,
                PROJECT,
                FOLDER,
                &profile(),
                DueStart::Scheduled,
            )
            .await;
        })
    };
    tokio::select! {
        () = second_result.notified() => {}
        result = &mut work => panic!("the run ended before waiting for its second result: {result:?}"),
    }
    assert_eq!(
        cut.children().len(),
        2,
        "cut the run with its second send in flight"
    );
    work.abort();
    assert!(work.await.unwrap_err().is_cancelled());
    assert_eq!(spend(&db), [(None, None, 90_000, None)]);
    assert_eq!(locks(&db), 1);

    let engine = restarting_engine("new", &db, &settings);
    let start = now_ms();
    engine.start(&db, start);
    let retry = start + 120_000;
    assert_eq!(
        spend(&db),
        [(Some("interrupted".into()), Some(start), 90_000, None)]
    );
    assert_eq!(schedule(&db).3, Some(retry));
    assert_eq!(locks(&db), 0);
    let resumed = Arc::new(Client::new(&["p/a"], &[Ends::Spent("ok", 110_000)]));
    DispatchFence::tick(&engine, &db, &resumed, &settings, retry - 1)
        .settled(&engine)
        .await;
    assert_eq!(runs(&db).len(), 1);
    DispatchFence::tick(&engine, &db, &resumed, &settings, retry)
        .settled(&engine)
        .await;

    let rows = spend(&db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0, reference_run.0);
    assert_eq!(rows[0].2 + rows[1].2, reference_run.2);
    assert!(rows[1]
        .3
        .as_ref()
        .unwrap()
        .starts_with("used 200000 of 200000 tokens"));
    let children = resumed.children();
    assert_eq!(children.len(), 1);
    assert!(!cut.children().contains(&children[0]));
    let applied: Vec<i64> = db
        .with_connection(|conn| {
            conn.prepare("SELECT batch FROM applied_batches ORDER BY rowid")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(applied, [0, 1]);
}

/// A weekly task that keeps no journal a restart could resume from.
struct Weekly;

impl Task for Weekly {
    fn kind(&self) -> &'static str {
        tasks::curate::KIND
    }

    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(FakeBatch(0))])
    }
}

#[tokio::test]
async fn restart_costs_neither_the_cut_weekly_task_nor_the_projects_others_their_slot() {
    let (_dir, db) = store();
    let engine = Arc::new(
        Engine::new("new", vec![Box::new(Weekly), Box::new(Fake { batches: 1 })])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(), &settings, 1);
    make_due(&db);
    let owner = OwnerKey::project(PROJECT);
    let now = now_ms();
    db.with_connection(|conn| {
        let dead = process_holder(i32::MAX as u32);
        assert!(store::lock(conn, &owner, &dead, "swe:curate", now, now + LOCK_MS).unwrap());
        store::start_run(conn, &owner, "swe:curate", "curate", "swe", now).unwrap();
    });
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Reply("ok"), Ends::Reply("ok")],
    ));
    // The two tasks share an owner, so each round runs one of them.
    for _ in 0..2 {
        DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
            .settled(&engine)
            .await;
    }
    let ended: Vec<_> = runs(&db)
        .into_iter()
        .map(|(task, outcome, ..)| (task, outcome.unwrap()))
        .collect();
    assert_eq!(
        ended,
        [
            ("swe:curate".into(), "interrupted".to_owned()),
            ("swe:classify-memories".into(), "applied".to_owned()),
            ("swe:curate".into(), "applied".to_owned()),
        ]
    );
}
