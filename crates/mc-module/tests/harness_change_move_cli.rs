use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use mc_module::{context_db, store};
use rusqlite::Connection;
use serde_json::Value;

const LIST: &str = include_str!("../testdata/harness-change-move/refuse.json");

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    context_db::ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    store::Store::open(&dir.path().join("sessions.db")).unwrap();
    context_db::open_connection(&dir.path().join("mc.db"), Default::default()).unwrap().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
         VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);",
    ).unwrap();
    dir
}

fn invoke(dir: &Path, list: &str) -> std::process::Output {
    invoke_with_flags(dir, list, &[])
}

fn invoke_with_flags(dir: &Path, list: &str, flags: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-mc"));
    let mut child = command
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("MAGIC_CONTEXT_DB", dir.join("mc.db"))
        .env("MAGIC_CONTEXT_SESSIONS_STORE", dir.join("sessions.db"))
        .arg("move-in")
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(list.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn refuse(dir: &Path, list: &str) -> String {
    let output = invoke(dir, list);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn completed_name_change_repeats_identical_stdout_and_leaves_files_untouched() {
    let dir = fixture();
    let list = include_str!("../testdata/harness-change-move/forward.json");
    let first = invoke(dir.path(), list);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let equivalent = fixture();
    let json = invoke_with_flags(equivalent.path(), list, &["--json"]);
    assert!(json.status.success(), "{json:?}");
    assert_eq!(json.stdout, first.stdout);
    assert_eq!(json.stderr, first.stderr);
    let before = images(dir.path());
    let second = invoke(dir.path(), list);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(first.stdout, second.stdout);
    unchanged(dir.path(), &before);
}

#[test]
fn guarded_command_reports_committed_incomplete_move_in_json() {
    let dir = fixture();
    let list = include_str!("../testdata/harness-change-move/forward.json");
    let conn = Connection::open(dir.path().join("sessions.db")).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let reply = invoke(dir.path(), list);
    assert!(!reply.status.success());
    assert!(reply.stdout.is_empty());
    assert_eq!(
        String::from_utf8(reply.stderr).unwrap(),
        include_str!("../testdata/harness-change-move-samples-v1/move-incomplete.json")
    );
    conn.execute_batch("ROLLBACK").unwrap();
    assert!(invoke(dir.path(), list).status.success());
}

fn images(dir: &Path) -> Vec<Option<Vec<u8>>> {
    [
        "mc.db",
        "sessions.db",
        "mc.db-wal",
        "sessions.db-wal",
        "mc.db-shm",
        "sessions.db-shm",
    ]
    .into_iter()
    .map(|name| match std::fs::read(dir.join(name)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("{name}: {error}"),
    })
    .collect()
}

fn unchanged(dir: &Path, before: &[Option<Vec<u8>>]) {
    for (i, (actual, old)) in images(dir).iter().zip(before).enumerate() {
        assert!(actual == old, "move-in refusal changed store artifact {i}");
    }
}

#[test]
fn malformed_move_creates_no_files_and_leaves_the_context_store_unchanged() {
    let stores = tempfile::tempdir().unwrap();
    context_db::ContextDb::create_for_tests(&stores.path().join("mc.db")).unwrap();
    let files = || -> std::collections::BTreeMap<_, _> {
        std::fs::read_dir(stores.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let bytes = entry
                    .file_type()
                    .unwrap()
                    .is_file()
                    .then(|| std::fs::read(entry.path()).unwrap());
                (entry.file_name(), bytes)
            })
            .collect()
    };
    let before = files();
    assert_eq!(before.len(), 1);
    assert!(before.contains_key(std::ffi::OsStr::new("mc.db")));
    let refused = invoke(stores.path(), "{\"session\":");
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("EOF while parsing"));
    let after = files();
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    assert!(after == before, "the malformed request changed mc.db");
}

#[test]
fn host_import_is_refused_by_the_serving_lock_without_store_or_wal_writes() {
    let dir = fixture();
    let mut list: Value = serde_json::from_str(LIST).unwrap();
    list["session"]["harness"] = "opencode2".into();
    list["session"]["session"] = "oc-synthetic".into();
    list["source_runner_entries"] = false.into();
    let members = list.as_object_mut().unwrap();
    members.remove("source_session");
    members.remove("messages");
    list["newest"]["mid"] = "oc-6".into();
    list["newest"]["ordinal"] = 6.into();
    list["before_newest"] = "oc-5".into();
    let lines = list.to_string();
    let active = ["mc.db", "sessions.db"].map(|name| {
        let path = dir.path().join(name);
        let conn = if name == "mc.db" {
            context_db::open_connection(&path, Default::default()).unwrap()
        } else {
            Connection::open(&path).unwrap()
        };
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        conn
    });
    let serving = mc_module::serving_lock::try_acquire(&dir.path().join("mc.db")).unwrap();
    let before = images(dir.path());
    assert!(before[2].is_some() && before[3].is_some());
    let error = refuse(dir.path(), &lines);
    assert!(
        error.contains("stop the ck-mc that serves these stores first"),
        "{error}"
    );
    unchanged(dir.path(), &before);

    drop(serving);
    drop(active);
    let allowed = invoke(dir.path(), &lines);
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );
}

