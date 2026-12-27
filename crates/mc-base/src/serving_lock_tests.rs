//! The serving lock's lifetime and contention between real processes.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;

const LOCK_ENV: &str = "MC_SERVING_LOCK_TEST_DB";
const READY_ENV: &str = "MC_SERVING_LOCK_TEST_READY_ADDR";

/// A separate process acquires the OS lock, signals readiness over the
/// test socket, and holds the lock until its parent releases it or dies.
#[tokio::test]
#[ignore = "child process of the serving lock tests"]
async fn serving_lock_holder_child() {
    hold_in_child().await;
}

/// A test in another crate can run its own lock holder using its own executable.
pub async fn hold_in_child() -> bool {
    let Some(db) = std::env::var_os(LOCK_ENV) else {
        return false;
    };
    let _lock = super::acquire(std::path::Path::new(&db), Duration::ZERO)
        .await
        .unwrap();
    let mut parent = TcpStream::connect(std::env::var(READY_ENV).unwrap()).unwrap();
    parent.write_all(&[1]).unwrap();
    let _ = parent.read_exact(&mut [0]);
    true
}

pub struct Holder(Child);

impl Holder {
    pub fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start a real lock holder and wait for its acquisition. Keep the returned
/// connection open until the contender has tried the lock.
pub async fn start_holder(db: &std::path::Path, child_test: Option<&str>) -> (Holder, TcpStream) {
    let ready = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    if child_test.is_none() {
        command.arg("--ignored");
    }
    let child = command
        .args([
            "--exact",
            child_test.unwrap_or("serving_lock::tests::serving_lock_holder_child"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_ENV, db)
        .env(READY_ENV, ready.local_addr().unwrap().to_string())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let child = Holder(child);
    let connection = tokio::time::timeout(Duration::from_secs(60), async {
        let (mut connection, _) = ready.accept().await.unwrap();
        assert_eq!(connection.read_u8().await.unwrap(), 1);
        connection.into_std().unwrap()
    })
    .await
    .expect("the child must acquire the serving lock and signal readiness");
    (child, connection)
}

/// A second serving process on the same store pair does not serve: past
/// its wait it is refused with an error that names the lock and the pid
/// of the process that serves.
#[tokio::test]
async fn a_second_serving_process_on_the_same_stores_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let (child, _connection) = start_holder(&db, None).await;
    let pid = child.pid();
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let bound = super::RETRY * 3;
    let acquisition = super::acquire(&db, bound);
    tokio::pin!(acquisition);
    assert!(futures_util::poll!(&mut acquisition).is_pending());
    let error = tokio::time::timeout(bound + super::RETRY * 2, acquisition)
        .await
        .expect("contender must refuse a lock that remains held at the acquisition deadline")
        .unwrap_err();
    assert!(
        started.elapsed() >= bound,
        "contender refused before its deadline"
    );
    assert!(error.starts_with("serving_lock_held:"), "{error}");
    assert!(
        error.contains(&super::path(&db).unwrap().display().to_string()),
        "{error}"
    );
    assert!(error.contains("held by another ck-mc process"), "{error}");
    // Windows locks the file's bytes against every other reader while it is
    // held, so only elsewhere can the refusal name the holder's pid.
    if cfg!(not(windows)) {
        assert!(error.contains(&format!("(pid {pid})")), "{error}");
    }
}

/// A process started while the old one is still ending waits for it and
/// serves once it has exited, before the acquisition bound.
#[tokio::test]
async fn a_new_process_serves_once_the_old_one_exits_within_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let (mut child, connection) = start_holder(&db, None).await;
    tokio::time::pause();
    let acquisition = super::acquire(&db, super::WAIT_BOUND);
    tokio::pin!(acquisition);
    assert!(futures_util::poll!(&mut acquisition).is_pending());
    // EOF lets the child exit. Wait for the OS to release its lock before
    // the contender's timer can run again.
    drop(connection);
    assert!(child.0.wait().unwrap().success());
    let lock = tokio::time::timeout(super::WAIT_BOUND, acquisition)
        .await
        .expect("contender must retry and take the lock after the old holder exits");
    assert!(lock.is_ok(), "{lock:?}");
    // The new holder records its own pid. Windows locks the file's bytes
    // against every other reader, this test's own second handle included,
    // so the pid is read back only elsewhere.
    if cfg!(not(windows)) {
        let written = std::fs::read_to_string(super::path(&db).unwrap()).unwrap();
        assert_eq!(written, std::process::id().to_string());
    }
}

/// A process that dies without releasing the lock (killed) leaves none
/// behind: the operating system releases it.
#[tokio::test]
async fn a_killed_holder_leaves_no_stale_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let (mut child, _connection) = start_holder(&db, None).await;
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    let lock = super::acquire(&db, Duration::ZERO).await;
    assert!(lock.is_ok(), "{lock:?}");
}

#[cfg(unix)]
#[test]
fn dropping_the_guard_unlocks_even_with_an_inherited_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let lock = super::try_acquire(&db).unwrap();
    // Keep a duplicate of the locked descriptor open, as a child would
    // between fork and exec, without depending on that timing.
    let inherited = lock.file.try_clone().unwrap();
    let error = super::try_acquire(&db).unwrap_err();
    assert!(error.starts_with("serving_lock_held:"), "{error}");

    drop(lock);
    let next = super::try_acquire(&db).expect("the guard must unlock before its drop returns");
    drop(inherited);
    drop(next);
}

/// A lock taken on a file that was replaced at its path after it was
/// opened guards nothing: the check that follows a lock sees it.
#[cfg(unix)]
#[test]
fn a_lock_file_replaced_after_it_was_opened_is_not_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db.serving.lock");
    let file = super::open(&path).unwrap();
    assert!(super::same_file(&file, &path));
    std::fs::remove_file(&path).unwrap();
    drop(super::open(&path).unwrap());
    assert!(!super::same_file(&file, &path));
}
