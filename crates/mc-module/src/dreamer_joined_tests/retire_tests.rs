use crate::dreamer::store::{self, OwnerKey};
use crate::retire::tests::fixture_tests::{seed_session, AGENT, GONE, HARNESS};
use crate::retire::tests::support_tests::{complete, opened, Listed, TestHost};
use std::sync::Arc;

fn begin(conn: &rusqlite::Connection) {
    crate::retire::rows::begin_delete(conn, "ses_retired", "agent-1", 5).unwrap();
}

#[test]
fn a_run_whose_chat_was_deleted_since_it_started_has_its_whole_result_discarded() {
    mc_dreamer::dreamer::engine::retire_tests::a_run_whose_chat_was_deleted_since_it_started_has_its_whole_result_discarded(begin, |conn| {
        crate::retire::rows::finish_delete(conn, "ses_retired", 6).unwrap();
    });
}

#[tokio::test]
async fn a_run_a_person_starts_is_discarded_while_a_chat_is_being_deleted() {
    mc_dreamer::dreamer::engine::retire_tests::a_run_a_person_starts_is_discarded_while_a_chat_is_being_deleted(begin).await;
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
    use mc_dreamer::dreamer::restart_test_support as restart;
    use restart::Liveness;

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
    let kind = mc_dreamer::dreamer::tasks::classify::KIND;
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
