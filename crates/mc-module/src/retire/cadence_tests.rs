//! Paused-clock tests of timer rounds mixed with list reads that changes start.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use super::fixture_tests::{store, AGENT, GONE, HARNESS, OTHER};
use super::support_tests::{complete, opened, Listed, TestHost};
use crate::retire::listing::{Listing, RetiredChats};
use crate::retire::{rows, Retire, LIST_RETRY, REPEAT_AFTER};

struct SlowList {
    inner: Arc<Listed>,
    delay: Mutex<Duration>,
}

impl RetiredChats for Arc<SlowList> {
    async fn read(&self) -> Listing {
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.inner.read().await
    }
}

type Fixture = Retire<Arc<SlowList>, Arc<TestHost>>;

fn fixture() -> (tempfile::TempDir, Arc<Fixture>) {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(TestHost::new(store(dir.path()), dir.path()));
    let list = Arc::new(SlowList {
        inner: Arc::new(Listed::default()),
        delay: Mutex::default(),
    });
    (dir, Retire::new(list, host))
}

fn list(retire: &Fixture, chats: &[&str]) {
    *retire.source.inner.script.lock().unwrap() = [complete(
        chats
            .iter()
            .map(|chat| opened(AGENT, AGENT, HARNESS, chat))
            .collect(),
        true,
    )]
    .into();
}

fn state(retire: &Fixture, chat: &str) -> Option<String> {
    rows::decided(&retire.host.conn.lock().unwrap(), chat)
        .unwrap()
        .map(|(state, _)| state)
}

fn scheduled(retire: &Fixture) -> Option<Instant> {
    *retire.timer.lock().unwrap()
}

async fn take_wake(retire: &Arc<Fixture>) -> Instant {
    let before = retire.source.inner.reads();
    retire.wake.notified().await;
    let started = Instant::now();
    retire.step().await;
    assert_eq!(retire.source.inner.reads(), before + 1);
    started
}

async fn marker_round(retire: &Arc<Fixture>) {
    retire.marker_changed();
    take_wake(retire).await;
}

async fn assert_no_read_for(retire: &Arc<Fixture>, duration: Duration) {
    let before = retire.source.inner.reads();
    if tokio::time::timeout(duration, retire.wake.notified())
        .await
        .is_ok()
    {
        retire.step().await;
    }
    assert_eq!(
        retire.source.inner.reads(),
        before,
        "an extra list read ran"
    );
}

fn list_not_caught_up(retire: &Fixture) {
    *retire.source.inner.script.lock().unwrap() = [complete(Vec::new(), false)].into();
}

async fn replace_ladder_timer(retire: &Arc<Fixture>) -> (Instant, Instant) {
    let start = Instant::now();
    list_not_caught_up(retire);
    retire.check().await;
    let first_retry = start + LIST_RETRY[0];
    assert_eq!(scheduled(retire), Some(first_retry));
    assert_eq!(take_wake(retire).await, first_retry);
    let ladder_due = first_retry + LIST_RETRY[1];
    assert_eq!(scheduled(retire), Some(ladder_due));

    // At 100 s the marker round sights a chat. Its minute cadence (160 s)
    // replaces the ladder's longer backoff (180 s).
    tokio::time::advance(Duration::from_secs(40)).await;
    list(retire, &[GONE]);
    marker_round(retire).await;
    let cadence_due = Instant::now() + REPEAT_AFTER;
    assert_eq!(scheduled(retire), Some(cadence_due));
    assert!(cadence_due < ladder_due);
    (cadence_due, ladder_due)
}

