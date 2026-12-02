//! The serving lock between real processes: a second serving process on the
//! same stores is refused, and a process that starts while the old one is
//! still ending serves once it is gone.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LOCK_ENV: &str = "MC_SERVING_LOCK_TEST_DB";
const HOLD_ENV: &str = "MC_SERVING_LOCK_TEST_HOLD_MS";

/// Run in a child process by the tests below: take the serving lock, say
/// so, hold it for the time asked, and exit.
#[tokio::test]
#[ignore = "child process of the serving lock tests"]
async fn serving_lock_holder_child() {
    let Some(db) = std::env::var_os(LOCK_ENV) else {
        return;
    };
    let hold: u64 = std::env::var(HOLD_ENV).unwrap().parse().unwrap();
    let _lock = super::acquire(std::path::Path::new(&db), Duration::ZERO)
        .await
        .unwrap();
    println!("held {}", std::process::id());
    std::thread::sleep(Duration::from_millis(hold));
}

/// Start a child process that holds the serving lock of `db` for `hold`,
/// and wait until it holds it. Returns the child and its pid.
fn holder(db: &std::path::Path, hold: Duration) -> (Child, String) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serving_lock::tests::serving_lock_holder_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_ENV, db)
        .env(HOLD_ENV, hold.as_millis().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut seen = Vec::new();
    let pid = loop {
        let Some(line) = lines.next() else {
            let mut stderr = String::new();
            std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
            panic!("the child ended before holding the lock: {seen:?} {stderr}");
        };
        let line = line.unwrap();
        seen.push(line.clone());
        // The test harness may print its own text before ours on the line.
        if let Some((_, pid)) = line.split_once("held ") {
            break pid.trim().to_owned();
        }
    };
    // Keep reading in the background so the child never blocks on output.
    std::thread::spawn(move || for _ in lines {});
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || std::io::copy(&mut { stderr }, &mut std::io::sink()));
    (child, pid)
}

/// A second serving process on the same store pair does not serve: past
/// its wait it is refused with an error that names the lock and the pid
/// of the process that serves.
#[tokio::test]
async fn a_second_serving_process_on_the_same_stores_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let (mut child, pid) = holder(&db, Duration::from_secs(30));
    let error = super::acquire(&db, Duration::from_millis(600))
        .await
        .unwrap_err();
    child.kill().unwrap();
    child.wait().unwrap();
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
/// serves once it has exited, well inside the bound.
#[tokio::test]
async fn a_new_process_serves_once_the_old_one_exits_within_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    let (mut child, _) = holder(&db, Duration::from_millis(1500));
    let started = Instant::now();
    let lock = super::acquire(&db, super::WAIT_BOUND).await;
    let waited = started.elapsed();
    child.wait().unwrap();
    assert!(lock.is_ok(), "{lock:?}");
    assert!(waited >= Duration::from_millis(500), "{waited:?}");
    assert!(waited < super::WAIT_BOUND, "{waited:?}");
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
    let (mut child, _) = holder(&db, Duration::from_secs(30));
    child.kill().unwrap();
    child.wait().unwrap();
    let lock = super::acquire(&db, Duration::from_secs(5)).await;
    assert!(lock.is_ok(), "{lock:?}");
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
