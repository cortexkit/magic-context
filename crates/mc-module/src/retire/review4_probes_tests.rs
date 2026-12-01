//! The fourth independent review's probes, each under the reviewer's name.
//!
//! Probes 1 to 4 tested code that no longer exists (the module following
//! merges, reading the fleet's list of gone agents, and drawing ownership
//! from its own rows). Each keeps its scenario and asserts what the
//! decision on Entorhinal's list does with it now. Probes 5 to 13 are the
//! reviewer's fixtures.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::context_db::ContextDb;

/// Probe 5: a second serving process that reaches `context.db` through a
/// symbolic link takes the same lock as the first, so it does not serve.
#[cfg(unix)]
#[tokio::test]
async fn review4_serving_lock_blocks_second_process_through_symlinked_context_db() {
    let real_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let real_db = real_dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&real_db).unwrap());
    let link_db = link_dir.path().join("context.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();

    // A real child process holds the serving lock on `real_db`.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serving_lock::tests::serving_lock_holder_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MC_SERVING_LOCK_TEST_DB", &real_db)
        .env("MC_SERVING_LOCK_TEST_HOLD_MS", "30000")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    while let Some(Ok(line)) = lines.next() {
        if line.contains("held ") {
            break;
        }
    }
    std::thread::spawn(move || for _ in lines {});

    let second = crate::serving_lock::acquire(&link_db, Duration::from_millis(600)).await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        second.is_err(),
        "a second process took the serving lock through a symlinked context.db"
    );
}

/// Probe 9: on a new machine the data folder does not exist yet; the lock
/// creates it instead of failing.
#[tokio::test]
async fn review4_serving_lock_acquires_on_a_fresh_uncreated_data_directory() {
    let xdg = tempfile::tempdir().unwrap();
    let fresh_context_path = xdg
        .path()
        .join("cortexkit")
        .join("magic-context")
        .join("context.db");
    let acquired = crate::serving_lock::acquire(&fresh_context_path, Duration::ZERO).await;
    assert!(
        acquired.is_ok(),
        "the serving lock failed on a data folder that does not exist yet: {acquired:?}"
    );
}
