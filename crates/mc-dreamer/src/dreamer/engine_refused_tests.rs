//! A project whose memory pack was refused runs no nightly task. Its pack is
//! what declares its tasks; without it the engine runs none of the bundled
//! coding pack's in its place. A due schedule of such a project is skipped
//! with the reason, the person's tasks move to a project that has a pack,
//! and the project runs again from its next slots once its pack arrives.

use std::sync::Arc;

use rusqlite::params;

use super::*;
use crate::dreamer::cron;
use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};
use crate::dreamer::task::{Applied, Batch, Task, TaskContext};
use crate::memory_context::{ContextAnswer, ProjectContext};
use crate::memory_profile::MemoryContext;
use crate::summary::fit::Window;

const PROJECT: &str = "pj-refused";
const FOLDER: &str = env!("MC_MODULE_MANIFEST_DIR");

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
        "../../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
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

const REASON: &str = "Skipped because the project's memory pack could not be used.";

fn make_due(db: &ContextDb, level: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_schedules SET next_due_at = 1 WHERE level = ?1",
            [level],
        )
    })
    .unwrap();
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
    DispatchFence::tick(&engine, &db, &client, &settings, now)
        .settled(&engine)
        .await;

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
        DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
            .settled(&engine)
            .await;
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
    DispatchFence::tick(&engine, &db, &idle, &settings, now_ms())
        .settled(&engine)
        .await;
    let skipped_to = schedules(&db)[0].4;

    // The pack arrives: the skipped slot is not made up for at once.
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, now_ms());
    DispatchFence::tick(&engine, &db, &idle, &settings, now_ms())
        .settled(&engine)
        .await;
    assert!(idle.children().is_empty());
    assert_eq!(schedules(&db)[0].4, skipped_to);

    // Its next slot runs as any project's does.
    make_due(&db, "project");
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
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
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    let sends = client.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0.project_root.as_deref(), Some(b.as_str()));

    // Every project is refused: the slot is skipped once, with why.
    engine.see_project_context(&db, "pj-b", &b, Some(&refused()), &settings, 1);
    make_due(&db, "global");
    let idle = Arc::new(Client::new(&["p/a"], &[]));
    let now = now_ms();
    DispatchFence::tick(&engine, &db, &idle, &settings, now)
        .settled(&engine)
        .await;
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
            Some("Skipped because none of the projects on this computer has a usable memory pack.")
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
    let fence = DispatchFence::tick(&engine, &db, &client, &settings, now);
    // Tokio's test runtime runs on one thread, so the queued run has not
    // started yet.
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, now);
    fence.settled(&engine).await;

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
    let fence = DispatchFence::tick(&engine, &db, &client, &settings, now);
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, now);
    fence.settled(&engine).await;

    assert!(client.children().is_empty());
    assert_eq!(runs(&db), 0);
    assert_eq!(written(&db), (false, 0));
    let global = schedules(&db)
        .into_iter()
        .find(|row| row.0 == "global")
        .unwrap();
    assert_eq!(
        (global.2.as_deref(), global.3.as_deref()),
        (Some("skipped"), Some(REASON))
    );
}

