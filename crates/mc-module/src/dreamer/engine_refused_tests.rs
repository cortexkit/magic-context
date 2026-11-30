//! A project whose memory pack was refused runs no nightly task. Its pack is
//! what declares its tasks; without it the engine runs none of the bundled
//! coding pack's in its place. A due schedule of such a project is skipped
//! with the reason, the person's tasks move to a project that has a pack,
//! and the project runs again from its next slots once its pack arrives.

use std::sync::Arc;

use rusqlite::params;

use super::*;
use crate::dreamer::cron;
use crate::dreamer::run::tests::{Client, Ends};
use crate::dreamer::task::{Applied, Batch, Task, TaskContext};
use crate::memory_context::{ContextAnswer, ProjectContext};
use crate::memory_profile::MemoryContext;
use crate::summary::fit::Window;

const PROJECT: &str = "pj-refused";
const FOLDER: &str = env!("CARGO_MANIFEST_DIR");

/// A task of `kind` whose one batch records, in a table of its own, the run
/// that applied it.
struct Writing {
    kind: &'static str,
    global: bool,
}

struct WritingBatch;

impl Task for Writing {
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn global(&self) -> bool {
        self.global
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(WritingBatch)])
    }
}

impl run::TaskInput for WritingBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        (reply == "ok")
            .then_some(())
            .ok_or_else(|| format!("not ok: {reply}"))
    }
}

impl Batch for WritingBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        run: i64,
    ) -> Result<Applied, String> {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS written(run INTEGER)")
            .and_then(|_| tx.execute("INSERT INTO written(run) VALUES (?1)", params![run]))
            .map_err(|error| error.to_string())?;
        Ok(Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

fn engine(task: Writing) -> Arc<Engine> {
    Arc::new(
        Engine::new("this", vec![Box::new(task)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    )
}

fn classify() -> Writing {
    Writing {
        kind: "classify-memories",
        global: false,
    }
}

fn store() -> (tempfile::TempDir, Arc<ContextDb>) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, Arc::new(db))
}

/// The memory context of a project of `domain`, as Entorhinal's answer and
/// the profile choice give it.
fn context(domain: Option<&str>) -> MemoryContext {
    let records: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut result = records[0]["reply"]["result"].clone();
    result["domain"] = domain.into();
    let project: ProjectContext = serde_json::from_value(result).unwrap();
    crate::memory_profile::resolve(
        &ContextAnswer::Answer(project),
        &ContextAnswer::NotAnswering,
        &crate::memory_profile::installed(),
    )
}

/// A coding project's context: no domain, the bundled coding pack.
fn coding() -> MemoryContext {
    let context = context(None);
    assert_eq!(context.profile.state, "resolved");
    context
}

/// A context whose pack choice is refused: no pack serves its domain.
fn refused() -> MemoryContext {
    let context = context(Some("@test/domain-no-pack-serves"));
    assert_eq!(context.profile.state, "unresolved");
    context
}

const REASON: &str = "This project's category has no memory pack on this computer; the project runs no nightly task without its memory pack";

fn make_due(db: &ContextDb, level: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET next_due_at = 1 WHERE level = ?1",
            [level],
        )
    })
    .unwrap();
}

async fn settled(engine: &Engine) {
    for _ in 0..500 {
        if engine.running.lock().unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the run never ended");
}

/// Each schedule's level, task, last status, last error and next due time.
type ScheduleRow = (String, String, Option<String>, Option<String>, Option<i64>);

fn schedules(db: &ContextDb) -> Vec<ScheduleRow> {
    db.with_connection(|conn| -> rusqlite::Result<Vec<ScheduleRow>> {
        conn.prepare(
            "SELECT level, task, last_status, last_error, next_due_at FROM dream_schedules
              ORDER BY level, owner_id, task",
        )?
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect()
    })
    .unwrap()
}

fn runs(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.query_row("SELECT COUNT(*) FROM dream_task_runs", [], |row| row.get(0))
    })
    .unwrap()
}

/// Whether any batch wrote, and how many memory rows there are.
fn written(db: &ContextDb) -> (bool, i64) {
    db.with_connection(|conn| -> rusqlite::Result<_> {
        let table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'written')",
            [],
            |row| row.get(0),
        )?;
        let memories = conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))?;
        Ok((table, memories))
    })
    .unwrap()
}

