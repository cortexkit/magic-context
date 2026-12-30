use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(dir: &Path, args: &[&str]) -> Output {
    run_command(dir, "rollback-context-115", args)
}

fn run_command(dir: &Path, command: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ck-mc"))
        .arg(command)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn rollback_context_115_arguments_follow_the_command_table() {
    let dir = tempfile::tempdir().unwrap();
    let help = run(dir.path(), &["--unknown-option", "--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert_eq!(
        help.lines().next(),
        Some("Usage: ck-mc rollback-context-115 --db PATH [--check] [--give-up-imports]")
    );
    assert!(help.contains("before rollback-context-114"), "{help}");
    for (args, code, message) in [
        (&[][..], 1, "missing --db"),
        (&["--db"][..], 1, "--db needs a path"),
        (&["--unknown-option"][..], 1, "unknown argument"),
        (&["--json"][..], 2, "--json is not supported"),
        (
            &["--give-up-imports", "--give-up-imports"][..],
            1,
            "repeated --give-up-imports",
        ),
    ] {
        let output = run(dir.path(), args);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{args:?}: {output:?}"
        );
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
}

#[test]
fn rollback_context_115_cli_requires_consent_to_discard_project_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    mc_module::context_db::rollback_context_121(&path).unwrap();
    mc_module::context_db::rollback_context_120(&path).unwrap();
    mc_module::context_db::rollback_context_119(&path).unwrap();
    mc_module::context_db::rollback_context_118(&path).unwrap();
    mc_module::context_db::rollback_context_117(&path).unwrap();
    mc_module::context_db::rollback_context_116(&path, false).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "INSERT INTO mc_import_replies VALUES ('import.project', 'import', 'project', '',
                 NULL, 'hash', X'7B7D');",
        )
        .unwrap();
    let db = path.to_str().unwrap();
    for args in [&["--db", db][..], &["--db", db, "--check"][..]] {
        let output = run(dir.path(), args);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("Pass --give-up-imports"), "{error}");
    }

    let before = std::fs::read(&path).unwrap();
    let check = run(dir.path(), &["--give-up-imports", "--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 115 to 114"));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let done = run(dir.path(), &["--db", db, "--give-up-imports"]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 115 to 114"));
    mc_module::context_db::check_rollback_context_114(&path).unwrap();
}

#[test]
fn rollback_context_116_cli_requires_consent_to_discard_keeper_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = path.to_str().unwrap();
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    mc_module::context_db::rollback_context_121(&path).unwrap();
    mc_module::context_db::rollback_context_120(&path).unwrap();
    mc_module::context_db::rollback_context_119(&path).unwrap();
    mc_module::context_db::rollback_context_118(&path).unwrap();
    mc_module::context_db::rollback_context_117(&path).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "INSERT INTO keeper_passes (run_id, project_id, pass_date, project_folder)
                        VALUES ('run', 'project', '2026-12-10', '/checkout');",
        )
        .unwrap();

    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-116", args);
    let refused = rollback(&["--db", db]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Pass --give-up-keeper"));
    let before = std::fs::read(&path).unwrap();
    let check = rollback(&["--db", db, "--give-up-keeper", "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 116 to 115"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db, "--give-up-keeper"]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 116 to 115"));
    mc_module::context_db::check_rollback_context_115(&path).unwrap();
}

#[test]
fn rollback_context_117_cli_checks_and_restores_a_fixture_copy() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&source).unwrap());
    mc_module::context_db::rewind_126_for_tests(&source);
    mc_module::context_db::rollback_context_125(&source).unwrap();
    mc_module::context_db::rollback_context_124(&source).unwrap();
    mc_module::context_db::rollback_context_123(&source).unwrap();
    mc_module::context_db::rollback_context_122(&source).unwrap();
    mc_module::context_db::rollback_context_121(&source).unwrap();
    mc_module::context_db::rollback_context_120(&source).unwrap();
    mc_module::context_db::rollback_context_119(&source).unwrap();
    mc_module::context_db::rollback_context_118(&source).unwrap();
    {
        let conn = rusqlite::Connection::open(&source).unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
    }
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-117", args);
    let path_arg = path.to_str().unwrap();
    let before = std::fs::read(&path).unwrap();
    let check = rollback(&["--db", path_arg, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 117 to 116"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", path_arg]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 117 to 116"));
    mc_module::context_db::check_rollback_context_116(&path, false).unwrap();
    mc_module::context_db::check_rollback_context_117(&source).unwrap();
}