/// Where a two-batch run's [`Hook`] is called: as a batch's prompt is built
/// for its send, as its answer is applied (inside the write's transaction),
/// or once that write is committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Prompt(usize),
    Apply(usize),
    Committed(usize),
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
        (self.hook)(At::Prompt(self.index));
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

    fn after_commit(&self, _: &ContextDb) {
        (self.hook)(At::Committed(self.index));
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
/// schedule show the person-facing reason, and the run logs the
/// technical reason once.
#[tokio::test]
async fn a_running_task_whose_project_is_refused_writes_nothing_more() {
    for at in [At::Committed(0), At::Prompt(1)] {
        let (_dir, db) = store();
        let engine = hooked(at, |engine| engine.see_refused_project(PROJECT, refusal()));
        let settings = Settings::default();
        engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
        make_due(&db, "project");
        let client = Arc::new(Client::new(
            &["p/a"],
            &[Ends::Reply("ok"), Ends::Reply("ok")],
        ));
        let capture = crate::test_log::capture();
        DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
            .settled(&engine)
            .await;

        assert_eq!(client.children().len(), 1, "{at:?}");
        assert_eq!(applied_batches(&db), [0], "{at:?}");
        let (outcome, error) = run_end(&db);
        assert_eq!(outcome.as_deref(), Some("skipped"), "{at:?}");
        assert!(
            error.as_deref().is_some_and(|error| error == REASON),
            "{error:?}"
        );
        let [(_, _, status, error, _)] = &schedules(&db)[..] else {
            panic!("{:?}", schedules(&db));
        };
        assert_eq!(status.as_deref(), Some("skipped"), "{at:?}");
        assert!(
            error.as_deref().is_some_and(|error| error == REASON),
            "{error:?}"
        );
        let diagnostic = format!(
            "{}; the project runs no nightly task without its memory pack",
            refusal()
        );
        let logs = capture.text();
        assert_eq!(capture.count(&diagnostic), 1, "{at:?}: {logs}");
        assert!(
            logs.lines()
                .any(|line| line.contains("a task run was skipped") && line.contains(&diagnostic)),
            "{at:?}: {logs}"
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
        hooked(At::Prompt(1), move |engine| {
            engine.see_project_context(&db, PROJECT, FOLDER, Some(&refused()), &settings, 1);
            engine.tick(&db, &client, &settings, now_ms());
            engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
        })
    };
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    make_due(&db, "project");
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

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

/// A batch of a task named `classify-memories` that calls `hook` between the
/// engine's last carrier check after the model answered and the write: the
/// engine asks [`Batch::records_unusable_reply`] there, before it opens the
/// write's transaction.
struct BeforeWrite {
    hook: Arc<dyn Fn() + Send + Sync>,
}

impl Task for BeforeWrite {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(Self {
            hook: Arc::clone(&self.hook),
        })])
    }
}

impl run::TaskInput for BeforeWrite {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        WritingBatch.accepts(reply)
    }
}

impl Batch for BeforeWrite {
    fn records_unusable_reply(&self) -> bool {
        (self.hook)();
        false
    }
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &TaskReply,
        run: i64,
    ) -> Result<Applied, String> {
        WritingBatch.apply(tx, reply, run)
    }
}

/// A cell an engine is put in once it is built, so a task's hook can tell
/// the engine what a later round learned.
type EngineCell = Arc<std::sync::OnceLock<std::sync::Weak<Engine>>>;

fn refuse_through(cell: &EngineCell) -> Arc<dyn Fn() + Send + Sync> {
    let cell = Arc::clone(cell);
    Arc::new(move || {
        cell.get()
            .and_then(std::sync::Weak::upgrade)
            .unwrap()
            .see_refused_project(PROJECT, refusal())
    })
}