#[test]
fn runner_only_command_refuses_before_creating_a_missing_sessions_store() {
    let dir = fixture();
    std::fs::remove_file(dir.path().join("sessions.db")).unwrap();
    let mut list: Value =
        serde_json::from_str(include_str!("../testdata/harness-change-move/forward.json")).unwrap();
    list["session"]["harness"] = "opencode2".into();
    list["session"]["session"] = "oc-synthetic".into();
    let before = images(dir.path());
    let refused = refuse(dir.path(), &list.to_string());
    assert!(
        refused.contains("must change the harness or the session name"),
        "{refused}"
    );
    assert!(refused.contains("rekey-runner"), "{refused}");
    unchanged(dir.path(), &before);
}

#[test]
fn translated_move_command_refuses_old_and_new_schemas_without_startup_writes() {
    for newer in [false, true] {
        let dir = fixture();
        let required = store::SCHEMA_VERSION;
        let found = if newer { required + 1 } else { required - 1 };
        Connection::open(dir.path().join("sessions.db"))
            .unwrap()
            .pragma_update(None, "user_version", found)
            .unwrap();
        let before = images(dir.path());
        let refused = refuse(dir.path(), LIST);
        assert!(
            refused.contains("sessions.db") && refused.contains(&format!("schema version {found}")),
            "{refused}"
        );
        assert!(refused.contains(&required.to_string()), "{refused}");
        let code = if newer {
            "store_too_new:"
        } else {
            "move_store_version_mismatch:"
        };
        assert!(refused.contains(code), "{refused}");
        assert_eq!(
            refused.contains("start the module once on this build"),
            !newer,
            "{refused}"
        );
        unchanged(dir.path(), &before);

        let dir = fixture();
        let required = context_db::SCHEMA_VERSION;
        let found = if newer { required + 1 } else { required - 1 };
        let conn =
            context_db::open_connection(&dir.path().join("mc.db"), Default::default()).unwrap();
        conn.execute(
            "UPDATE schema_migrations SET version=?1 WHERE version=?2",
            [found, required],
        )
        .unwrap_or_else(|_| {
            conn.execute("DELETE FROM schema_migrations WHERE version=?1", [required])
                .unwrap()
        });
        drop(conn);
        let before = images(dir.path());
        let refused = refuse(dir.path(), LIST);
        assert!(
            refused.contains("mc.db") && refused.contains(&format!("schema version {found}")),
            "{refused}"
        );
        assert!(refused.contains(&required.to_string()), "{refused}");
        assert_eq!(
            refused.contains("start the module once on this build"),
            !newer,
            "{refused}"
        );
        unchanged(dir.path(), &before);
    }
}

