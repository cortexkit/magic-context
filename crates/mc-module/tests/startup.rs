//! Production startup uses only the disposable homes provided by these tests.

use std::path::Path;
use std::process::{Command, Output};

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ck-mc"));
    for name in [
        "MAGIC_CONTEXT_DB",
        "MAGIC_CONTEXT_SESSIONS_STORE",
        "MAGIC_CONTEXT_TEST_DATA_DIR",
        "MAGIC_CONTEXT_STORAGE_DIR",
        "SUBC_MODULE_ID",
        "SUBC_LAUNCH_NONCE",
        "SUBC_LAUNCH_NONCE_FD",
    ] {
        command.env_remove(name);
    }
    command
        .env("HOME", root.join("home"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"));
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn startup_logs(path: &Path) -> String {
    if let Ok(entries) = std::fs::read_dir(path) {
        entries
            .filter_map(Result::ok)
            .map(|entry| startup_logs(&entry.path()))
            .collect::<Vec<_>>()
            .join("\n")
    } else if path.extension().is_some_and(|ext| ext == "log") {
        std::fs::read_to_string(path).unwrap_or_default()
    } else {
        String::new()
    }
}

#[test]
fn probes_need_no_connection_and_create_no_files() {
    let root = tempfile::tempdir().unwrap();
    for probe in ["--version", "--print-fences"] {
        let output = command(root.path()).arg(probe).output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let line = String::from_utf8(output.stdout).unwrap();
        if probe == "--version" {
            assert_eq!(line, format!("{}\n", mc_module::version_line()));
        } else {
            assert_eq!(
                line,
                format!(
                    "context.db={} sessions.db={}\n",
                    mc_module::context_db::SCHEMA_VERSION,
                    mc_module::store::SCHEMA_VERSION
                )
            );
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
    let templates = command(root.path())
        .arg("--print-templates")
        .output()
        .unwrap();
    // scripts/place-ck-mc.sh adds --version so older engines that lack the
    // template probe print the version instead of opening the stores.
    let with_fallback = command(root.path())
        .args(["--print-templates", "--version"])
        .output()
        .unwrap();
    assert!(templates.status.success(), "{templates:?}");
    assert!(!templates.stdout.is_empty());
    assert_eq!(with_fallback.status, templates.status);
    assert_eq!(with_fallback.stdout, templates.stdout);
    assert_eq!(with_fallback.stderr, templates.stderr);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn move_in_refuses_a_missing_context_db() {
    let root = tempfile::tempdir().unwrap();
    let output = command(root.path()).arg("move-in").output().unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("Magic Context has no context.db. Run `npx @cortexkit/magic-context doctor store init`, then restart ck-mc."), "{}", stderr(&output));
    assert!(!root
        .path()
        .join("data/cortexkit/magic-context/context.db")
        .exists());
}

/// From 0.50 the module owns the store: a machine without one gets a new one
/// at the module's schema version when ck-mc starts.
#[test]
fn startup_creates_a_missing_context_db() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    // The missing connection ends startup after the stores are ready.
    let output = command(root.path())
        .args([
            "--subc",
            "missing-connection.json",
            "--extra-launch-arg",
            "value",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let store = rusqlite::Connection::open(data.join("context.db")).unwrap();
    let version: i64 = store
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        version,
        i64::from(mc_module::context_db::SCHEMA_VERSION),
        "{}",
        stderr(&output)
    );
}

#[test]
fn startup_opens_default_stores_writes_catalog_and_leaves_rollback_store_alone() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("context.db")).unwrap());
    std::fs::write(data.join("store.db"), b"rollback bytes").unwrap();
    // The missing connection ends startup after stores and the descriptor are ready.
    let output = command(root.path())
        .args(["--subc", "missing-connection.json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(data.join("sessions.db").exists(), "{}", stderr(&output));
    assert_eq!(
        std::fs::read(data.join("store.db")).unwrap(),
        b"rollback bytes"
    );
    assert_eq!(
        std::fs::read(data.join("engram-catalog.json")).unwrap(),
        mc_module::engram_catalog::catalog_bytes()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(data.join("sessions.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(
        startup_logs(root.path()).contains("logger initialized"),
        "logger must write startup events inside the isolated root"
    );
}

#[test]
fn startup_continues_to_registration_when_the_stretch_mark_rolls_back() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(&data).unwrap();
    let path = data.join("context.db");
    let store = mc_module::context_db::ContextDb::create_for_tests(&path).unwrap();
    store.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO context_store_meta VALUES ('stretch_prompt_epoch', '1');
             INSERT INTO history_stretches (session_id, harness, stretch_index,
               first_sequence, last_sequence, first_message, last_message, members,
               input_tokens, input_fingerprint, created_at, p1, p4, written_at, attempts)
             VALUES ('session', 'mock', 1, 1, 2, 1, 10, 2, 42, 'input', 1,
                       'Previously written', 'Old title', 2, 3);
             CREATE TRIGGER refuse_epoch BEFORE UPDATE OF value ON context_store_meta
             WHEN NEW.key = 'stretch_prompt_epoch'
             BEGIN SELECT RAISE(ABORT, 'epoch write refused'); END;",
        )
        .unwrap();
    });
    let read = |db: &mc_module::context_db::ContextDb| {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT m.value, s.p1, s.p4, s.attempts, s.next_attempt_at, s.written_at
                 FROM context_store_meta m, history_stretches s WHERE m.key = 'stretch_prompt_epoch'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                          row.get::<_, i64>(3)?, row.get::<_, Option<i64>>(4)?, row.get::<_, i64>(5)?)),
            )
            .unwrap()
        })
    };
    let before = read(&store);
    drop(store);

    let start = || {
        let output = command(root.path())
            .arg("--subc")
            .arg(root.path().join("missing-connection.json"))
            .output()
            .unwrap();
        let error = stderr(&output);
        assert!(!output.status.success());
        assert!(
            error.contains("connection file") || error.contains("missing-connection.json"),
            "startup must reach daemon registration: {error}"
        );
        assert!(!error.contains("epoch write refused"), "{error}");
    };
    start();

    let log = startup_logs(root.path());
    let message = "existing history texts were not marked for rewriting";
    let lines: Vec<_> = log.lines().filter(|line| line.contains(message)).collect();
    assert_eq!(lines.len(), 1, "{log}");
    for field in [
        "ERROR",
        "module continues",
        "rewriting is off until the next start",
        "epoch write refused",
    ] {
        assert!(lines[0].contains(field), "missing {field}: {}", lines[0]);
    }
    let reopened = mc_module::context_db::ContextDb::open(&path).unwrap();
    assert_eq!(read(&reopened), before);
    reopened.with_connection(|conn| conn.execute_batch("DROP TRIGGER refuse_epoch").unwrap());
    drop(reopened);

    // A successful retry commits even without the connection that would let
    // a runner issue Setup and start a session's writer.
    start();
    let reopened = mc_module::context_db::ContextDb::open(&path).unwrap();
    let (epoch, p1, p4, attempts, deadline, written_at) = read(&reopened);
    assert_eq!(epoch, "2");
    assert_eq!((p1, p4, written_at), (before.1, before.2, before.5));
    assert_eq!(attempts, 0);
    assert!(deadline.is_some());
}

