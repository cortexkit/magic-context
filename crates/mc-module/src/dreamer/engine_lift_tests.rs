//! The once-per-workspace lift as the engine runs it: never on a schedule,
//! only for a project whose workspace Entorhinal lists with two or more
//! projects, and recorded so it runs once per project and workspace.

use std::sync::Arc;

use serde_json::{json, Value};

use super::tests::FOLDER;
use super::*;
use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};
use crate::dreamer::tasks::lift_workspace::tests::{insert, row, PROJECT};
use crate::dreamer::tasks::lift_workspace::LiftWorkspace;
use crate::ports_joined_tests::workspace_members::answer;

/// A reply that moves memory 1 and keeps memory 2.
const MOVE_ONE: &str = "<place>\n<memory id=\"1\" level=\"workspace\" reason=\"Holds for every project.\"/>\n<memory id=\"2\" level=\"project\"/>\n</place>";

fn store() -> (tempfile::TempDir, Arc<ContextDb>) {
    let (dir, db) = store_before_cleanup();
    ran(&db, "verify", "nothing_to_do");
    ran(&db, "curate", "applied");
    (dir, db)
}

/// A store whose project verify and curate have never run on.
fn store_before_cleanup() -> (tempfile::TempDir, Arc<ContextDb>) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    insert(&db, &[row(1), row(2)]);
    (dir, Arc::new(db))
}

/// Record an ended run of `kind` on the test project.
fn ran(db: &ContextDb, kind: &str, outcome: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO dream_task_runs (task, kind, level, owner_id, profile, started_at, ended_at, outcome)
             VALUES (?1, ?2, 'project', ?3, 'earlier', 1, 2, ?4)",
            rusqlite::params![format!("swe:{kind}"), kind, PROJECT, outcome],
        )
    })
    .unwrap();
}

/// The bundled profile, with the lift switched on as `enabled` says.
fn profile(enabled: bool) -> Arc<Profile> {
    let mut profile = crate::memory_profile::prompt_profile(None).unwrap();
    for task in profile.body["tasks"].as_array_mut().unwrap() {
        if task["id"] == "swe:lift-workspace" {
            task["enabled"] = json!(enabled);
        }
    }
    Arc::new(profile)
}

/// Entorhinal's answer listing `workspace` with the projects `names`; the
/// test project is the one named magic-context.
fn listing(workspace: &str, names: &[&str]) -> Value {
    let projects: Vec<(String, String)> = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let id = if *name == "magic-context" {
                PROJECT.to_owned()
            } else {
                format!("pj-{workspace}-{index}")
            };
            (id, (*name).to_owned())
        })
        .collect();
    answer(
        &[(workspace, "CortexKit")],
        &projects
            .iter()
            .map(|(id, name)| (id.as_str(), name.as_str(), Some(workspace), "local"))
            .collect::<Vec<_>>(),
    )
}

fn client(entorhinal: Option<Value>, ends: &[Ends]) -> Arc<Client> {
    let mut client = Client::new(&["p/a"], ends);
    client.entorhinal = entorhinal;
    Arc::new(client)
}

/// An engine that runs only the lift, having seen the test project in
/// `workspace` with `profile`.
fn engine(db: &ContextDb, profile: Arc<Profile>, workspace: &str) -> Arc<Engine> {
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(LiftWorkspace)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    engine.see_project(db, PROJECT, FOLDER, profile, &Settings::default(), 1);
    engine.see_workspace(PROJECT, Some(workspace));
    engine
}

/// Each run's task, kind and outcome.
fn runs(db: &ContextDb) -> Vec<(String, String, Option<String>)> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT task, kind, outcome FROM dream_task_runs WHERE profile <> 'earlier' ORDER BY id",
        )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
    })
    .unwrap()
}

fn record(db: &ContextDb) -> store::OnceRecord {
    db.with_connection(|conn| {
        store::once_record(conn, &OwnerKey::project(PROJECT), "swe:lift-workspace")
    })
    .unwrap()
}

/// The schedule rows of the test project: task, schedule and due time.
fn schedules(db: &ContextDb) -> Vec<(String, String, Option<i64>)> {
    db.with_connection(|conn| {
        conn.prepare("SELECT task, schedule, next_due_at FROM dream_schedules ORDER BY task")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
    })
    .unwrap()
}

