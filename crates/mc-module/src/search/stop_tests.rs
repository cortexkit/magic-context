//! What tells a hint's search to stop, and what interrupting does to the
//! connection it reads on.

use std::cell::Cell;
use std::time::Duration;

use rusqlite::Connection;
use tokio::time::Instant;

use super::stop::Stop;
use crate::context_db::interrupt_when;

/// Takes many more steps than SQLite runs between two stop checks.
fn long_read(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 100000)
         SELECT count(*) FROM n",
        [],
        |row| row.get(0),
    )
}

#[tokio::test(start_paused = true)]
async fn a_search_stops_at_its_deadline_or_when_nobody_waits() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let (timed, left) = (Stop::at(deadline), Stop::at(deadline));
    let (_waiting, leaving) = (timed.waiting(), left.waiting());
    let reader = left.clone();
    assert!(!timed.is_due() && !left.is_due());
    drop(leaving);
    assert!(reader.is_due(), "the reader's copy must see who left");
    assert!(!timed.is_due());
    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(!timed.is_due());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(timed.is_due());
}

#[test]
fn work_that_is_already_too_late_does_not_start() {
    let mut conn = Connection::open_in_memory().unwrap();
    let answer = interrupt_when(&mut conn, || true, |_| panic!("started")).unwrap();
    assert_eq!(answer, None::<()>);
}

#[test]
fn work_cut_short_after_its_last_read_has_no_answer() {
    thread_local! {
        static DUE: Cell<bool> = const { Cell::new(false) };
    }
    let mut conn = Connection::open_in_memory().unwrap();
    let whole = interrupt_when(&mut conn, || DUE.get(), |conn| long_read(conn).unwrap()).unwrap();
    assert_eq!(whole, Some(100_000));
    let cut = interrupt_when(
        &mut conn,
        || DUE.get(),
        |conn| {
            let read = long_read(conn).unwrap();
            DUE.set(true);
            read
        },
    )
    .unwrap();
    assert_eq!(cut, None);
}

#[test]
fn an_interrupted_connection_serves_the_next_user_even_after_a_panic() {
    for panics in [false, true] {
        thread_local! {
            static DUE: Cell<bool> = const { Cell::new(false) };
        }
        DUE.set(false);
        let mut conn = Connection::open_in_memory().unwrap();
        let mut interrupted = None;
        let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            interrupt_when(
                &mut conn,
                || DUE.get(),
                |conn| {
                    DUE.set(true);
                    interrupted = Some(long_read(conn));
                    assert!(!panics, "the search failed");
                },
            )
        }));
        assert_eq!(end.is_err(), panics);
        assert_eq!(
            interrupted.unwrap().unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(long_read(&conn), Ok(100_000), "panicked: {panics}");
    }
}
