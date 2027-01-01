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

fn context_writer(path: &Path) -> Connection {
    drop(crate::context_db::ContextDb::create_for_tests(path).unwrap());
    crate::sqlite_checkpoint::open_context(path, Default::default()).unwrap()
}

const INSERT_MEMORY: &str = "INSERT INTO memories
  (level, owner_id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
  VALUES ('global','self','architecture','architecture',?1,?1,1,1,1,1)";

#[tokio::test]
async fn here_reads_wal_commits_without_waiting_for_a_live_writer() {
    let folder = tempfile::tempdir().unwrap();
    let context = folder.path().join("mc.db");
    let sessions = folder.path().join("sessions.db");
    let a = context_writer(&context);
    drop(crate::store::Store::open(&sessions).unwrap());
    let b = Connection::open(&sessions).unwrap();
    a.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    for text in ["one", "two"] {
        a.execute(INSERT_MEMORY, [text]).unwrap();
    }
    a.execute_batch(
        "INSERT INTO notes (type,status,content,harness,project_path,created_at,updated_at)
       VALUES ('smart','active','Note','pi','project',1,1);
       BEGIN IMMEDIATE;",
    )
    .unwrap();
    a.execute(INSERT_MEMORY, ["not committed"]).unwrap();
    b.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         INSERT INTO sessions VALUES ('runner','pi','one','{}');
         BEGIN IMMEDIATE; INSERT INTO sessions VALUES ('runner','pi','not committed','{}');",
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
    let conn = context_writer(&live_db);
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    for text in ["one", "two"] {
        conn.execute(INSERT_MEMORY, [text]).unwrap();
    }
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

/// A restore that was cut off, or a person, can leave only the log. What it
/// holds can't be counted, and "0" would let the restore replace it unasked.
#[test]
fn here_names_a_lost_store_unreadable_while_its_log_holds_changes() {
    let folder = tempfile::tempdir().unwrap();
    let log = sidecar(&folder.path().join("mc.db"), "-wal");
    fs::write(&log, [0; 32]).unwrap();
    assert_eq!(cli_at(folder.path()), counts(0, 0, 0));
    fs::write(&log, [0; 33]).unwrap();
    assert_eq!(
        cli_at(folder.path()),
        [json!({"what":"unreadable"}), counts(0, 0, 0)[2].clone()]
    );
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn here_counts_the_healthy_store_when_the_other_is_damaged() {
    for damaged in ["mc.db", "sessions.db"] {
        let folder = tempfile::tempdir().unwrap();
        let context = folder.path().join("mc.db");
        let sessions = folder.path().join("sessions.db");
        let unreadable = json!({"what":"unreadable"});
        let expected = if damaged == "mc.db" {
            fs::write(&context, b"not SQLite").unwrap();
            drop(crate::store::Store::open(&sessions).unwrap());
            Connection::open(&sessions)
                .unwrap()
                .execute_batch("INSERT INTO sessions VALUES ('runner','pi','one','{}');")
                .unwrap();
            vec![unreadable, json!({"what":"chats","count":1})]
        } else {
            fs::write(&sessions, b"not SQLite").unwrap();
            context_writer(&context)
                .execute(INSERT_MEMORY, ["one"])
                .unwrap();
            vec![
                json!({"what":"memories","count":1}),
                json!({"what":"notes","count":0}),
                unreadable,
            ]
        };
        let paths = [&context, &sessions];
        let before = paths.map(|path| fs::read(path).unwrap());
        assert_eq!(cli_at(folder.path()), expected);
        assert_eq!(paths.map(|path| fs::read(path).unwrap()), before);
    }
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