fn level(db: &ContextDb, id: i64) -> String {
    db.with_connection(|conn| {
        conn.query_row("SELECT level FROM memories WHERE id = ?1", [id], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

#[tokio::test]
async fn a_round_with_the_bundled_profile_lifts_a_shared_workspace_once() {
    let (_dir, db) = store();
    // Every task the module runs, the bundled profile as it ships, and a
    // workspace Entorhinal lists with two projects. The scheduled tasks'
    // first slots are still to come.
    let engine = Arc::new(
        Engine::new("this", crate::dreamer::tasks())
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    engine.see_project(
        &db,
        PROJECT,
        FOLDER,
        Arc::new(crate::memory_profile::prompt_profile(None).unwrap()),
        &Settings::default(),
        now_ms(),
    );
    engine.see_workspace(PROJECT, Some("ws-lift-bundled"));
    let client = client(
        Some(listing("ws-lift-bundled", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    // The bundled profile ships the lift on: the first round runs it once
    // for the shared workspace, and the memory the reply places moves.
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(runs(&db).len(), 1);
    assert_ne!(record(&db), store::OnceRecord::default());
    assert_eq!(level(&db, 1), "workspace");
}

#[tokio::test]
async fn a_workspace_of_one_project_gets_no_run_and_no_record() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-solo");
    let client = client(
        Some(listing("ws-lift-solo", &["magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());
    // Nothing is recorded, so a second project joining the workspace later
    // still gets the project its run.
    assert_eq!(record(&db), store::OnceRecord::default());
    assert!(schedules(&db).is_empty());
}

#[tokio::test]
async fn without_an_answer_from_entorhinal_the_project_is_skipped_not_done() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-silent");
    let client = client(None, &[Ends::Reply(MOVE_ONE)]);
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());
    let record = record(&db);
    assert_eq!(record, store::OnceRecord::default());
    // Not done: a later round tries again at once.
    assert_eq!(once_retry_at(&record, "ws-lift-silent"), Some(0));
}

#[tokio::test]
async fn a_lift_runs_once_per_project_and_workspace() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-once");
    let client = client(
        Some(listing("ws-lift-once", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(
        runs(&db),
        [(
            "swe:lift-workspace".into(),
            "lift-workspace".into(),
            Some("applied".into())
        )]
    );
    assert_eq!(
        (level(&db, 1), level(&db, 2)),
        ("workspace".into(), "project".into())
    );
    let done = record(&db);
    assert_eq!(done.done_for.as_deref(), Some("ws-lift-once"));
    assert_eq!(done.last_status.as_deref(), Some("applied"));
    // The record has no schedule and no due time: no scheduled round starts
    // the task.
    assert_eq!(
        schedules(&db),
        [("swe:lift-workspace".into(), String::new(), None)]
    );
    assert!(db
        .with_connection(|conn| store::due(conn, i64::MAX))
        .unwrap()
        .is_empty());

    // The next rounds find the workspace done and send nothing more.
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(runs(&db).len(), 1);
}

#[tokio::test]
async fn a_project_that_moves_to_another_workspace_gets_one_run_there() {
    let (_dir, db) = store();
    // The project's lift already ran in its first workspace.
    db.with_connection(|conn| {
        store::settle_once(
            conn,
            &OwnerKey::project(PROJECT),
            "swe:lift-workspace",
            "ws-lift-first",
            Some(1),
            &RunEnd {
                outcome: "applied".into(),
                ..RunEnd::default()
            },
            now_ms(),
        )
    })
    .unwrap();
    let engine = engine(&db, profile(true), "ws-lift-second");
    let client = client(
        Some(listing(
            "ws-lift-second",
            &["subc", "magic-context", "entorhinal"],
        )),
        &[Ends::Reply(MOVE_ONE)],
    );
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(record(&db).done_for.as_deref(), Some("ws-lift-second"));
    // The second workspace's three projects are named in the message.
    let sends = client.sends.lock().unwrap();
    let message = serde_json::to_string(&sends[0].1).unwrap();
    assert!(message.contains("with 3 projects: entorhinal, magic-context, subc"));
}

#[tokio::test]
async fn a_lift_that_fails_is_recorded_as_not_done_and_waits_before_it_is_tried_again() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-failing");
    // The model's reply leaves memory 2 out, every time it is asked.
    let incomplete =
        "<place>\n<memory id=\"1\" level=\"workspace\" reason=\"Holds for every project.\"/>\n</place>";
    let client = client(
        Some(listing("ws-lift-failing", &["subc", "magic-context"])),
        &[
            Ends::Reply(incomplete),
            Ends::Reply(incomplete),
            Ends::Reply(incomplete),
        ],
    );
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;

    assert_eq!(runs(&db)[0].2.as_deref(), Some("failed"));
    assert_eq!(level(&db, 1), "project");
    let failed = record(&db);
    assert_eq!(failed.done_for, None);
    assert_eq!(failed.failures, 1);
    let retry = once_retry_at(&failed, "ws-lift-failing").unwrap();
    assert_eq!(retry, failed.last_run_at.unwrap() + ONCE_RETRY);

    // A round before then starts nothing.
    let sent = client.sends.lock().unwrap().len();
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), retry - 1)
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), sent);
    assert_eq!(runs(&db).len(), 1);
}

/// The project leaves the workspace, or Entorhinal stops answering, while the
/// model works: the answer moves nothing, and the lift is not done.
#[tokio::test]
async fn a_lift_moves_nothing_once_its_project_may_have_left_the_workspace() {
    for (workspace, later, why) in [
        (
            "ws-lift-left",
            Some(listing("ws-lift-left", &["subc", "entorhinal"])),
            "this project is no longer in the workspace.",
        ),
        (
            "ws-lift-unconfirmed",
            None,
            "this computer could not check whether the project is still in the workspace.",
        ),
    ] {
        let (_dir, db) = store();
        let engine = engine(&db, profile(true), workspace);
        let mut client = Client::new(&["p/a"], &[Ends::Reply(MOVE_ONE)]);
        client.entorhinal = Some(listing(workspace, &["subc", "magic-context"]));
        client.entorhinal_after_send = Some(later);
        let client = Arc::new(client);
        DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
            .settled(&engine)
            .await;

        assert_eq!(client.sends.lock().unwrap().len(), 1, "{workspace}");
        assert_eq!(level(&db, 1), "project", "{workspace}");
        assert_eq!(runs(&db)[0].2.as_deref(), Some("skipped"), "{workspace}");
        let error: String = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT error FROM dream_task_runs WHERE profile <> 'earlier'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(error, format!("Skipped because {why}"));
        assert_eq!(record(&db).done_for, None, "{workspace}");
    }
}

#[test]
fn a_lift_is_never_given_a_schedule_whatever_the_settings_say() {
    let (_dir, db) = store();
    let mut settings = Settings::default();
    settings
        .schedules
        .insert("lift-workspace".into(), "0 3 * * *".into());
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(LiftWorkspace)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    engine.see_project(&db, PROJECT, FOLDER, profile(true), &settings, 1);
    assert!(schedules(&db).is_empty());
}

#[test]
fn retries_wait_longer_after_each_failure_up_to_a_day() {
    let record = |failures, done_for: Option<&str>| store::OnceRecord {
        done_for: done_for.map(str::to_owned),
        last_run_at: Some(1_000),
        last_status: Some(if failures > 0 { "failed" } else { "applied" }.into()),
        failures,
    };
    assert_eq!(once_retry_at(&record(0, Some("ws")), "ws"), None);
    assert_eq!(once_retry_at(&record(0, Some("ws-old")), "ws"), Some(0));
    assert_eq!(
        once_retry_at(&record(1, None), "ws"),
        Some(1_000 + ONCE_RETRY)
    );
    assert_eq!(
        once_retry_at(&record(3, None), "ws"),
        Some(1_000 + 3 * ONCE_RETRY)
    );
    assert_eq!(
        once_retry_at(&record(40, None), "ws"),
        Some(1_000 + ONCE_RETRY_MAX)
    );
}

/// `dreamer.projects` limits the dreamer to the listed projects: a project
/// seen before the list left it out is forgotten, and its one-time task
/// never starts.
#[tokio::test]
async fn a_project_the_settings_leave_out_gets_no_lift() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-listed");
    let client = client(
        Some(listing("ws-lift-listed", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    let elsewhere = Settings {
        projects: Some(["pj-another".to_owned()].into()),
        ..Settings::default()
    };
    engine.retain_projects(&elsewhere);
    DispatchFence::tick(&engine, &db, &client, &elsewhere, now_ms())
        .settled(&engine)
        .await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());

    // Listed, it runs.
    let listed = Settings {
        projects: Some([PROJECT.to_owned()].into()),
        ..Settings::default()
    };
    engine.see_project(&db, PROJECT, FOLDER, profile(true), &listed, now_ms());
    engine.see_workspace(PROJECT, Some("ws-lift-listed"));
    engine.retain_projects(&listed);
    DispatchFence::tick(&engine, &db, &client, &listed, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(level(&db, 1), "workspace");
}

/// The move waits until verify and curate have each run on the project
/// once, so it never shares a memory the project's own cleanup would have
/// archived. A failed run doesn't count.
#[tokio::test]
async fn the_lift_waits_until_verify_and_curate_have_run_on_the_project() {
    let (_dir, db) = store_before_cleanup();
    let engine = engine(&db, profile(true), "ws-lift-after");
    let client = client(
        Some(listing("ws-lift-after", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    ran(&db, "verify", "applied");
    ran(&db, "curate", "failed");
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert!(client.sends.lock().unwrap().is_empty());
    assert_eq!(record(&db), store::OnceRecord::default());

    ran(&db, "curate", "nothing_to_do");
    DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(level(&db, 1), "workspace");
}

/// The lift checks its project again when it starts: a round that learns,
/// after the lift was queued, that the project's memory pack was refused
/// leaves it unsent and unwritten, and records it as skipped, not done.
#[tokio::test]
async fn a_queued_lift_whose_project_is_refused_before_it_starts_moves_nothing() {
    let (_dir, db) = store();
    let engine = engine(&db, profile(true), "ws-lift-refused");
    let client = client(
        Some(listing("ws-lift-refused", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    let fence = DispatchFence::tick(&engine, &db, &client, &Settings::default(), now_ms());
    // Tokio's test runtime runs on one thread, so the queued lift has not
    // started yet.
    engine.see_refused_project(
        PROJECT,
        "This session's memory pack is not on this computer",
    );
    fence.settled(&engine).await;

    assert!(client.sends.lock().unwrap().is_empty());
    assert!(runs(&db).is_empty());
    assert_eq!(level(&db, 1), "project");
    let record = record(&db);
    assert_eq!(
        (record.last_status.as_deref(), record.done_for),
        (Some("skipped"), None)
    );
}

/// The lift wrapped so its batch calls `hook` between the engine's last
/// check after the model answered and the write that moves the rows.
struct LateLift(Arc<dyn Fn() + Send + Sync>);

struct LateLiftBatch(
    Box<dyn crate::dreamer::task::Batch>,
    Arc<dyn Fn() + Send + Sync>,
);

impl crate::dreamer::task::Task for LateLift {
    fn kind(&self) -> &'static str {
        LiftWorkspace.kind()
    }
    fn once(&self) -> bool {
        LiftWorkspace.once()
    }
    fn after(&self) -> &'static [&'static str] {
        LiftWorkspace.after()
    }
    fn batches(
        &self,
        context: &crate::dreamer::task::TaskContext<'_>,
    ) -> Result<Vec<Box<dyn crate::dreamer::task::Batch>>, String> {
        Ok(LiftWorkspace
            .batches(context)?
            .into_iter()
            .map(|batch| {
                Box::new(LateLiftBatch(batch, Arc::clone(&self.0)))
                    as Box<dyn crate::dreamer::task::Batch>
            })
            .collect())
    }
}

impl run::TaskInput for LateLiftBatch {
    fn system(&self) -> &str {
        self.0.system()
    }
    fn prompt(&self, window: crate::summary::fit::Window, output: u64) -> Option<String> {
        self.0.prompt(window, output)
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        self.0.accepts(reply)
    }
}

impl crate::dreamer::task::Batch for LateLiftBatch {
    fn records_unusable_reply(&self) -> bool {
        (self.1)();
        self.0.records_unusable_reply()
    }
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &run::TaskReply,
        id: i64,
    ) -> Result<crate::dreamer::task::Applied, String> {
        self.0.apply(tx, reply, id)
    }
}

/// The lift's move goes through the same write gate as every other task's
/// write: a refusal of its project learned after the model answered, but
/// before the move is committed, leaves every row where it was and the lift
/// not done.
#[tokio::test]
async fn a_lift_moves_no_row_once_its_project_is_refused() {
    let (_dir, db) = store();
    let cell: Arc<std::sync::OnceLock<std::sync::Weak<Engine>>> = Arc::default();
    let refuse = {
        let cell = Arc::clone(&cell);
        Arc::new(move || {
            cell.get()
                .and_then(std::sync::Weak::upgrade)
                .unwrap()
                .see_refused_project(
                    PROJECT,
                    "This session's memory pack is not on this computer",
                )
        })
    };
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(LateLift(refuse))])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    cell.set(Arc::downgrade(&engine)).unwrap();
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(true), &settings, now_ms());
    engine.see_workspace(PROJECT, Some("ws-lift-late"));
    let client = client(
        Some(listing("ws-lift-late", &["subc", "magic-context"])),
        &[Ends::Reply(MOVE_ONE)],
    );
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(
        (level(&db, 1), level(&db, 2)),
        ("project".into(), "project".into())
    );
    assert_eq!(runs(&db)[0].2.as_deref(), Some("skipped"));
    let record = record(&db);
    assert_eq!(
        (record.last_status.as_deref(), record.done_for),
        (Some("skipped"), None)
    );
}

/// The memories of a lift too long for one message, placed in batches of
/// forty: ids 1 to 40, 41 to 80, and 81 to 90.
fn ninety() -> (tempfile::TempDir, Arc<ContextDb>) {
    let (dir, db) = store();
    insert(&db, &(3..=90).map(row).collect::<Vec<_>>());
    (dir, db)
}

/// A reply that moves the first memory of `ids` and keeps the others.
fn places(ids: std::ops::RangeInclusive<i64>) -> &'static str {
    let first = *ids.start();
    let entries: String = ids
        .map(|id| {
            if id == first {
                format!(
                    "<memory id=\"{id}\" level=\"workspace\" reason=\"Holds for every project.\"/>"
                )
            } else {
                format!("<memory id=\"{id}\" level=\"project\"/>")
            }
        })
        .collect();
    Box::leak(format!("<place>{entries}</place>").into_boxed_str())
}

/// The messages `client` was sent, each by the first memory it shows.
fn first_shown(client: &Client) -> Vec<String> {
    client
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|(_, request)| {
            let prompt = request.prompt.as_deref().unwrap();
            let (_, shown) = prompt
                .split_once("### Memories of this project\n[")
                .unwrap();
            shown.split_once(']').unwrap().0.to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_lift_goes_on_after_a_refused_batch_and_pays_for_the_others_once() {
    use cortexkit_role_llm_runner::run::{RunError, RunResult};

    let (_dir, db) = ninety();
    let engine = engine(&db, profile(true), "ws-lift-refusing");
    let refused = Ends::Result(Box::new(RunResult::new("run", "error").with_error(
        RunError::new(
            "permanent",
            "the request was refused",
            "content_policy_violation",
        ),
    )));
    let client = client(
        Some(listing("ws-lift-refusing", &["subc", "magic-context"])),
        &[
            Ends::Reply(places(1..=40)),
            refused.clone(),
            Ends::Reply(places(81..=90)),
            refused,
            Ends::Reply(places(41..=80)),
        ],
    );
    let settings = Settings::default();
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "81"]);
    // One batch is open, so the task isn't done, and what was placed stays.
    assert_eq!(record(&db).done_for, None);
    assert_eq!(level(&db, 1), "workspace");
    assert_eq!(level(&db, 81), "workspace");

    for (night, done) in [(1, None), (2, Some("ws-lift-refusing"))] {
        DispatchFence::tick(
            &engine,
            &db,
            &client,
            &settings,
            now_ms() + night * ONCE_RETRY_MAX,
        )
        .settled(&engine)
        .await;
        assert_eq!(record(&db).done_for.as_deref(), done);
    }
    assert_eq!(first_shown(&client), ["1", "41", "81", "41", "41"]);
    assert_eq!(level(&db, 41), "workspace");
}

#[tokio::test]
async fn a_token_limit_below_one_lift_gets_it_done_over_several_runs() {
    let (_dir, db) = ninety();
    let engine = engine(&db, profile(true), "ws-lift-budget");
    let client = client(
        Some(listing("ws-lift-budget", &["subc", "magic-context"])),
        &[
            Ends::Spent(places(1..=40), 150),
            Ends::Spent(places(41..=80), 150),
            Ends::Spent(places(81..=90), 50),
        ],
    );
    let settings = Settings {
        budget_tokens: 100,
        ..Settings::default()
    };
    for (night, done) in [(0, None), (1, None), (2, Some("ws-lift-budget"))] {
        DispatchFence::tick(
            &engine,
            &db,
            &client,
            &settings,
            now_ms() + night * ONCE_RETRY_MAX,
        )
        .settled(&engine)
        .await;
        assert_eq!(record(&db).done_for.as_deref(), done, "night {night}");
    }
    assert_eq!(first_shown(&client), ["1", "41", "81"]);
}

/// The module can end while a lift runs; the run then never records its end.
#[tokio::test]
async fn a_lift_cut_short_by_a_restart_keeps_the_batches_it_placed() {
    let (_dir, db) = ninety();
    let workspace = "ws-lift-cut";
    let lift = engine(&db, profile(true), workspace);
    let client = client(
        Some(listing(workspace, &["subc", "magic-context"])),
        &[
            Ends::Reply(places(1..=40)),
            Ends::Error("the connection was reset"),
            Ends::Reply(places(41..=80)),
            Ends::Reply(places(81..=90)),
        ],
    );
    let settings = Settings::default();
    DispatchFence::tick(&lift, &db, &client, &settings, now_ms())
        .settled(&lift)
        .await;
    // Put the run's row back as its first batch left it: open, holding only
    // what that batch wrote with its moves.
    let cut = db
        .with_connection(|conn| {
            conn.execute(
                "UPDATE dream_task_runs
                    SET ended_at = NULL, outcome = NULL,
                        batches_json = json_array(json_object('placed',
                            json_extract(batches_json, '$[0].placed')))
                  WHERE kind = 'lift-workspace'",
                [],
            )
        })
        .unwrap();
    assert_eq!(cut, 1);
    let next = engine(&db, profile(true), workspace);
    DispatchFence::tick(&next, &db, &client, &settings, now_ms() + ONCE_RETRY_MAX)
        .settled(&next)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "41", "81"]);
    assert_eq!(record(&db).done_for.as_deref(), Some(workspace));
}

/// A panic costs the batch it happened in: the batches behind it are sent, and
/// what was placed is not paid for again.
#[tokio::test]
async fn a_lift_goes_on_after_a_batch_that_panics() {
    let (_dir, db) = ninety();
    let workspace = "ws-lift-panics";
    let engine = engine(&db, profile(true), workspace);
    let client = client(
        Some(listing(workspace, &["subc", "magic-context"])),
        &[
            Ends::Spent(places(1..=40), 150),
            Ends::Panics,
            Ends::Reply(places(81..=90)),
            Ends::Reply(places(41..=80)),
        ],
    );
    let settings = Settings::default();
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "81"]);
    assert_eq!(runs(&db)[0].2.as_deref(), Some("failed"));
    assert_eq!(spent(&db), 150);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms() + ONCE_RETRY_MAX)
        .settled(&engine)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "81", "41"]);
    assert_eq!(record(&db).done_for.as_deref(), Some(workspace));
}

