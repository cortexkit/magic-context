//! Drive real retire timer wakes on a paused clock, without a background loop.

use std::sync::Arc;

use tokio::time::Instant;

use super::fixture_tests::{store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{complete, held_by, opened, unopened, Listed, TestHost};
use crate::agent_data::journal::Imports;
use crate::retire::listing::Listing;
use crate::retire::round::HELD_BY_ANOTHER;
use crate::retire::{rows, Retire, REPEAT_AFTER};

type FixtureRetire = Retire<Arc<Listed>, Arc<TestHost>>;

fn fixture() -> (tempfile::TempDir, Arc<FixtureRetire>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let list = Listed::with([complete(vec![opened(AGENT, AGENT, HARNESS, GONE)], true)]);
    (dir, Retire::new(list, host))
}

fn scheduled(retire: &FixtureRetire) -> Option<Instant> {
    *retire.timer.lock().unwrap()
}

fn chat_state(retire: &FixtureRetire, chat: &str) -> Option<String> {
    rows::decided(&retire.host.conn.lock().unwrap(), chat)
        .unwrap()
        .map(|(state, _)| state)
}

async fn next_round(retire: &Arc<FixtureRetire>) {
    assert!(scheduled(retire).is_some(), "no next round scheduled");
    retire.wake.notified().await;
    retire.step().await;
}

/// Count timer-driven rounds, including an iteration cap so a past timer
/// fails instead of keeping virtual time from advancing indefinitely.
async fn ten_minutes_of_deferrals(retire: &Arc<FixtureRetire>) {
    retire.check().await;
    let first = Instant::now();
    next_round(retire).await; // The first due decision, one minute after the first read.
    let start = Instant::now();
    assert_eq!(start, first + REPEAT_AFTER);
    let horizon = start + 10 * REPEAT_AFTER;
    let mut rounds = Vec::new();
    while scheduled(retire).is_some_and(|due| due <= horizon) && rounds.len() < 40 {
        next_round(retire).await;
        rounds.push(Instant::now() - start);
    }
    assert_eq!(
        rounds,
        (1..=10)
            .map(|minute| minute * REPEAT_AFTER)
            .collect::<Vec<_>>(),
        "{} further rounds and {} list reads over {:?} of virtual time",
        rounds.len(),
        retire.source.reads(),
        Instant::now() - start,
    );
    assert_eq!(retire.source.reads(), 12);
    assert_eq!(scheduled(retire), Some(horizon + REPEAT_AFTER));
}

#[tokio::test(start_paused = true)]
async fn a_move_frozen_chat_retries_each_minute_then_deletes_when_unfrozen() {
    let (_dir, retire) = fixture();
    retire.host.frozen.lock().unwrap().insert(GONE.into());
    ten_minutes_of_deferrals(&retire).await;
    retire.host.frozen.lock().unwrap().clear();
    next_round(&retire).await;
    assert_eq!(chat_state(&retire, GONE).as_deref(), Some("deleted"));
    assert_eq!(retire.source.reads(), 13);
    assert_eq!(scheduled(&retire), None);
}

#[tokio::test(start_paused = true)]
async fn a_failed_decision_write_retries_each_minute_and_still_warns_each_time() {
    let (_dir, retire) = fixture();
    retire
        .host
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_decision BEFORE INSERT ON retire_chats
         WHEN NEW.state = 'deleting' BEGIN SELECT RAISE(FAIL, 'test decision write failure'); END;",
        )
        .unwrap();
    let log = crate::test_log::capture();
    ten_minutes_of_deferrals(&retire).await;
    assert_eq!(chat_state(&retire, GONE), None);
    assert_eq!(log.count("retire: deciding a round's chats failed"), 11);
}

#[tokio::test(start_paused = true)]
async fn a_busy_move_journal_retries_each_minute() {
    let (_dir, retire) = fixture();
    *retire.host.imports.lock().unwrap() = Imports::Busy;
    ten_minutes_of_deferrals(&retire).await;
    assert_eq!(chat_state(&retire, GONE), None);
}

