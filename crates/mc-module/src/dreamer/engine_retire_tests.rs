//! The write gate discards a nightly run's whole result when a retire
//! started deleting a chat after the run started: what the run showed a
//! model may come from that chat. The second review's probe wrote an update
//! of an existing memory from an observation deleted since planning; at the
//! gate, every kind of write a run makes is discarded alike.

use super::*;
use crate::dreamer::task::{Batch, Task, TaskContext};
use crate::retire::tests::fixture_tests::{seed_session, AGENT, GONE, HARNESS};
use crate::retire::tests::support_tests::{complete, opened, Listed, TestHost};

/// One write of a nightly run: an update of an existing memory, as the
/// user-memory review makes from the observations it showed a model.
fn update(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "UPDATE memories SET content = 'Text derived from the retired chat' WHERE id = 1",
        [],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn content(db: &ContextDb) -> String {
    db.with_connection(|conn| {
        conn.query_row("SELECT content FROM memories WHERE id = 1", [], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

#[test]
fn a_run_whose_chat_was_deleted_since_it_started_has_its_whole_result_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES (1, 'project', 'pj-retire', 'swe:naming', 'NAMING', 'Prefers concise answers',
                     'h', 1, 1, 1, 1, 'dreamer')",
            [],
        )
    })
    .unwrap();
    let engine = Engine::new("this", Vec::new());
    let owner = OwnerKey::project("pj-retire");
    let window = || Ok(());
    let gate = |run_id| Gate {
        owner: &owner,
        carrier: "pj-retire",
        locks: &[],
        run_id,
        gens: &[],
        window: &window,
    };
    // Run 1 starts, then a retire starts deleting a chat, then run 1 writes.
    db.with_connection(|conn| crate::retire::fence::mark_run(conn, 1))
        .unwrap();
    db.with_connection(|conn| crate::retire::rows::begin_delete(conn, "ses_retired", "agent-1", 5))
        .unwrap();
    match engine.commit(&db, &gate(1), update) {
        Gated::Refused(reason) => {
            assert_eq!(reason.kind, SkipKind::ChatDeleted);
            assert!(
                reason.technical.contains("being deleted by a retire"),
                "{reason:?}"
            );
        }
        _ => panic!("the run's write was not discarded"),
    }
    assert_eq!(content(&db), "Prefers concise answers");
    // A run that started after the delete finished writes. (One that starts
    // while the chat is still being deleted could read its rows, and is
    // discarded too.)
    db.with_connection(|conn| crate::retire::rows::finish_delete(conn, "ses_retired", 6))
        .unwrap();
    db.with_connection(|conn| crate::retire::fence::mark_run(conn, 2))
        .unwrap();
    assert!(matches!(
        engine.commit(&db, &gate(2), update),
        Gated::Written(())
    ));
    assert_eq!(content(&db), "Text derived from the retired chat");
}

/// One batch that writes a row naming its run when applied, as the nightly
/// classify task does through the write gate.
struct WritesOneRow;

struct WriteBatch;

impl Task for WritesOneRow {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(WriteBatch)])
    }
}

impl run::TaskInput for WriteBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: crate::summary::fit::Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        (reply == "ok")
            .then_some(())
            .ok_or_else(|| format!("not ok: {reply}"))
    }
}