/// The input tokens the lift's first run records.
fn spent(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT input_tokens FROM dream_task_runs WHERE kind = 'lift-workspace' ORDER BY id",
            [],
            |row| row.get(0),
        )
    })
    .unwrap()
}

/// A panic outside every batch ends the run. Its row keeps what the run
/// recorded there while it went, so the next run sends only the rest.
#[tokio::test]
async fn a_lift_run_that_panics_keeps_what_it_recorded() {
    let (_dir, db) = ninety();
    let workspace = "ws-lift-run-panics";
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let panics_at_the_second = Arc::new(move || {
        let earlier = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(earlier == 0, "the words of a memory");
    });
    let first = Arc::new(
        Engine::new("this", vec![Box::new(LateLift(panics_at_the_second))])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    first.see_project(&db, PROJECT, FOLDER, profile(true), &settings, now_ms());
    first.see_workspace(PROJECT, Some(workspace));
    let client = client(
        Some(listing(workspace, &["subc", "magic-context"])),
        &[
            Ends::Reply(places(1..=40)),
            Ends::Reply(places(41..=80)),
            Ends::Reply(places(41..=80)),
            Ends::Reply(places(81..=90)),
        ],
    );
    DispatchFence::tick(&first, &db, &client, &settings, now_ms())
        .settled(&first)
        .await;
    assert_eq!(first_shown(&client), ["1", "41"]);
    assert_eq!(runs(&db)[0].2.as_deref(), Some("failed"));

    let next = engine(&db, profile(true), workspace);
    DispatchFence::tick(&next, &db, &client, &settings, now_ms() + ONCE_RETRY_MAX)
        .settled(&next)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "41", "81"]);
    assert_eq!(record(&db).done_for.as_deref(), Some(workspace));
}