#[tokio::test]
async fn a_refused_project_runs_no_task_and_its_due_schedule_records_why() {
    let (_dir, db) = store();
    let engine = engine(classify());
    let settings = Settings::default();
    // Scheduled while its pack was chosen, then refused.
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, 1);
    make_due(&db, "project");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let now = now_ms();
    engine.tick(&db, &client, &settings, now);
    settled(&engine).await;

    assert!(client.children().is_empty());
    assert_eq!(runs(&db), 0);
    assert_eq!(written(&db), (false, 0));
    let [(level, task, status, error, due)] = &schedules(&db)[..] else {
        panic!("{:?}", schedules(&db));
    };
    assert_eq!(
        (
            level.as_str(),
            task.as_str(),
            status.as_deref(),
            error.as_deref()
        ),
        (
            "project",
            "swe:classify-memories",
            Some("skipped"),
            Some(REASON)
        )
    );
    // Its schedule moved on to its next slot, as for any skip.
    assert_eq!(
        *due,
        cron::next_due(default_schedule("classify-memories"), now)
    );
}

#[tokio::test]
async fn a_coding_project_is_scheduled_and_runs_as_before() {
    for context in [None, Some(coding())] {
        let (_dir, db) = store();
        let engine = engine(classify());
        let settings = Settings::default();
        let now = now_ms();
        engine.see_project_context(&db, PROJECT, FOLDER, context.as_ref(), &settings, now);
        assert_eq!(
            schedules(&db),
            [(
                "project".to_owned(),
                "swe:classify-memories".to_owned(),
                None,
                None,
                cron::next_due(default_schedule("classify-memories"), now)
            )]
        );
        make_due(&db, "project");
        let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
        engine.tick(&db, &client, &settings, now_ms());
        settled(&engine).await;
        assert_eq!(client.children().len(), 1);
        assert!(written(&db).0);
    }
}

#[tokio::test]
async fn a_project_whose_pack_arrives_runs_from_its_next_slot() {
    let (_dir, db) = store();
    let engine = engine(classify());
    let settings = Settings::default();
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, 1);
    make_due(&db, "project");
    let idle = Arc::new(Client::new(&["p/a"], &[]));
    engine.tick(&db, &idle, &settings, now_ms());
    settled(&engine).await;
    let skipped_to = schedules(&db)[0].4;

    // The pack arrives: the skipped slot is not made up for at once.
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, now_ms());
    engine.tick(&db, &idle, &settings, now_ms());
    settled(&engine).await;
    assert!(idle.children().is_empty());
    assert_eq!(schedules(&db)[0].4, skipped_to);

    // Its next slot runs as any project's does.
    make_due(&db, "project");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.tick(&db, &client, &settings, now_ms());
    settled(&engine).await;
    assert_eq!(client.children().len(), 1);
    assert_eq!(schedules(&db)[0].2.as_deref(), Some("applied"));
}

#[tokio::test]
async fn the_persons_tasks_move_to_a_project_with_a_pack_and_skip_when_none_has_one() {
    let (_dir, db) = store();
    let engine = engine(Writing {
        kind: "review-user-memories",
        global: true,
    });
    let settings = Settings::default();
    let folders = tempfile::tempdir().unwrap();
    let folder = |name: &str| {
        let folder = folders.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder.to_str().unwrap().to_owned()
    };
    let (a, b) = (folder("a"), folder("b"));
    engine.see_project_context(&db, "pj-a", &a, Some(&coding()), &settings, 1);
    engine.see_project_context(&db, "pj-b", &b, Some(&coding()), &settings, 1);

    // The project that carried them is refused; the next one carries them.
    engine.see_project_context(&db, "pj-a", &a, Some(&refused()), &settings, 1);
    make_due(&db, "global");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.tick(&db, &client, &settings, now_ms());
    settled(&engine).await;
    let sends = client.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0.project_root.as_deref(), Some(b.as_str()));

    // Every project is refused: the slot is skipped once, with why.
    engine.see_project_context(&db, "pj-b", &b, Some(&refused()), &settings, 1);
    make_due(&db, "global");
    let idle = Arc::new(Client::new(&["p/a"], &[]));
    let now = now_ms();
    engine.tick(&db, &idle, &settings, now);
    settled(&engine).await;
    assert!(idle.children().is_empty());
    assert_eq!(runs(&db), 1);
    let global = schedules(&db)
        .into_iter()
        .find(|row| row.0 == "global")
        .unwrap();
    assert_eq!(
        (global.2.as_deref(), global.3.as_deref()),
        (
            Some("skipped"),
            Some("every project on this computer has its memory pack refused; the person's tasks run with a project that has one")
        )
    );
    assert!(global.4.is_some_and(|due| due > now));
}