impl Batch for WriteBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        run: i64,
    ) -> Result<crate::dreamer::task::Applied, String> {
        tx.execute("INSERT INTO run_writes(run) VALUES (?1)", [run])
            .map_err(|error| error.to_string())?;
        Ok(crate::dreamer::task::Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

/// A run a person starts from the apps ("Run now") is started by its own
/// path, not by the scheduled one. It records what the retire had decided
/// before it reads anything, as every nightly run does, so its write gate
/// discards its result when a chat is being deleted.
#[tokio::test]
async fn a_run_a_person_starts_is_discarded_while_a_chat_is_being_deleted() {
    use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| {
        conn.execute_batch("CREATE TABLE run_writes(run INTEGER)")?;
        // The retire's record of run starts is shared by every test of this
        // process, and other tests' stores number their runs from 1. Number
        // this store's runs far from theirs, so a mark another test left
        // cannot stand in for this run's own.
        let other = store::start_run(conn, &OwnerKey::project("pj-other"), "t", "t", "swe", 1)?;
        conn.execute(
            "UPDATE dream_task_runs SET id = 734000001, ended_at = 1, outcome = 'applied' WHERE id = ?1",
            [other],
        )
    })
    .unwrap();
    db.with_connection(|conn| crate::retire::rows::begin_delete(conn, "ses_retired", "agent-1", 5))
        .unwrap();
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(WritesOneRow)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    let profile = Arc::new(crate::memory_profile::prompt_profile(None).unwrap());
    engine.see_project(
        &db,
        "pj-run-now",
        super::tests::FOLDER,
        profile,
        &settings,
        1,
    );
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_now(
            &db,
            &dispatch,
            &settings,
            "pj-run-now",
            "classify-memories",
            None,
        )
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;
    let (run, written): (i64, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT max(id) FROM dream_task_runs),
                        (SELECT count(*) FROM run_writes)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert!(run > 734000001, "the person's run was recorded");
    assert_eq!(written, 0, "the run's write was not discarded");
}

/// Every row of `table`, as quoted text, in order.
fn rows_of(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let columns: Vec<String> = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(!columns.is_empty(), "no table {table}");
    let select = columns
        .iter()
        .map(|column| format!("quote(\"{column}\")"))
        .collect::<Vec<_>>()
        .join(" || ',' || ");
    conn.prepare(&format!("SELECT {select} FROM \"{table}\" ORDER BY 1"))
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

const NIGHTLY_TABLES: [&str; 3] = ["dream_task_runs", "dream_locks", "dream_schedules"];
const RETIRE_TABLES: [&str; 3] = ["retire_chats", "session_agent", "retire_refs"];

/// A nightly task belongs to a project; the restart recovery releases the
/// task locks and settles the runs of a process proven gone. The retire
/// deletes chats under its own round and records. Neither takes the other's
/// lock or reads or writes the other's records: a recovery that runs while
/// a retire round waits for its second read changes nothing of the retire,
/// and the retire's delete changes nothing of the nightly tasks.
#[tokio::test(start_paused = true)]
async fn a_nightly_restart_recovery_while_a_retire_round_waits_leaves_each_others_records_alone() {
    use crate::dreamer::restart::{self, Liveness};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let host = Arc::new(TestHost::new(
        crate::retire::tests::fixture_tests::store(dir.path()),
        dir.path(),
    ));
    assert!(seed_session(&host.conn.lock().unwrap(), GONE, HARNESS, 2).is_empty());
    let listing = || complete(vec![opened(AGENT, AGENT, HARNESS, GONE)], true);
    let retire =
        crate::retire::Retire::new(Listed::with([listing(), listing()]), Arc::clone(&host));

    // The first read sights the chat; the round waits a minute for the
    // second before anything is decided.
    retire.check().await;
    let decided = |conn: &rusqlite::Connection| {
        crate::retire::rows::decided(conn, GONE)
            .unwrap()
            .map(|(state, _)| state)
    };
    assert_eq!(decided(&host.conn.lock().unwrap()), None);

    // A nightly run of a process that stopped, holding its project's task
    // lock, as a module restart finds it.
    const START: i64 = 1_800_000_000_000;
    const DEAD_HOLDER: &str = "ck-mc:2147483647";
    let owner = OwnerKey::project("pj-nightly");
    let kind = crate::dreamer::tasks::classify::KIND;
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    store::ensure_schedule(&conn, &owner, kind, "0 5 * * *", START).unwrap();
    store::due_at(&conn, &owner, kind, START).unwrap();
    let due = store::schedule_of(&conn, &owner, kind).unwrap().unwrap();
    restart::start_run(
        &mut conn,
        &due,
        kind,
        "swe",
        START,
        DEAD_HOLDER,
        i32::MAX as u32,
    )
    .unwrap();
    assert!(store::lock(
        &mut conn,
        &owner,
        DEAD_HOLDER,
        kind,
        START,
        START + 3_600_000
    )
    .unwrap());

    let retire_before: Vec<_> = RETIRE_TABLES
        .iter()
        .map(|table| rows_of(&conn, table))
        .collect();
    let recovery = restart::recover(
        &mut conn,
        START + 1,
        restart::pid_namespace().as_deref(),
        |_| Liveness::Gone,
    )
    .unwrap();
    assert_eq!(recovery.closed, 1);
    // Death is proven only where the PID namespace can be read (Linux).
    if restart::pid_namespace().is_some() {
        assert_eq!(
            store::lock_holder(&conn, &owner, START + 1).unwrap(),
            None,
            "the recovery released the stopped process's lock"
        );
    }
    let retire_after: Vec<_> = RETIRE_TABLES
        .iter()
        .map(|table| rows_of(&conn, table))
        .collect();
    assert_eq!(
        retire_after, retire_before,
        "the recovery wrote a retire record"
    );

    // The retire's second read, a minute after the first, decides and
    // deletes; the nightly records stay as the recovery left them.
    let nightly_before: Vec<_> = NIGHTLY_TABLES
        .iter()
        .map(|table| rows_of(&conn, table))
        .collect();
    tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(
        decided(&host.conn.lock().unwrap()).as_deref(),
        Some("deleted")
    );
    let nightly_after: Vec<_> = NIGHTLY_TABLES
        .iter()
        .map(|table| rows_of(&conn, table))
        .collect();
    assert_eq!(
        nightly_after, nightly_before,
        "the retire wrote a nightly record"
    );
}