/// The lift, whose write of the batch with memory 41 panics while the flag is
/// set.
struct StumblingLift(Arc<std::sync::atomic::AtomicBool>);

struct StumblingBatch(
    Box<dyn crate::dreamer::task::Batch>,
    Arc<std::sync::atomic::AtomicBool>,
);

impl crate::dreamer::task::Task for StumblingLift {
    fn kind(&self) -> &'static str {
        LiftWorkspace.kind()
    }
    fn once(&self) -> bool {
        LiftWorkspace.once()
    }
    fn after(&self) -> &'static [&'static str] {
        LiftWorkspace.after()
    }
    fn batches(
        &self,
        context: &crate::dreamer::task::TaskContext<'_>,
    ) -> Result<Vec<Box<dyn crate::dreamer::task::Batch>>, String> {
        Ok(LiftWorkspace
            .batches(context)?
            .into_iter()
            .map(|batch| {
                Box::new(StumblingBatch(batch, Arc::clone(&self.0)))
                    as Box<dyn crate::dreamer::task::Batch>
            })
            .collect())
    }
}

impl run::TaskInput for StumblingBatch {
    fn system(&self) -> &str {
        self.0.system()
    }
    fn prompt(&self, window: crate::summary::fit::Window, output: u64) -> Option<String> {
        self.0.prompt(window, output)
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        self.0.accepts(reply)
    }
}