#[test]
fn rollback_context_118_cli_checks_without_writing_then_restores_117() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    mc_module::context_db::rollback_context_121(&path).unwrap();
    mc_module::context_db::rollback_context_120(&path).unwrap();
    mc_module::context_db::rollback_context_119(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-118", args);
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 118 to 117"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 118 to 117"));
    mc_module::context_db::check_rollback_context_117(&path).unwrap();
}

#[test]
fn rollback_context_119_cli_checks_without_writing_then_restores_118() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    mc_module::context_db::rollback_context_121(&path).unwrap();
    mc_module::context_db::rollback_context_120(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-119", args);
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 119 to 118"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 119 to 118"));
    mc_module::context_db::check_rollback_context_118(&path).unwrap();
}

#[test]
fn rollback_context_120_cli_checks_without_writing_then_restores_119() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    mc_module::context_db::rollback_context_121(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-120", args);
    let help = rollback(&["--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("A copy kept on a computer the removal didn't cover can come back after rolling back and upgrading again; nothing is deleted by it."), "{help}");
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 120 to 119"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 120 to 119"));
    mc_module::context_db::check_rollback_context_119(&path).unwrap();
}

#[test]
fn rollback_context_121_cli_checks_without_writing_then_restores_120() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    mc_module::context_db::rollback_context_122(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-121", args);
    let help = rollback(&["--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("Refused while a chat that switched harness keeps its message index under an earlier name."), "{help}");
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 121 to 120"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 121 to 120"));
    mc_module::context_db::check_rollback_context_120(&path).unwrap();
}

#[test]
fn rollback_context_122_cli_checks_without_writing_then_restores_121() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = mc_module::context_db::ContextDb::create(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO session_moved_numbers VALUES ('chat', 'pi', '[[57,null]]', '[]')",
            [],
        )
        .unwrap();
    });
    drop(db);
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    mc_module::context_db::rollback_context_123(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-122", args);
    let help = rollback(&["--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("can change the wrong memory"), "{help}");
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    let text = String::from_utf8_lossy(&check.stdout).into_owned();
    assert!(
        text.contains("would downgrade schema 122 to 121") && text.contains("numbers of 1 chats"),
        "{text}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 122 to 121"));
    mc_module::context_db::check_rollback_context_121(&path).unwrap();
}

#[test]
fn rollback_context_123_cli_checks_without_writing_then_restores_122() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    mc_module::context_db::rollback_context_124(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-123", args);
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 123 to 122"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 123 to 122"));
    mc_module::context_db::check_rollback_context_122(&path).unwrap();
}

#[test]
fn rollback_context_124_cli_checks_without_writing_then_restores_123() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    mc_module::context_db::rollback_context_125(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-124", args);
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 124 to 123"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 124 to 123"));
    mc_module::context_db::check_rollback_context_123(&path).unwrap();
}

#[test]
fn rollback_context_125_cli_checks_without_writing_then_restores_124() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(mc_module::context_db::ContextDb::create(&path).unwrap());
    mc_module::context_db::rewind_126_for_tests(&path);
    let before = std::fs::read(&path).unwrap();
    let rollback = |args: &[&str]| run_command(dir.path(), "rollback-context-125", args);
    let db = path.to_str().unwrap();
    let check = rollback(&["--db", db, "--check"]);
    assert!(check.status.success(), "{check:?}");
    assert!(String::from_utf8_lossy(&check.stdout).contains("would downgrade schema 125 to 124"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let done = rollback(&["--db", db]);
    assert!(done.status.success(), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("downgraded schema 125 to 124"));
    mc_module::context_db::check_rollback_context_124(&path).unwrap();
}