#[tokio::test]
async fn project_refusal_after_dispatch_keeps_the_failed_batch_spend() {
    let (_dir, db) = store();
    let engine = hooked(At::Apply(0), |_| {});
    let settings = Settings::default();
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    make_due(&db, "project");
    let mut client = Client::new(
        &["p/a"],
        &[Ends::SpentFull(now_ms() as u64 + 600_000, 45_000)],
    );
    let weak = Arc::downgrade(&engine);
    client.before_child_result = Some(Box::new(move |_| {
        weak.upgrade()
            .unwrap()
            .see_refused_project(PROJECT, refusal());
    }));
    let client = Arc::new(client);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.children().len(), 1);
    assert_eq!(run_end(&db).0.as_deref(), Some("skipped"));
    assert_eq!(written(&db), (false, 0));
    let spent: i64 = db
        .with_connection(|conn| {
            conn.query_row("SELECT input_tokens FROM dream_task_runs", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(spent, 45_000);
}

/// Every durable effect of a run goes through one write gate, which checks
/// the project the run runs with inside the write's transaction, just before
/// the commit. A refusal learned after the engine's earlier checks but
/// before the gate's (between the answer and the write, or while the write
/// is being made) discards the answer, for a scheduled run and for one the
/// person started; the run ends skipped with the reason.
#[tokio::test]
async fn a_refusal_learned_before_the_commit_discards_the_answer() {
    for run_now in [false, true] {
        let (_dir, db) = store();
        let cell = EngineCell::default();
        let engine = Arc::new(
            Engine::new(
                "this",
                vec![Box::new(BeforeWrite {
                    hook: refuse_through(&cell),
                })],
            )
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
        );
        cell.set(Arc::downgrade(&engine)).unwrap();
        let settings = Settings::default();
        let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
        engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now_ms());
        make_due(&db, "project");
        let (dispatch, fence) = DispatchFence::observe(&client);
        if run_now {
            engine
                .run_now(
                    &db,
                    &dispatch,
                    &settings,
                    PROJECT,
                    "classify-memories",
                    None,
                )
                .unwrap();
        } else {
            engine.tick(&db, &dispatch, &settings, now_ms());
        }
        drop(dispatch);
        fence.settled(&engine).await;

        assert_eq!(client.children().len(), 1, "run_now={run_now}");
        assert_eq!(written(&db), (false, 0), "run_now={run_now}");
        let (outcome, error) = run_end(&db);
        assert_eq!(outcome.as_deref(), Some("skipped"), "run_now={run_now}");
        assert!(
            error.as_deref().is_some_and(|error| error == REASON),
            "{error:?}"
        );
    }
    // Learned while the write itself is being made, inside its transaction.
    let (_dir, db) = store();
    let engine = hooked(At::Apply(0), |engine| {
        engine.see_refused_project(PROJECT, refusal())
    });
    let settings = Settings::default();
    engine.see_project_context(&db, PROJECT, FOLDER, Some(&coding()), &settings, 1);
    make_due(&db, "project");
    let client = Arc::new(Client::new(
        &["p/a"],
        &[Ends::Reply("ok"), Ends::Reply("ok")],
    ));
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.children().len(), 1);
    let table: bool = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'applied_batches')",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert!(!table, "the refused batch's write was committed");
    assert_eq!(run_end(&db).0.as_deref(), Some("skipped"));
}

/// A task that plans no batch and one model-free write, calling `hook` once
/// planning is over.
struct PlannedOnly {
    hook: Arc<dyn Fn() + Send + Sync>,
}

impl Task for PlannedOnly {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        unreachable!("the run plans through plan_run")
    }
    fn plan_run<'a>(
        &'a self,
        _: &'a TaskContext<'a>,
        _: Option<&'a crate::embedding::Provider>,
    ) -> crate::dreamer::task::RunPlanning<'a> {
        Box::pin(async move {
            (self.hook)();
            Ok(RunPlan {
                write: Some(Box::new(|tx| {
                    tx.execute_batch(
                        "CREATE TABLE written(run INTEGER); INSERT INTO written VALUES(1);",
                    )
                    .map_err(|error| error.to_string())?;
                    Ok(1)
                })),
                ..RunPlan::default()
            })
        })
    }
}

/// A model-free write that planning found goes through the same gate: a
/// refusal learned while the run planned leaves nothing of the plan stored,
/// and the run ends skipped with the reason.
#[tokio::test]
async fn a_planning_write_is_not_made_once_the_project_is_refused() {
    let (_dir, db) = store();
    let cell = EngineCell::default();
    let engine = Arc::new(
        Engine::new(
            "this",
            vec![Box::new(PlannedOnly {
                hook: refuse_through(&cell),
            })],
        )
        .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    cell.set(Arc::downgrade(&engine)).unwrap();
    let settings = Settings::default();
    let client = Arc::new(Client::new(&[], &[]));
    engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now_ms());
    make_due(&db, "project");
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

    assert!(client.children().is_empty());
    assert_eq!(written(&db), (false, 0));
    let (outcome, error) = run_end(&db);
    assert_eq!(outcome.as_deref(), Some("skipped"));
    assert!(
        error.as_deref().is_some_and(|error| error == REASON),
        "{error:?}"
    );
}