#[test]
fn translated_move_command_refusals_do_not_touch_store_files() {
    let dir = fixture();
    let before = images(dir.path());
    assert!(refuse(dir.path(), LIST).contains("ordinal_mismatch:"));
    unchanged(dir.path(), &before);
}

#[test]
fn translated_move_command_respects_the_agent_data_hold_without_startup_writes() {
    let dir = fixture();
    let journal = dir.path().join("agent-data");
    std::fs::create_dir(&journal).unwrap();
    std::fs::write(journal.join("journal.json"), "not a readable journal").unwrap();
    let before = images(dir.path());
    let refused = refuse(dir.path(), LIST);
    assert!(refused.contains("session_moving:"), "{refused}");
    unchanged(dir.path(), &before);
}

#[test]
fn name_change_cli_and_inspect_report_the_retire_before_the_journals_destination() {
    use mc_module::agent_data::journal::{self, Journal, Released, SessionEntry};

    let dir = fixture();
    let path = dir.path().join("mc.db");
    Journal::load(journal::path(&path))
        .change(|contents| {
            contents.sessions.push(SessionEntry {
                runner: "runner".into(),
                harness: "opencode2".into(),
                session: "oc-synthetic".into(),
                moving: None,
                baseline: None,
                released: Some(Released {
                    cut: "test-cut".into(),
                    holder: "remote-holder".into(),
                    holder_box: None,
                    archive: None,
                }),
            });
        })
        .unwrap();
    let list = include_str!("../testdata/harness-change-move/forward.json");
    let inspect = || {
        mc_module::move_in::inspect_runner_list(
            &context_db::ContextDb::open_for_move(&path).unwrap(),
            &store::Store::open_for_move(&dir.path().join("sessions.db")).unwrap(),
            &serde_json::from_str(list).unwrap(),
        )
        .unwrap()
        .details
    };
    assert!(refuse(dir.path(), list).contains("session_moved:"));
    assert!(inspect()
        .iter()
        .any(|error| error.starts_with("session_moved:")));
    context_db::open_connection(&path, Default::default()).unwrap().execute(
        "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES ('oc-synthetic', 'agent-test', 'deleted', 1)", [],
    ).unwrap();

    let before = images(dir.path());
    let answer = refuse(dir.path(), list);
    assert!(answer.contains("session_retired:"), "{answer}");
    assert!(!answer.contains("session_moved:"), "{answer}");
    let reports = inspect();
    assert!(
        reports
            .iter()
            .any(|error| error.starts_with("session_retired:")),
        "{reports:?}"
    );
    assert!(
        reports
            .iter()
            .all(|error| !error.starts_with("session_moved:")),
        "{reports:?}"
    );
    unchanged(dir.path(), &before);
}

#[test]
fn name_change_without_source_ids_still_uses_no_write_opens() {
    let dir = fixture();
    let before = images(dir.path());
    let mut list: Value = serde_json::from_str(LIST).unwrap();
    for row in list["messages"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("source_mid");
    }
    assert!(refuse(dir.path(), &list.to_string()).contains("ordinal_mismatch:"));
    unchanged(dir.path(), &before);
}

#[test]
fn runner_only_command_refuses_before_writing_an_existing_sessions_store() {
    let dir = fixture();
    let before = images(dir.path());
    let mut list: Value = serde_json::from_str(LIST).unwrap();
    list["session"]["harness"] = "opencode2".into();
    list["session"]["session"] = "oc-synthetic".into();
    list["messages"] = serde_json::json!((1..=6)
        .map(|i| serde_json::json!({"entry":i,"source_entry":i,"mid":format!("oc-{i}")}))
        .collect::<Vec<_>>());
    list["newest"]["mid"] = "oc-6".into();
    let refused = refuse(dir.path(), &list.to_string());
    assert!(refused.contains("invalid_request:"), "{refused}");
    assert!(refused.contains("rekey-runner"), "{refused}");
    unchanged(dir.path(), &before);
}