#[tokio::test(start_paused = true)]
async fn a_younger_sighting_waits_for_the_next_cadence_beside_a_deferred_chat() {
    let (_dir, retire) = fixture();
    retire.host.frozen.lock().unwrap().insert(GONE.into());
    retire.check().await;
    let first = Instant::now();
    tokio::time::advance(REPEAT_AFTER / 2).await;
    *retire.source.script.lock().unwrap() = [complete(
        vec![
            opened(AGENT, AGENT, HARNESS, GONE),
            opened(AGENT, AGENT, HARNESS, OTHER),
        ],
        true,
    )]
    .into();
    retire.check().await;
    assert_eq!(scheduled(&retire), Some(first + REPEAT_AFTER));
    next_round(&retire).await;
    assert_eq!(Instant::now(), first + REPEAT_AFTER);
    let next = first + 2 * REPEAT_AFTER;
    assert_eq!(scheduled(&retire), Some(next));
    assert_eq!(chat_state(&retire, OTHER), None);
    next_round(&retire).await;
    assert_eq!(Instant::now(), next);
    assert_eq!(chat_state(&retire, OTHER).as_deref(), Some("deleted"));
    assert_eq!(chat_state(&retire, GONE), None);
    assert_eq!(scheduled(&retire), Some(next + REPEAT_AFTER));
}

#[tokio::test(start_paused = true)]
async fn a_move_wait_is_logged_once_until_the_hold_ends_and_returns() {
    let (_dir, retire) = fixture();
    let log = crate::test_log::capture();
    let move_line = "retire: a move holds a retired agent's chat";
    *retire.source.script.lock().unwrap() = [complete(
        vec![
            opened(AGENT, AGENT, HARNESS, GONE),
            opened(AGENT, AGENT, HARNESS, OTHER),
        ],
        true,
    )]
    .into();
    retire
        .host
        .frozen
        .lock()
        .unwrap()
        .extend([GONE.into(), OTHER.into()]);
    retire.check().await;
    for _ in 0..3 {
        next_round(&retire).await;
    }
    assert_eq!(log.count(move_line), 2);
    retire.host.frozen.lock().unwrap().remove(GONE);
    // Keep the chat undecided for a different reason so a subsequent move
    // can hold the same chat again.
    *retire.host.imports.lock().unwrap() = Imports::Busy;
    next_round(&retire).await;
    assert_eq!(log.count(move_line), 2);
    *retire.host.imports.lock().unwrap() = Imports::Read(Vec::new());
    retire.host.frozen.lock().unwrap().insert(GONE.into());
    next_round(&retire).await;
    next_round(&retire).await;
    assert_eq!(log.count(move_line), 3);

    retire.source.script.lock().unwrap().clear();
    next_round(&retire).await;
    assert_eq!(scheduled(&retire), None);
    *retire.source.script.lock().unwrap() =
        [complete(vec![opened(AGENT, AGENT, HARNESS, GONE)], true)].into();
    retire.check().await;
    next_round(&retire).await;
    assert_eq!(log.count(move_line), 4);
}

#[tokio::test(start_paused = true)]
async fn nothing_waiting_does_not_schedule_a_round() {
    let (_dir, retire) = fixture();
    retire.source.script.lock().unwrap().clear();
    retire.check().await;
    assert_eq!(retire.source.reads(), 1);
    assert_eq!(scheduled(&retire), None);
}

async fn assert_chat_retries(retire: &Arc<FixtureRetire>, keeps_sighting: bool) {
    let due = Instant::now() + REPEAT_AFTER;
    let reads = retire.source.reads();
    next_round(retire).await;
    assert_eq!(Instant::now(), due);
    assert_eq!(retire.source.reads(), reads + 1);
    assert_eq!(scheduled(retire), Some(due + REPEAT_AFTER));
    assert_eq!(chat_state(retire, GONE), None);
    assert_eq!(retire.host.gate.retired(GONE), None);
    assert_eq!(
        retire.sightings.lock().unwrap().contains_key(GONE),
        keeps_sighting
    );
}