#[test]
fn a_refused_project_carries_no_workspace_task() {
    let (_dir, db) = store();
    let engine = Engine::new(
        "this",
        vec![Box::new(
            crate::dreamer::tasks::curate_workspace::CurateWorkspace,
        )],
    );
    let settings = Settings::default();
    for project in ["pj-a", "pj-b"] {
        engine.see_project_context(&db, project, FOLDER, Some(&coding()), &settings, 1);
        engine.see_workspace(project, Some("ws"));
    }
    assert_eq!(
        engine.workspace_carrier("ws", None).map(|(id, _)| id),
        Some("pj-a".to_owned())
    );
    engine.see_project_context(&db, "pj-a", FOLDER, Some(&refused()), &settings, 1);
    assert_eq!(
        engine.workspace_carrier("ws", None).map(|(id, _)| id),
        Some("pj-b".to_owned())
    );
}

/// The sentence a project of [`refused`] is refused with.
fn refusal() -> &'static str {
    crate::memory_categories::refusal(&refused()).unwrap()
}

/// A run queued by one round starts only after the round's task is polled,
/// and a later round can learn meanwhile that the project's pack was
/// refused: the run then starts nothing and writes nothing, and its slot is
/// skipped with the reason.
#[tokio::test]
async fn a_queued_run_whose_project_is_refused_before_it_starts_runs_nothing() {
    let (_dir, db) = store();
    let engine = engine(classify());
    let settings = Settings::default();
    let now = now_ms();
    engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now);
    make_due(&db, "project");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.tick(&db, &client, &settings, now);
    // Tokio's test runtime runs on one thread, so the queued run has not
    // started yet.
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, now);
    settled(&engine).await;

    assert!(client.children().is_empty());
    assert_eq!(runs(&db), 0);
    assert_eq!(written(&db), (false, 0));
    let [(_, _, status, error, due)] = &schedules(&db)[..] else {
        panic!("{:?}", schedules(&db));
    };
    assert_eq!(
        (status.as_deref(), error.as_deref()),
        (Some("skipped"), Some(REASON))
    );
    assert!(due.is_some_and(|due| due > now));
}

/// The person's tasks run with a project that carries them. A queued run
/// whose carrier is refused before it starts starts nothing either.
#[tokio::test]
async fn a_queued_run_of_the_persons_tasks_whose_carrier_is_refused_runs_nothing() {
    let (_dir, db) = store();
    let engine = engine(Writing {
        kind: "review-user-memories",
        global: true,
    });
    let settings = Settings::default();
    let now = now_ms();
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, now);
    make_due(&db, "global");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.tick(&db, &client, &settings, now);
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, now);
    settled(&engine).await;

    assert!(client.children().is_empty());
    assert_eq!(runs(&db), 0);
    assert_eq!(written(&db), (false, 0));
    let global = schedules(&db)
        .into_iter()
        .find(|row| row.0 == "global")
        .unwrap();
    assert_eq!(
        (global.2.as_deref(), global.3),
        (
            Some("skipped"),
            Some(format!(
                "{}; {PROJECT}, the project this task runs with, runs no nightly task without its memory pack",
                refusal()
            ))
        )
    );
}

/// Where a two-batch run's [`Hook`] is called: as a batch's prompt is built
/// for its send, or as its answer is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Send(usize),
    Apply(usize),
}

type Hook = Arc<dyn Fn(At) + Send + Sync>;

/// A task of two batches, each recording its index in a table of its own
/// when applied, and calling `hook` as it is sent and applied.
struct Hooked {
    hook: Hook,
}

struct HookedBatch {
    index: usize,
    hook: Hook,
}

impl Task for Hooked {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok((0..2)
            .map(|index| {
                Box::new(HookedBatch {
                    index,
                    hook: Arc::clone(&self.hook),
                }) as Box<dyn Batch>
            })
            .collect())
    }
}

impl run::TaskInput for HookedBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        (self.hook)(At::Send(self.index));
        Some(format!("batch {}", self.index))
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        (reply == "ok")
            .then_some(())
            .ok_or_else(|| format!("not ok: {reply}"))
    }
}