#[tokio::test(start_paused = true)]
async fn a_superseded_ladder_timer_does_not_read_the_list() {
    let (_dir, retire) = fixture();
    let (cadence_due, ladder_due) = replace_ladder_timer(&retire).await;
    assert_eq!(take_wake(&retire).await, cadence_due);
    assert_eq!(state(&retire, GONE).as_deref(), Some("deleted"));
    assert_eq!(retire.source.inner.reads(), 4);
    assert_eq!(scheduled(&retire), None);
    assert_no_read_for(&retire, ladder_due - cadence_due + Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_not_caught_up_read_rearms_the_ladder_after_a_cadence_replaced_it() {
    let (_dir, retire) = fixture();
    let (cadence_due, ladder_due) = replace_ladder_timer(&retire).await;

    // The marker round reset the ladder. A not-caught-up read at the
    // cadence starts the ladder again, even if no other round is prompted.
    list_not_caught_up(&retire);
    assert_eq!(take_wake(&retire).await, cadence_due);
    let retry = cadence_due + LIST_RETRY[0];
    assert_eq!(scheduled(&retire), Some(retry));
    assert_no_read_for(&retire, ladder_due - cadence_due + Duration::from_secs(1)).await;
    assert!(Instant::now() < retry);

    list(&retire, &[]);
    assert_eq!(take_wake(&retire).await, retry);
    assert_eq!(retire.source.inner.reads(), 5);
    assert_eq!(scheduled(&retire), None);
}

#[tokio::test(start_paused = true)]
async fn a_sighting_aging_during_a_marker_read_does_not_add_a_wake() {
    let (_dir, retire) = fixture();
    list(&retire, &[GONE]);
    let first = Instant::now();
    retire.check().await;
    assert_eq!(scheduled(&retire), Some(first + REPEAT_AFTER));

    // The marker round reads from 50 to 70 seconds. The first timer fires
    // during the read, but the marker read started too early to decide GONE.
    tokio::time::advance(Duration::from_secs(50)).await;
    list(&retire, &[GONE, OTHER]);
    *retire.source.delay.lock().unwrap() = Duration::from_secs(20);
    marker_round(&retire).await;
    let end = first + Duration::from_secs(70);
    assert_eq!(Instant::now(), end);
    assert_eq!(state(&retire, GONE), None);
    assert_eq!(scheduled(&retire), Some(end + REPEAT_AFTER));

    // Only the already-fired timer can start a round now. The second chat
    // still waits a minute from the end of the read that first sighted it.
    *retire.source.delay.lock().unwrap() = Duration::ZERO;
    assert_eq!(take_wake(&retire).await, end);
    assert_eq!(state(&retire, GONE).as_deref(), Some("deleted"));
    assert_eq!(state(&retire, OTHER), None);
    assert_eq!(scheduled(&retire), Some(Instant::now() + REPEAT_AFTER));
    assert_eq!(take_wake(&retire).await, end + REPEAT_AFTER);
    assert_eq!(state(&retire, OTHER).as_deref(), Some("deleted"));
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(scheduled(&retire), None);
    assert_no_read_for(&retire, REPEAT_AFTER + Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn each_chat_is_decided_in_the_first_timer_round_old_enough_for_it() {
    let (_dir, retire) = fixture();
    list(&retire, &[GONE]);
    *retire.source.delay.lock().unwrap() = Duration::from_secs(5);
    retire.check().await;
    let first_end = Instant::now();
    tokio::time::advance(REPEAT_AFTER / 2 - Duration::from_secs(5)).await;
    list(&retire, &[GONE, OTHER]);
    marker_round(&retire).await;
    let second_end = Instant::now();
    assert_eq!(second_end - first_end, REPEAT_AFTER / 2);
    assert_eq!(scheduled(&retire), Some(first_end + REPEAT_AFTER));

    assert_eq!(take_wake(&retire).await, first_end + REPEAT_AFTER);
    assert_eq!(state(&retire, GONE).as_deref(), Some("deleted"));
    assert_eq!(state(&retire, OTHER), None);
    let after_round = Instant::now();
    assert_eq!(scheduled(&retire), Some(after_round + REPEAT_AFTER));
    let next = take_wake(&retire).await;
    assert_eq!(next, after_round + REPEAT_AFTER);
    let old_due = second_end + REPEAT_AFTER;
    assert!(next >= old_due);
    assert!(next - old_due <= REPEAT_AFTER);
    assert_eq!(state(&retire, OTHER).as_deref(), Some("deleted"));
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(scheduled(&retire), None);
}

async fn staggered_forgotten_chats(chats: usize, read: Duration) {
    let (dir, retire) = fixture();
    let names: Vec<_> = (0..chats).map(|id| format!("ses-bad-{id:02}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let sessions = rusqlite::Connection::open(dir.path().join("sessions.db")).unwrap();
    for chat in &names {
        // SQLite accepts the row, but the holder lookup can't decode its runner.
        sessions.execute(
            "INSERT INTO memory_contexts(runner, harness, session, context) VALUES (X'FE', ?1, ?2, '{}')",
            [HARNESS, chat],
        ).unwrap();
    }
    drop(sessions);
    let log = crate::test_log::capture();
    let first = Instant::now();
    // Introduce one chat per change-driven read before the first timer fires.
    // Only the following slow reads are initiated by timers.
    list(&retire, &names[..1]);
    retire.check().await;
    for count in 2..=chats {
        tokio::time::advance(Duration::from_secs(5)).await;
        list(&retire, &names[..count]);
        marker_round(&retire).await;
        assert_eq!(scheduled(&retire), Some(first + REPEAT_AFTER));
    }
    *retire.source.delay.lock().unwrap() = read;

    let mut starts = Vec::new();
    let mut due = first + REPEAT_AFTER;
    while due < first + 30 * REPEAT_AFTER {
        assert_eq!(
            scheduled(&retire),
            Some(due),
            "a waiting chat lost its cadence"
        );
        let started = take_wake(&retire).await;
        assert_eq!(started, due);
        assert_eq!(Instant::now() - started, read);
        starts.push(started);
        due = Instant::now() + REPEAT_AFTER;
    }
    assert_eq!(scheduled(&retire), Some(due));
    assert!(starts
        .windows(2)
        .all(|pair| pair[1] - pair[0] == REPEAT_AFTER + read));
    let lines = log.text();
    let failures = |chat: &str| {
        let name = format!("session={chat}");
        lines
            .lines()
            .filter(|line| {
                line.contains("the holders of a retired agent's chat could not be read")
                    && line.contains(&name)
            })
            .count()
    };
    let failures: Vec<_> = names.iter().map(|chat| failures(chat)).collect();
    assert!(failures.iter().all(|count| *count > 0));
    for chat in names {
        assert_eq!(state(&retire, chat), None);
        assert_eq!(retire.host.gate.retired(chat), None);
    }
    eprintln!(
        "cadence: {chats} chats, {read:?} read, {} list reads ({} timer-driven), \
         0 immediate timer rounds, {} first sightings, 1 timer read per 60 s at most, \
         holder failures per chat {failures:?}",
        retire.source.inner.reads(),
        starts.len(),
        log.count("Entorhinal lists a retired agent's chat"),
    );

    list(&retire, &[]);
    assert_eq!(take_wake(&retire).await, due);
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(scheduled(&retire), None);
}

#[tokio::test(start_paused = true)]
async fn one_forgotten_chat_keeps_the_cadence() {
    staggered_forgotten_chats(1, Duration::from_secs(20)).await;
}

#[tokio::test(start_paused = true)]
async fn three_staggered_forgotten_chats_keep_the_cadence() {
    staggered_forgotten_chats(3, Duration::from_secs(20)).await;
}

#[tokio::test(start_paused = true)]
async fn six_staggered_forgotten_chats_keep_the_cadence() {
    staggered_forgotten_chats(6, Duration::from_secs(20)).await;
}

#[tokio::test(start_paused = true)]
async fn twelve_staggered_forgotten_chats_keep_the_cadence() {
    staggered_forgotten_chats(12, Duration::from_secs(5)).await;
}