/// The same while the run fences its roles before the write: the refusal
/// arrives at the first clock read after planning, inside the role check.
#[cfg(feature = "memory-replica")]
#[tokio::test]
async fn a_refusal_during_the_role_check_prevents_a_model_free_write() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, db) = store();
    let cell = EngineCell::default();
    let planned = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let clock = {
        let (refuse, planned, fired) = (
            refuse_through(&cell),
            Arc::clone(&planned),
            Arc::clone(&fired),
        );
        Arc::new(move || {
            if planned.load(Ordering::SeqCst) && !fired.swap(true, Ordering::SeqCst) {
                refuse();
            }
            0
        })
    };
    let hook = {
        let planned = Arc::clone(&planned);
        Arc::new(move || planned.store(true, Ordering::SeqCst))
    };
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(PlannedOnly { hook })])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
            .with_clock(clock),
    );
    cell.set(Arc::downgrade(&engine)).unwrap();
    let settings = Settings::default();
    let client = Arc::new(Client::new(&[], &[]));
    engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now_ms());
    make_due(&db, "project");
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

    assert!(fired.load(Ordering::SeqCst), "the role check never ran");
    assert!(client.children().is_empty());
    assert_eq!(written(&db), (false, 0));
    assert_eq!(run_end(&db).0.as_deref(), Some("skipped"));
}

/// The real model-free planners (docs upkeep's and reflect's watermarks)
/// return what they found as a planning write instead of writing while
/// planning, so a refusal learned while they plan (here, as the engine asks
/// for the project's embedding provider) leaves their watermarks unset.
#[tokio::test]
async fn the_docs_and_reflect_planners_write_nothing_once_the_project_is_refused() {
    use crate::dreamer::checkout::tests::Repo;
    use crate::dreamer::tasks::{maintain_docs::MaintainDocs, reflect_events::ReflectEvents};
    let repo = Repo::new(&[("ARCHITECTURE.md", "# Architecture\n")]);
    let root = repo.path().to_str().unwrap();
    for (kind, task) in [
        (
            "maintain-docs",
            Box::new(MaintainDocs::default()) as Box<dyn Task>,
        ),
        ("reflect-patterns", Box::new(ReflectEvents) as Box<dyn Task>),
    ] {
        let (_dir, db) = store();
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
        let cell = EngineCell::default();
        let refuse = refuse_through(&cell);
        let engine = Arc::new(
            Engine::new("this", vec![task])
                .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
                .with_embedding(Arc::new(move |_: &str| {
                    refuse();
                    None
                })),
        );
        cell.set(Arc::downgrade(&engine)).unwrap();
        let settings = Settings::default();
        let client = Arc::new(crate::dreamer::run::tests::reading_client(&["p/a"], &[]));
        let mut profile = crate::memory_profile::prompt_profile(None).unwrap();
        for declaration in profile.body["tasks"].as_array_mut().unwrap() {
            if declaration["kind"] == kind {
                declaration["enabled"] = serde_json::json!(true);
            }
        }
        engine.see_project(&db, PROJECT, root, Arc::new(profile), &settings, now);
        make_due(&db, "project");
        DispatchFence::tick(&engine, &db, &client, &settings, now)
            .settled(&engine)
            .await;

        assert!(client.children().is_empty(), "{kind}");
        let watermark: Option<String> = db
            .with_connection(|conn| {
                conn.query_row("SELECT watermark_json FROM dream_schedules", [], |row| {
                    row.get(0)
                })
            })
            .unwrap();
        assert_eq!(watermark, None, "{kind}");
        let (outcome, error) = run_end(&db);
        assert_eq!(outcome.as_deref(), Some("skipped"), "{kind}");
        assert!(
            error.as_deref().is_some_and(|error| error == REASON),
            "{kind}: {error:?}"
        );
    }
}

/// A task that tries to write while it plans, around the engine's gate.
struct WritesWhilePlanning;