impl crate::dreamer::task::Batch for StumblingBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &run::TaskReply,
        id: i64,
    ) -> Result<crate::dreamer::task::Applied, String> {
        let applied = self.0.apply(tx, reply, id);
        let stumbles =
            self.1.load(std::sync::atomic::Ordering::SeqCst) && self.0.memory_ids().contains(&41);
        assert!(!stumbles, "the words of a memory");
        applied
    }
    fn memory_ids(&self) -> Vec<i64> {
        self.0.memory_ids()
    }
    fn stands_alone(&self) -> bool {
        self.0.stands_alone()
    }
    fn done_record(&self) -> Option<(&'static str, Value)> {
        self.0.done_record()
    }
}

/// The same for a panic while an answer is written: nothing of it stays, and
/// the batches behind it are written.
#[tokio::test]
async fn a_lift_goes_on_after_a_batch_whose_write_panics() {
    let (_dir, db) = ninety();
    let workspace = "ws-lift-write-panics";
    let stumbles = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(StumblingLift(Arc::clone(&stumbles)))])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    engine.see_project(&db, PROJECT, FOLDER, profile(true), &settings, now_ms());
    engine.see_workspace(PROJECT, Some(workspace));
    let client = client(
        Some(listing(workspace, &["subc", "magic-context"])),
        &[
            Ends::Reply(places(1..=40)),
            Ends::Reply(places(41..=80)),
            Ends::Reply(places(81..=90)),
            Ends::Reply(places(41..=80)),
        ],
    );
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "81"]);
    assert_eq!(
        [level(&db, 1), level(&db, 41), level(&db, 81)],
        ["workspace", "project", "workspace"]
    );
    assert_eq!(runs(&db)[0].2.as_deref(), Some("failed"));

    stumbles.store(false, std::sync::atomic::Ordering::SeqCst);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms() + ONCE_RETRY_MAX)
        .settled(&engine)
        .await;
    assert_eq!(first_shown(&client), ["1", "41", "81", "41"]);
    assert_eq!(level(&db, 41), "workspace");
    assert_eq!(record(&db).done_for.as_deref(), Some(workspace));
}
