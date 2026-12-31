use std::{sync::Arc, time::Duration};

use mc_share::Activity;
use tokio::{
    sync::{watch, Notify},
    time::{advance, Instant},
};

use super::{
    schedule::{Backoff, Wait, HOUR, LOCAL_DELAY, MAX_DB_PAUSE},
    wakes::{Marker, Wake, Wakes},
};
use crate::replica::live::Refusal;

mod loop_test;

pub(super) fn project_version() -> mc_share::Version {
    mc_share::Version::new(
        "project-row".into(),
        mc_share::Rank::default(),
        mc_share::Content::Body {
            fields: serde_json::from_value(serde_json::json!({
                "row_kind": "memory", "level": "project", "owner_id": "home", "content": "text"
            }))
            .unwrap(),
        },
    )
    .unwrap()
}

#[test]
fn stop_interrupts_the_pause_for_an_externally_locked_database() {
    use mc_share::store::{Store, Unavailable, Update};
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = Arc::new(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let locker = rusqlite::Connection::open(&path).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let checkpoint = Arc::new(super::checkpoint::Checkpoint::default());
    let (at_pause, waiting) = mpsc::sync_channel(1);
    let (end, stopped) = mpsc::sync_channel(1);
    let pause = checkpoint.clone();
    let worker = std::thread::Builder::new()
        .name("test-busy-stop".into())
        .spawn(move || {
            crate::thread_protection::protect_or_abort("sharing busy-stop test writer");
            let mut store =
                mc_db::shared_store::SqliteStore::new(db).with_busy_pause(move |delay| {
                    let _ = at_pause.try_send(());
                    pause.pause(delay)
                });
            end.send(store.apply(Update::State(Default::default())))
                .unwrap();
        })
        .unwrap();
    waiting.recv_timeout(seconds(5)).unwrap();
    checkpoint.stop();
    // Without the stop, the write goes on trying for five seconds.
    assert_eq!(stopped.recv_timeout(seconds(3)).unwrap(), Err(Unavailable));
    worker.join().unwrap();
}

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}
fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn engine_activities_choose_only_their_own_deadlines() {
    let mut backoff = Backoff::default();
    assert_eq!(
        backoff.next(Activity::Progress, 1000, millis(36)),
        Wait::Continue(millis(36))
    );
    assert_eq!(
        backoff.next(Activity::Progress, 1000, millis(72)),
        Wait::Continue(MAX_DB_PAUSE)
    );
    assert_eq!(
        backoff.next(Activity::Idle, 1000, millis(0)),
        Wait::Ready(HOUR)
    );
    assert_eq!(
        backoff.next(Activity::WaitUntil(1500), 1000, millis(0)),
        Wait::Ready(millis(500))
    );
    assert_eq!(
        backoff.next(Activity::WaitUntil(900), 1000, millis(0)),
        Wait::Ready(millis(0))
    );
    for delay in [2, 4, 8, 16, 32, 60, 60] {
        assert_eq!(
            backoff.next(Activity::Retry, 1000, millis(0)),
            Wait::Held(seconds(delay))
        );
    }
    assert_eq!(
        backoff.next(Activity::Blocked, 1000, millis(0)),
        Wait::Held(seconds(600))
    );
    assert_eq!(
        backoff.next(Activity::Retry, 1000, millis(0)),
        Wait::Held(seconds(2))
    );
}

#[test]
fn jitter_only_extends_refusal_delays_by_up_to_half() {
    let mut backoff = Backoff::default();
    let failed = Refusal::Failed(String::new());
    for base in [5, 10, 20, 40, 80, 160, 300, 300] {
        let max_jitter_ms = base * 500;
        let random = u128::from(max_jitter_ms);
        assert_eq!(
            backoff.refused(&failed, random),
            seconds(base) + millis(max_jitter_ms)
        );
    }
    backoff.connected();
    assert_eq!(backoff.refused(&failed, 0), seconds(5));
    for reason in [Refusal::NotGranted, Refusal::NoBox(String::new())] {
        let base = if reason == Refusal::NotGranted {
            300
        } else {
            10
        };
        for value in [0, 1, 5678, u128::MAX] {
            let observed = backoff.refused(&reason, value);
            assert!((seconds(base)..=millis(base * 1500)).contains(&observed));
        }
    }
}

fn wakes(stop: watch::Receiver<bool>, login: Option<watch::Receiver<u64>>) -> Wakes {
    Wakes {
        stop,
        login,
        registry: Marker::new(),
        key: Marker::new(),
        local: Arc::new(Notify::new()),
        local_due: None,
    }
}