impl Task for WritesWhilePlanning {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        context
            .db
            .with_connection(|conn| {
                conn.execute_batch(
                    "CREATE TABLE written(run INTEGER); INSERT INTO written VALUES(1);",
                )
            })
            .map_err(|error| error.to_string())?;
        Ok(vec![Box::new(WritingBatch)])
    }
}

/// A planner gets the store for reading only, so a task can't write around
/// the gate while it plans: its write fails, the run ends failed on its
/// input with nothing written and no model called, and the store takes
/// writes again afterwards.
#[tokio::test]
async fn a_planner_that_writes_while_planning_writes_nothing() {
    let (_dir, db) = store();
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(WritesWhilePlanning)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    engine.see_project_context(&db, PROJECT, FOLDER, None, &settings, now_ms());
    make_due(&db, "project");
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;

    assert!(client.children().is_empty());
    assert_eq!(written(&db), (false, 0));
    let (outcome, error) = run_end(&db);
    assert_eq!(outcome.as_deref(), Some("failed"));
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("readonly")),
        "{error:?}"
    );
    db.with_connection(|conn| conn.execute_batch("CREATE TABLE after_the_run(x INTEGER)"))
        .unwrap();
}

/// How many connections in [`two_writers_settle_a_refused_slot_once`] have
/// found the store's writer lock held.
static WAITING_WRITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A busy handler that counts each statement that finds the writer lock
/// held, then retries until it is free.
fn count_waiting_writer(tries: i32) -> bool {
    if tries == 0 {
        WAITING_WRITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    std::thread::yield_now();
    true
}

/// A slot is settled once, even by two processes at the same time. Two
/// engines with connections of their own to one store, as two module
/// processes have, both find the refused project's slot due and both reach
/// the write while a third connection holds the writer lock. Once it is
/// released, the first settles the slot and the second changes nothing, as
/// does a round after a restart. (One process with two connections stands
/// in for two processes: SQLite's locks are per connection.)
#[test]
fn two_writers_settle_a_refused_slot_once() {
    let (dir, db) = store();
    let settings = Settings::default();
    engine(classify()).see_project_context(&db, PROJECT, FOLDER, None, &settings, now_ms());
    make_due(&db, "project");
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TABLE settlements(reason TEXT);
             CREATE TRIGGER audit_settlement AFTER UPDATE ON dream_schedules
             BEGIN INSERT INTO settlements VALUES(NEW.last_error); END;",
        )
    })
    .unwrap();
    let path = dir.path().join("context.db");
    let writers: Vec<Arc<ContextDb>> = (0..2)
        .map(|_| {
            let writer = Arc::new(ContextDb::open(&path).unwrap());
            writer
                .with_connection(|conn| conn.busy_handler(Some(count_waiting_writer)))
                .unwrap();
            writer
        })
        .collect();
    let mut blocker = rusqlite::Connection::open(&path).unwrap();
    let held = blocker
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let threads: Vec<_> = writers
        .into_iter()
        .zip(["left", "right"])
        .map(|(writer, reason)| {
            std::thread::spawn(move || {
                let engine = engine(classify());
                engine.see_refused_project(PROJECT, reason);
                engine.tick(
                    &writer,
                    &Arc::new(Client::new(&[], &[])),
                    &Settings::default(),
                    now_ms(),
                );
            })
        })
        .collect();
    while WAITING_WRITERS.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        std::thread::yield_now();
    }
    held.commit().unwrap();
    for thread in threads {
        thread.join().unwrap();
    }
    let now = now_ms();
    let restarted = engine(classify());
    restarted.see_refused_project(PROJECT, "restart");
    restarted.tick(&db, &Arc::new(Client::new(&[], &[])), &settings, now);

    let reasons: Vec<String> = db
        .with_connection(|conn| {
            conn.prepare("SELECT reason FROM settlements ORDER BY rowid")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(reasons.len(), 1, "the slot was settled {reasons:?}");
    let [(_, _, status, _, due)] = &schedules(&db)[..] else {
        panic!("{:?}", schedules(&db));
    };
    assert_eq!(status.as_deref(), Some("skipped"));
    assert!(due.is_some_and(|due| due > now), "{due:?}");
}