impl Batch for HookedBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        _: i64,
    ) -> Result<Applied, String> {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS applied_batches(batch INTEGER)")
            .and_then(|_| {
                tx.execute(
                    "INSERT INTO applied_batches(batch) VALUES (?1)",
                    params![self.index as i64],
                )
            })
            .map_err(|error| error.to_string())?;
        (self.hook)(At::Apply(self.index));
        Ok(Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

/// An engine running [`Hooked`], whose hook calls `then` with the engine
/// once, at `at`.
fn hooked(at: At, then: impl Fn(&Arc<Engine>) + Send + Sync + 'static) -> Arc<Engine> {
    let cell: Arc<std::sync::OnceLock<std::sync::Weak<Engine>>> = Arc::default();
    let fired = std::sync::atomic::AtomicBool::new(false);
    let hook: Hook = {
        let cell = Arc::clone(&cell);
        Arc::new(move |now| {
            if now == at && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                then(&cell.get().and_then(std::sync::Weak::upgrade).unwrap());
            }
        })
    };
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(Hooked { hook })])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    cell.set(Arc::downgrade(&engine)).unwrap();
    engine
}

fn applied_batches(db: &ContextDb) -> Vec<i64> {
    db.with_connection(|conn| -> rusqlite::Result<Vec<i64>> {
        conn.prepare("SELECT batch FROM applied_batches ORDER BY batch")?
            .query_map([], |row| row.get(0))?
            .collect()
    })
    .unwrap()
}

/// The run's outcome and error.
fn run_end(db: &ContextDb) -> (Option<String>, Option<String>) {
    db.with_connection(|conn| {
        conn.query_row("SELECT outcome, error FROM dream_task_runs", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
    })
    .unwrap()
}

/// A running task checks its project again before each batch and before
/// each write: once a round learns the project's pack was refused, no
/// further batch is sent and no further answer is written. The run and its
/// slot end skipped with the reason.
#[tokio::test]
async fn a_running_task_whose_project_is_refused_writes_nothing_more() {
    for (at, sent) in [(At::Apply(0), 1), (At::Send(1), 2)] {
        let (_dir, db) = store();
        let engine = hooked(at, |engine| engine.see_refused_project(PROJECT, refusal()));
        let settings = Settings::default();
        engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
        make_due(&db, "project");
        let client = Arc::new(Client::new(
            &["p/a"],
            &[Ends::Reply("ok"), Ends::Reply("ok")],
        ));
        engine.tick(&db, &client, &settings, now_ms());
        settled(&engine).await;

        assert_eq!(client.children().len(), sent, "{at:?}");
        assert_eq!(applied_batches(&db), [0], "{at:?}");
        let (outcome, error) = run_end(&db);
        assert_eq!(outcome.as_deref(), Some("skipped"), "{at:?}");
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.starts_with(REASON)),
            "{error:?}"
        );
        let [(_, _, status, error, _)] = &schedules(&db)[..] else {
            panic!("{:?}", schedules(&db));
        };
        assert_eq!(status.as_deref(), Some("skipped"), "{at:?}");
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.starts_with(REASON)),
            "{error:?}"
        );
    }
}

/// A slot is settled once. A round that learns the project's pack was
/// refused skips the due slot while its run is in progress; when the run
/// ends later (here its pack came back before it wrote again, so it went
/// on), its finish leaves the skip as it is.
#[tokio::test]
async fn a_run_that_ends_after_its_slot_was_skipped_leaves_the_skip() {
    let (_dir, db) = store();
    let settings = Settings::default();
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Reply("ok"), Ends::Reply("ok")],
    ));
    let engine = {
        let (db, client, settings) = (Arc::clone(&db), Arc::clone(&client), settings.clone());
        hooked(At::Send(1), move |engine| {
            engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, 1);
            engine.tick(&db, &client, &settings, now_ms());
            engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
        })
    };
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    make_due(&db, "project");
    engine.tick(&db, &client, &settings, now_ms());
    settled(&engine).await;

    assert_eq!(applied_batches(&db), [0, 1]);
    assert_eq!(run_end(&db).0.as_deref(), Some("applied"));
    let [(_, _, status, error, _)] = &schedules(&db)[..] else {
        panic!("{:?}", schedules(&db));
    };
    assert_eq!(
        (status.as_deref(), error.as_deref()),
        (Some("skipped"), Some(REASON))
    );
}