#[tokio::test(start_paused = true)]
async fn a_local_edit_waits_from_the_first_change_even_across_an_arrival() {
    let (_stop, stopped) = watch::channel(false);
    let (arrive, arrivals) = watch::channel(0);
    let mut arrivals = Some(arrivals);
    let mut wakes = wakes(stopped, None);
    let local = wakes.local.clone();
    let now = Instant::now();
    let due = now + HOUR;
    let work = async {
        assert_eq!(
            wakes.wait(due, &mut arrivals, true, true).await,
            Wake::Arrival
        );
        assert_eq!(Instant::now() - now, millis(400));
        assert_eq!(
            wakes.wait(due, &mut arrivals, true, true).await,
            Wake::Local
        );
        assert_eq!(Instant::now() - now, LOCAL_DELAY);
    };
    let events = async {
        local.notify_one();
        tokio::time::sleep(millis(400)).await;
        arrive.send_replace(1);
        local.notify_one();
        tokio::time::sleep(millis(400)).await;
        local.notify_one();
    };
    tokio::join!(work, events);
}

#[tokio::test(start_paused = true)]
async fn local_writes_never_shorten_backoff_but_external_changes_interrupt_a_hold() {
    let (_stop, stopped) = watch::channel(false);
    let (login, changes) = watch::channel(0);
    let mut wakes = wakes(stopped, Some(changes));
    let now = Instant::now();
    wakes.local.notify_one();
    assert_eq!(
        wakes.wait(now + seconds(2), &mut None, false, true).await,
        Wake::Timer
    );
    assert_eq!(now.elapsed(), seconds(2));
    for (signal, cause) in [
        (wakes.registry.clone(), Wake::Registry),
        (wakes.key.clone(), Wake::Key),
    ] {
        signal.notify_one();
        assert_eq!(
            wakes
                .wait(Instant::now() + seconds(600), &mut None, false, true)
                .await,
            cause
        );
    }
    login.send_replace(1);
    assert_eq!(
        wakes
            .wait(Instant::now() + seconds(300), &mut None, false, true)
            .await,
        Wake::Login
    );
    assert_eq!(now.elapsed(), seconds(2));
}

#[tokio::test(start_paused = true)]
async fn every_kind_of_wait_gives_shutdown_priority() {
    for (delay, local) in [
        (HOUR, true),
        (seconds(600), false),
        (seconds(300), false),
        (seconds(2), false),
        (millis(50), true),
    ] {
        let (stop, stopped) = watch::channel(false);
        let mut wakes = wakes(stopped, None);
        let notify = wakes.local.clone();
        let started = Instant::now();
        let mut no_arrivals = None;
        let (wake, ()) = tokio::join!(
            wakes.wait(started + delay, &mut no_arrivals, local, true),
            async {
                advance(millis(1)).await;
                notify.notify_one();
                stop.send_replace(true);
            }
        );
        assert_eq!(wake, Wake::Stop);
        assert_eq!(started.elapsed(), millis(1));
    }
}

#[tokio::test(start_paused = true)]
async fn sqlite_checkpoint_leaves_each_control_wake_for_the_runner() {
    for cause in [Wake::Key, Wake::Registry, Wake::Login, Wake::Stop] {
        let (stop, stopped) = watch::channel(false);
        let (login, changes) = watch::channel(0);
        let mut wakes = wakes(stopped, Some(changes));
        let checkpoint = super::checkpoint::Checkpoint::default();
        checkpoint.controls(Some(wakes.checkpoint_controls()));
        assert!(checkpoint.after_write(Duration::ZERO).is_ok());
        match cause {
            Wake::Key => wakes.key.notify_one(),
            Wake::Registry => wakes.registry.notify_one(),
            Wake::Login => {
                login.send_replace(1);
            }
            Wake::Stop => {
                stop.send_replace(true);
            }
            _ => unreachable!(),
        }
        assert!(checkpoint.after_write(MAX_DB_PAUSE).is_err());
        assert_eq!(
            checkpoint.waited(),
            Duration::ZERO,
            "a pending control wake must skip the writer pause"
        );
        assert_eq!(
            wakes
                .wait(Instant::now() + HOUR, &mut None, false, true)
                .await,
            cause
        );
    }
}

#[test]
fn the_checkpoint_gives_chat_writers_a_turn_after_a_nontrivial_write() {
    let checkpoint = super::checkpoint::Checkpoint::default();
    checkpoint.after_write(Duration::from_micros(999)).unwrap();
    assert_eq!(checkpoint.waited(), Duration::ZERO);
    checkpoint.after_write(millis(1)).unwrap();
    assert!(checkpoint.waited() >= millis(1));
}