#[tokio::test(start_paused = true)]
async fn a_move_prepare_refusing_the_retire_hold_retries_a_minute_later() {
    let (_dir, retire) = fixture();
    retire.check().await;
    let _prepare = retire.host.gate.claim_for_move(GONE).unwrap();
    for _ in 0..10 {
        assert_chat_retries(&retire, true).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_journal_at_either_read_keeps_a_due_retry() {
    for (after_look, problem) in [
        (false, Imports::Unreadable("first journal lookup".into())),
        (true, Imports::Unreadable("second journal lookup".into())),
        (true, Imports::Busy),
    ] {
        let (_dir, retire) = fixture();
        retire.check().await;
        for _ in 0..10 {
            let problem = problem.clone();
            if after_look {
                *retire.host.imports.lock().unwrap() = Imports::Read(Vec::new());
                *retire.host.after_holders.lock().unwrap() = Some(Box::new(move |host| {
                    *host.imports.lock().unwrap() = problem;
                }));
            } else {
                *retire.host.imports.lock().unwrap() = problem;
            }
            assert_chat_retries(&retire, true).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_store_read_keeps_the_due_sighting_and_retries() {
    for (sql, warning) in [
        (
            "CREATE TEMP VIEW session_agent AS SELECT * FROM missing_stamps",
            "reading what the store holds for retired agents' chats failed",
        ),
        (
            "CREATE TEMP VIEW schema_migrations_meta AS SELECT 'fixture_key' AS key",
            "reading the store failed before a decision",
        ),
    ] {
        let (_dir, retire) = fixture();
        retire.check().await;
        // Only the writer sees the substitute view; the fixture's normal
        // schema remains in place for the other reads.
        retire.host.conn.lock().unwrap().execute_batch(sql).unwrap();
        let log = crate::test_log::capture();
        for _ in 0..10 {
            assert_chat_retries(&retire, true).await;
        }
        assert_eq!(log.count(warning), 10);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_holder_read_retries_without_changing_which_sighting_is_kept() {
    for after_look in [false, true] {
        let (dir, retire) = fixture();
        retire.check().await;
        let path = dir.path().join("sessions.db");
        let unreadable_holder = |path| {
            // SQLite stores the blob, but a holder read cannot decode its
            // runner as a string.
            rusqlite::Connection::open(path).unwrap().execute(
                "INSERT INTO memory_contexts(runner, harness, session, context) VALUES (X'FE', ?1, ?2, '{}')",
                [HARNESS, GONE],
            ).unwrap();
        };
        let log = crate::test_log::capture();
        if !after_look {
            unreadable_holder(path.clone());
        }
        for attempt in 0..10 {
            if after_look {
                rusqlite::Connection::open(&path)
                    .unwrap()
                    .execute(
                        "DELETE FROM memory_contexts WHERE runner = X'FE' AND session = ?1",
                        [GONE],
                    )
                    .unwrap();
                let path = path.clone();
                *retire.host.after_holders.lock().unwrap() =
                    Some(Box::new(move |_| unreadable_holder(path)));
            }
            // A failed look forgets the sighting; the next read sights the
            // chat again without looking for holders until it is due.
            assert_chat_retries(&retire, after_look || attempt % 2 == 1).await;
        }
        let warning = if after_look {
            "the session store could not be read before a decision"
        } else {
            "the holders of a retired agent's chat could not be read"
        };
        assert_eq!(log.count(warning), if after_look { 10 } else { 5 });
    }
}

#[tokio::test(start_paused = true)]
async fn a_plan_write_deferring_the_first_batch_keeps_a_due_retry() {
    let (_dir, retire) = fixture();
    retire.check().await;
    for _ in 0..10 {
        *retire.host.after_holders.lock().unwrap() = Some(Box::new(|host| {
            rows::bump_plan_epoch(&host.conn.lock().unwrap()).unwrap();
        }));
        assert_chat_retries(&retire, true).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unsettled_list_and_busy_journal_keep_the_earlier_future_deadline() {
    let (_dir, retire) = fixture();
    *retire.source.script.lock().unwrap() = [complete(
        vec![unopened(AGENT, "opencode2-session", "ref")],
        false,
    )]
    .into();
    *retire.host.imports.lock().unwrap() = Imports::Busy;
    let first = Instant::now();
    retire.check().await;
    assert_eq!(scheduled(&retire), Some(first + REPEAT_AFTER));
    next_round(&retire).await;
    assert_eq!(retire.source.reads(), 2);
    assert_eq!(Instant::now(), first + REPEAT_AFTER);
    assert_eq!(scheduled(&retire), Some(first + 2 * REPEAT_AFTER));
}

#[tokio::test(start_paused = true)]
async fn an_unsettled_list_keeps_its_backoff_if_the_store_read_fails() {
    let (_dir, retire) = fixture();
    *retire.source.script.lock().unwrap() =
        [complete(vec![opened(AGENT, AGENT, HARNESS, GONE)], false)].into();
    *retire.list_retries.lock().unwrap() = 1;
    retire
        .host
        .conn
        .lock()
        .unwrap()
        .execute_batch("CREATE TEMP VIEW session_agent AS SELECT * FROM missing_stamps")
        .unwrap();
    let first = Instant::now();
    let log = crate::test_log::capture();
    retire.check().await;
    assert_eq!(
        log.count("reading what the store holds for retired agents' chats failed"),
        1
    );
    assert_eq!(
        scheduled(&retire),
        Some(first + crate::retire::LIST_RETRY[1])
    );
}

/// With no expected reason, force the intervening round's store read to fail.
async fn assert_intervening_read_breaks_pair(intervening: Listing, reason: Option<&str>) {
    let (_dir, retire) = fixture();
    let chat = opened(AGENT, AGENT, HARNESS, GONE);
    retire.check().await;
    let first = Instant::now();
    assert!(retire.sightings.lock().unwrap().contains_key(GONE));

    tokio::time::advance(REPEAT_AFTER / 2).await;
    *retire.source.script.lock().unwrap() = [intervening, complete(vec![chat], true)].into();
    if reason.is_none() {
        // The temporary view breaks the store read even with an empty list.
        retire
            .host
            .conn
            .lock()
            .unwrap()
            .execute_batch("CREATE TEMP VIEW retire_chats AS SELECT * FROM missing_table")
            .unwrap();
    }
    let log = crate::test_log::capture();
    retire.check().await;
    let forgotten = !retire.sightings.lock().unwrap().contains_key(GONE);
    let failures = log.count("reading what the store holds for retired agents' chats failed");
    {
        let conn = retire.host.conn.lock().unwrap();
        if let Some(reason) = reason {
            assert_eq!(failures, 0);
            let stored: (String, String) = conn
                .query_row(
                    "SELECT state, reason FROM retire_chats WHERE session = ?1",
                    [GONE],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(stored, ("left_stored".into(), reason.into()));
        } else {
            assert_eq!(failures, 1);
            conn.execute_batch("DROP VIEW temp.retire_chats").unwrap();
        }
    }

    // The first timer still stands. The third read is late enough to use
    // the original sighting, but must wait for a fourth read to confirm it.
    next_round(&retire).await;
    assert_eq!(Instant::now(), first + REPEAT_AFTER);
    assert_eq!(retire.source.reads(), 3);
    assert_eq!(
        chat_state(&retire, GONE),
        None,
        "the third read used a stale sighting"
    );
    assert!(forgotten, "the intervening read did not end the sighting");
    assert_eq!(retire.sightings.lock().unwrap()[GONE].ended, Instant::now());

    let fourth = first + 2 * REPEAT_AFTER;
    assert_eq!(scheduled(&retire), Some(fourth));
    next_round(&retire).await;
    assert_eq!(Instant::now(), fourth);
    assert_eq!(retire.source.reads(), 4);
    assert_eq!(chat_state(&retire, GONE).as_deref(), Some("deleted"));
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(scheduled(&retire), None);
}

#[tokio::test(start_paused = true)]
async fn an_unlisting_read_breaks_the_pair_even_if_the_store_read_fails() {
    assert_intervening_read_breaks_pair(complete(Vec::new(), true), None).await;
}

#[tokio::test(start_paused = true)]
async fn a_list_that_is_not_caught_up_breaks_the_pair_even_if_the_store_read_fails() {
    let chat = opened(AGENT, AGENT, HARNESS, GONE);
    assert_intervening_read_breaks_pair(complete(vec![chat], false), None).await;
}

fn list_with_another_holder() -> Listing {
    let chat = opened(AGENT, AGENT, HARNESS, GONE);
    complete(vec![held_by(chat, "agent-live", "other-harness")], true)
}

#[tokio::test(start_paused = true)]
async fn a_list_with_another_holder_breaks_the_pair_even_if_the_store_read_fails() {
    assert_intervening_read_breaks_pair(list_with_another_holder(), None).await;
}

#[tokio::test(start_paused = true)]
async fn a_list_with_another_holder_breaks_the_pair_and_records_why_with_a_working_store() {
    assert_intervening_read_breaks_pair(list_with_another_holder(), Some(HELD_BY_ANOTHER)).await;
}
