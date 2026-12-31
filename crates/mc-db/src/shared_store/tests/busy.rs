use std::{
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

use super::*;

fn paused_clock(store: &mut SqliteStore) -> Arc<AtomicUsize> {
    let ms = Arc::new(AtomicUsize::new(0));
    let clock = ms.clone();
    store.busy.elapsed = Some(Box::new(move || {
        Duration::from_millis(clock.load(Relaxed) as u64)
    }));
    ms
}

#[test]
fn a_busy_begin_waits_outside_the_shared_connection_then_commits_the_same_write() {
    let dir = TempDir::new().unwrap();
    let mut store = fresh(&database(&dir));
    let elapsed = paused_clock(&mut store);
    let db = store.db.clone();
    let (release, locked) = mpsc::channel();
    let (ready, entered) = mpsc::channel();
    let (unlocked, released) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let conn = Connection::open(db.path.as_path()).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            ready.send(()).unwrap();
            locked.recv().unwrap();
            // A wait that still holds the shared database connection would deadlock.
            db.with_connection(|conn| assert!(conn.is_autocommit()));
            conn.execute_batch("COMMIT").unwrap();
            unlocked.send(()).unwrap();
        });
        entered.recv().unwrap();
        let once = std::sync::Mutex::new(Some((release, released)));
        store = store.with_busy_pause(move |delay| {
            assert!((Duration::from_millis(5)..=Duration::from_millis(50)).contains(&delay));
            let ms = delay.as_millis() as usize;
            if elapsed.fetch_add(ms, Relaxed) + ms >= 200 {
                let (release, released) =
                    once.lock().unwrap().take().expect("released after 200ms");
                release.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            Ok(())
        });
        assert_eq!(store.commit_local(None, version("kept", 1), true), Ok(true));
        assert_eq!(store.pending(1).unwrap(), [version("kept", 1)]);
    });
}

#[test]
fn a_persistent_database_lock_ends_the_attempt_at_its_bound() {
    let dir = TempDir::new().unwrap();
    let mut store = fresh(&database(&dir));
    let conn = Connection::open(database(&dir)).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let elapsed = paused_clock(&mut store);
    let observed = elapsed.clone();
    store = store.with_busy_pause(move |delay| {
        observed.fetch_add(delay.as_millis() as usize, Relaxed);
        Ok(())
    });
    assert_eq!(
        store.commit_local(None, version("not-yet", 1), true),
        Err(Unavailable)
    );
    assert_eq!(elapsed.load(Relaxed), 5_000);
    assert!(store.pending(1).unwrap().is_empty());
}
