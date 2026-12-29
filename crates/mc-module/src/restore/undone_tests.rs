use std::fs;

use cortexkit_restore::folder::{Undone, UNDONE_NAME};
use rusqlite::{params, Connection};

use super::startup::open_at;
use super::startup_tests::Fixture;
use crate::dreamer::cron;

const HOUR: i64 = 3_600_000;
const HOURLY: &str = "0 * * * *";
/// Its only time in the year is not near [`RESTORED`].
const YEARLY: &str = "0 0 1 7 *";
const RESTORED: i64 = 1_798_286_430_000;
const UNDONE: i64 = RESTORED + 2 * HOUR;
/// The computer was off for a while after the undo.
const NOW: i64 = UNDONE + 5 * HOUR;

/// (task, schedule, due time, whether the restored stores may have worked it)
const TASKS: [(&str, &str, i64, bool); 6] = [
    ("due in between", HOURLY, RESTORED + HOUR, true),
    ("a retry in between", YEARLY, RESTORED + HOUR, true),
    ("overdue at the restore", HOURLY, RESTORED - HOUR, true),
    (
        "overdue, no time in between",
        YEARLY,
        RESTORED - HOUR,
        false,
    ),
    ("due after the undo", HOURLY, UNDONE + HOUR, false),
    ("future", HOURLY, NOW + HOUR, false),
];

fn fixture() -> Fixture {
    let f = Fixture::new();
    let conn = Connection::open(f.context()).unwrap();
    for (task, schedule, due, _) in TASKS {
        conn.execute(
            "INSERT INTO dream_schedules (level, owner_id, task, schedule, next_due_at)
             VALUES ('project', 'p', ?1, ?2, ?3)",
            params![task, schedule, due],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO dream_schedules (level, owner_id, task, schedule, next_due_at)
         VALUES ('project', 'p', 'switched off', '', NULL)",
        [],
    )
    .unwrap();
    f
}

fn leave_file(f: &Fixture) {
    Undone::write(f.dir(), "rr_undone", RESTORED as u64, UNDONE as u64).unwrap();
}

fn start(f: &Fixture) {
    drop(
        open_at(
            &f.context(),
            || Ok(f.sessions()),
            crate::MODULE_ID,
            || NOW,
            |_| (),
        )
        .unwrap(),
    );
}

fn due(f: &Fixture) -> Vec<(String, Option<i64>)> {
    Connection::open(f.context())
        .unwrap()
        .prepare("SELECT task, next_due_at FROM dream_schedules ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn expected(moved: impl Fn(i64, bool) -> Option<i64>) -> Vec<(String, Option<i64>)> {
    TASKS
        .iter()
        .map(|&(task, schedule, due, worked)| {
            let next = moved(due, worked).map(|after| cron::next_due(schedule, after).unwrap());
            (task.to_owned(), Some(next.unwrap_or(due)))
        })
        .chain([("switched off".to_owned(), None)])
        .collect()
}

#[test]
fn an_undone_restore_does_not_work_a_night_again_that_the_restored_stores_had() {
    let f = fixture();
    leave_file(&f);
    start(&f);
    let after_undo = expected(|_, worked| worked.then_some(UNDONE));
    assert_eq!(due(&f), after_undo);
    assert!(!f.dir().join(UNDONE_NAME).exists());

    // Deleting the file can fail, and the next start then does it all again.
    leave_file(&f);
    start(&f);
    assert_eq!(due(&f), after_undo);
}

#[test]
fn a_start_without_an_undone_restore_leaves_overdue_nights_due() {
    let f = fixture();
    let before = due(&f);
    start(&f);
    assert_eq!(due(&f), before);
}

#[test]
fn an_unreadable_file_moves_everything_that_is_due_now() {
    let f = fixture();
    fs::write(f.dir().join(UNDONE_NAME), b"{").unwrap();
    start(&f);
    assert_eq!(due(&f), expected(|due, _| (due <= NOW).then_some(NOW)));
    assert!(!f.dir().join(UNDONE_NAME).exists());
}

#[test]
fn a_change_that_cannot_be_saved_keeps_the_file_for_the_next_start() {
    let f = fixture();
    leave_file(&f);
    let sql = |sql: &str| {
        Connection::open(f.context())
            .unwrap()
            .execute_batch(sql)
            .unwrap()
    };
    sql("CREATE TRIGGER full BEFORE UPDATE ON dream_schedules
           WHEN OLD.task = 'overdue at the restore'
           BEGIN SELECT RAISE(ABORT, 'disk full'); END;");
    let before = due(&f);
    start(&f);
    assert_eq!(due(&f), before, "part of the change was saved");
    assert!(f.dir().join(UNDONE_NAME).exists());
    sql("DROP TRIGGER full");
    start(&f);
    assert_eq!(due(&f), expected(|_, worked| worked.then_some(UNDONE)));
}

#[tokio::test]
async fn nightly_rounds_wait_for_the_undo_save_then_resume_without_a_restart() {
    use std::sync::Arc;

    let f = fixture();
    leave_file(&f);
    let conn = Connection::open(f.context()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER blocked BEFORE UPDATE ON dream_schedules
         BEGIN SELECT RAISE(ABORT, 'schedule write failed'); END;",
    )
    .unwrap();
    let (db, store) = open_at(
        &f.context(),
        || Ok(f.sessions()),
        crate::MODULE_ID,
        || UNDONE,
        |_| (),
    )
    .unwrap();
    let client = crate::transport::SubcRunnerClient::new(
        f.dir().join("not-a-daemon"),
        Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
    );
    let module = crate::module::Module::new(
        client,
        crate::pass::Settings::default(),
        Some(db),
        Some(store),
    );
    let db = module.context_store().unwrap();
    let engine = module.dreamer_engine().unwrap();
    let settings = crate::dreamer::engine::Settings::default();
    assert!(!module.dreamer_round(db, engine, &settings, UNDONE).await);
    assert!(f.dir().join(UNDONE_NAME).exists());
    assert_eq!(due(&f), expected(|_, _| None));

    conn.execute_batch("DROP TRIGGER blocked").unwrap();
    assert!(module.dreamer_round(db, engine, &settings, UNDONE).await);
    assert!(!f.dir().join(UNDONE_NAME).exists());
    assert_eq!(due(&f), expected(|_, worked| worked.then_some(UNDONE)));
}

#[test]
fn failure_to_remove_the_undo_marker_does_not_hold_nightly_work() {
    let f = fixture();
    let (db, _) = open_at(
        &f.context(),
        || Ok(f.sessions()),
        crate::MODULE_ID,
        || UNDONE,
        |_| (),
    )
    .unwrap();
    // The marker still needs conservative settlement, but it is not a file
    // the process can remove with unlink.
    fs::create_dir(f.dir().join(UNDONE_NAME)).unwrap();
    assert!(crate::restore::settle_undone(&db, || UNDONE));
    assert!(f.dir().join(UNDONE_NAME).exists());
    assert_eq!(
        due(&f),
        expected(|due, _| (due <= UNDONE).then_some(UNDONE))
    );
}
