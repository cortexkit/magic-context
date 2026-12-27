use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use rusqlite::Connection;
use serde_json::{json, Value};

use super::here::{rows, write_cli};
use super::read_only::sidecar;

fn cli_at(folder: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let args = ["--here", "--run", "rr_test", "--json"].map(OsString::from);
    assert_eq!(
        write_cli(&args, &mut out, &mut err, || {
            rows(Ok(&folder.join("mc.db")), Ok(&folder.join("sessions.db")))
        })
        .unwrap(),
        ExitCode::SUCCESS
    );
    assert!(err.is_empty());
    assert_eq!(out.iter().filter(|byte| **byte == b'\n').count(), 1);
    let answer: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(answer["result"], "nothing");
    assert_eq!(answer["code"], "nothing");
    answer["here_now"].as_array().unwrap().clone()
}

fn counts(memories: u64, notes: u64, chats: u64) -> [Value; 3] {
    [
        json!({"what":"memories","count":memories}),
        json!({"what":"notes","count":notes}),
        json!({"what":"chats","count":chats}),
    ]
}

#[tokio::test]
async fn here_reads_wal_commits_without_waiting_for_a_live_writer() {
    let folder = tempfile::tempdir().unwrap();
    let context = folder.path().join("mc.db");
    let sessions = folder.path().join("sessions.db");
    let a = Connection::open(&context).unwrap();
    let b = Connection::open(&sessions).unwrap();
    a.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE memories (id); CREATE TABLE notes (id);
         INSERT INTO memories VALUES ('one'), ('two');
         INSERT INTO notes VALUES ('one');
         BEGIN IMMEDIATE; INSERT INTO memories VALUES ('not committed');",
    )
    .unwrap();
    b.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE sessions (id); INSERT INTO sessions VALUES ('one');
         BEGIN IMMEDIATE; INSERT INTO sessions VALUES ('not committed');",
    )
    .unwrap();
    let before = [fs::read(&context).unwrap(), fs::read(&sessions).unwrap()];
    assert_eq!(cli_at(folder.path()), counts(2, 1, 1));
    let response = super::here::query(
        Some((context.clone(), sessions.clone())),
        br#"{"method":"restore.here","params":{}}"#,
    )
    .await
    .unwrap();
    let response: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(response, json!({"here_now": counts(2, 1, 1)}));
    assert_eq!(
        [fs::read(&context).unwrap(), fs::read(&sessions).unwrap()],
        before
    );
    assert_eq!(
        a.query_row("SELECT count(*) FROM memories", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(
        b.query_row("SELECT count(*) FROM sessions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    a.execute_batch("ROLLBACK").unwrap();
    b.execute_batch("ROLLBACK").unwrap();
    drop((a, b));
    let before = [fs::read(&context).unwrap(), fs::read(&sessions).unwrap()];
    assert_eq!(cli_at(folder.path()), counts(2, 1, 1));
    assert_eq!(
        [fs::read(&context).unwrap(), fs::read(&sessions).unwrap()],
        before
    );
    for path in [&context, &sessions] {
        assert!(!sidecar(path, "-wal").exists());
        assert!(!sidecar(path, "-shm").exists());
    }
}

#[test]
fn here_counts_committed_rows_in_a_stopped_stores_wal_without_changing_the_database() {
    let live = tempfile::tempdir().unwrap();
    let live_db = live.path().join("mc.db");
    let conn = Connection::open(&live_db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE memories (id); CREATE TABLE notes (id);
         INSERT INTO memories VALUES (1), (2);",
    )
    .unwrap();
    let stopped = tempfile::tempdir().unwrap();
    let stopped_db = stopped.path().join("mc.db");
    fs::copy(&live_db, &stopped_db).unwrap();
    fs::copy(sidecar(&live_db, "-wal"), sidecar(&stopped_db, "-wal")).unwrap();
    let before = fs::read(&stopped_db).unwrap();
    let wal = fs::read(sidecar(&stopped_db, "-wal")).unwrap();
    assert_eq!(cli_at(stopped.path()), counts(2, 0, 0));
    assert_eq!(fs::read(&stopped_db).unwrap(), before);
    assert_eq!(fs::read(sidecar(&stopped_db, "-wal")).unwrap(), wal);
}

#[test]
fn here_counts_an_empty_folder_and_names_an_unreadable_store_without_ids() {
    let folder = tempfile::tempdir().unwrap();
    assert_eq!(cli_at(folder.path()), counts(0, 0, 0));
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    let context = folder.path().join("mc.db");
    fs::write(&context, b"not SQLite").unwrap();
    assert_eq!(
        cli_at(folder.path()),
        [json!({"what":"unreadable"}), counts(0, 0, 0)[2].clone()]
    );
    assert_eq!(fs::read(&context).unwrap(), b"not SQLite");
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);

    fs::rename(&context, folder.path().join("sessions.db")).unwrap();
    let [memories, notes, _] = counts(0, 0, 0);
    assert_eq!(
        cli_at(folder.path()),
        [memories, notes, json!({"what":"unreadable"})]
    );
}

#[test]
fn command_refuses_placement_undo_and_invalid_run_flags_on_stderr_only() {
    for args in [
        vec!["folder"],
        vec!["--undo", "folder"],
        vec!["--here", "--run"],
    ] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            write_cli(&args, &mut out, &mut err, || panic!(
                "a wrong call read the stores"
            ))
            .unwrap(),
            ExitCode::from(2)
        );
        assert!(out.is_empty());
        assert!(String::from_utf8(err).unwrap().starts_with("restore: "));
    }
}