#[test]
fn startup_refuses_an_unrenamed_session_store() {
    let root = tempfile::tempdir().unwrap();
    let data = root
        .path()
        .join("data")
        .join("cortexkit")
        .join("magic-context");
    std::fs::create_dir_all(&data).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("context.db")).unwrap());
    let old = data.join("mode3.db");
    let new = data.join("sessions.db");
    drop(mc_module::store::Store::open(&old).unwrap());
    for both in [false, true] {
        if both {
            drop(mc_module::store::Store::open(&new).unwrap());
        }
        let output = command(root.path())
            .args(["--subc", "missing-connection.json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = stderr(&output);
        assert!(error.contains(data.to_str().unwrap()), "{error}");
        assert!(
            error.contains("mode3.db") && error.contains("sessions.db"),
            "{error}"
        );
        if both {
            assert!(error.contains("both"), "{error}");
        } else {
            for text in ["stop", "rename", "-wal", "-shm", "place-ck-mc.sh"] {
                assert!(error.contains(text), "missing {text}: {error}");
            }
        }
        assert!(old.exists());
        assert_eq!(new.exists(), both);
    }
}

#[test]
fn explicit_paths_are_shared_by_startup_and_move_in() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("explicit");
    std::fs::create_dir(&data).unwrap();
    let context = data.join("override.db");
    drop(mc_module::context_db::ContextDb::create_for_tests(&context).unwrap());
    for args in [vec!["--subc", "missing-connection.json"], vec!["move-in"]] {
        let output = command(root.path())
            .env("MAGIC_CONTEXT_DB", &context)
            .env(
                "MAGIC_CONTEXT_SESSIONS_STORE",
                data.join("override-sessions.db"),
            )
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            data.join("override-sessions.db").exists(),
            "{}",
            stderr(&output)
        );
        assert!(!root
            .path()
            .join("data/cortexkit/magic-context/context.db")
            .exists());
        assert!(!root
            .path()
            .join("data/cortexkit/magic-context/sessions.db")
            .exists());
    }
}

#[test]
fn move_in_refuses_a_session_a_move_holds_with_its_code_and_cut() {
    use std::io::Write;
    use std::process::Stdio;

    use cortexkit_role_compaction::read::{Cursor, SessionRef};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::ModelRef;

    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data/cortexkit/magic-context");
    std::fs::create_dir_all(data.join("agent-data")).unwrap();
    drop(mc_module::context_db::ContextDb::create_for_tests(&data.join("context.db")).unwrap());
    let target = SessionRef::new("mock-runner", "opencode2", "s1");
    let request = serde_json::json!({
        "session": target,
        "preset": "head",
        "project": null,
        "model": ModelRef::new("test", "model"),
        "context_window": 100_000,
        "output_reserve": 1000,
        "rules": ProviderRules::new(SignedParts::None, EditCost::Suffix),
        "newest": Cursor::new(1, "m1", "d"),
        "now": 1,
        // The plugin kept the session under OpenCode 1's harness.
        "source_harness": "opencode",
    });
    // Held under the runner's harness, then under the plugin's.
    for (harness, entry, expected) in [
        (
            "opencode2",
            serde_json::json!({"released": {"cut": "cut-r", "holder": "mac-b"}}),
            "session_moved: cut cut-r",
        ),
        (
            "opencode",
            serde_json::json!({"moving": {"cut": "cut-m", "state": "staged"}}),
            "session_moving: cut cut-m",
        ),
    ] {
        let mut entry = entry;
        entry["runner"] = "another-runner".into();
        entry["harness"] = harness.into();
        entry["session"] = "s1".into();
        std::fs::write(
            data.join("agent-data/journal.json"),
            serde_json::to_vec(&serde_json::json!({
                "format": "mc-agent-data-journal/1",
                "sessions": [entry],
            }))
            .unwrap(),
        )
        .unwrap();
        let mut child = command(root.path())
            .arg("move-in")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&request).unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{}", stderr(&output));
        assert!(stderr(&output).contains(expected), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        let store = mc_module::store::Store::open(&data.join("sessions.db")).unwrap();
        assert!(store.load(&target).is_none());
    }
}
