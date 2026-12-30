//! `ck-mc rollback-context-114` follows the command table's rules, as every
//! command does: help anywhere in the arguments wins, `--json` is a usage
//! error, and an unknown, malformed or repeated option is refused by name
//! before any work. Each row runs the built binary.

use std::process::{Command, Output, Stdio};

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-mc");
const USAGE: &str =
    "Usage: ck-mc rollback-context-114 --db PATH [--check] [--give-up-deleted-record]";

fn run(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    Command::new(PROGRAM)
        .arg("rollback-context-114")
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn rollback_context_114_arguments_follow_the_command_table() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("context.db");
    drop(mc_module::context_db::ContextDb::create(&store).unwrap());
    mc_module::context_db::rewind_126_for_tests(&store);
    mc_module::context_db::rollback_context_125(&store).unwrap();
    mc_module::context_db::rollback_context_124(&store).unwrap();
    mc_module::context_db::rollback_context_123(&store).unwrap();
    mc_module::context_db::rollback_context_122(&store).unwrap();
    mc_module::context_db::rollback_context_121(&store).unwrap();
    mc_module::context_db::rollback_context_120(&store).unwrap();
    mc_module::context_db::rollback_context_119(&store).unwrap();
    mc_module::context_db::rollback_context_118(&store).unwrap();
    mc_module::context_db::rollback_context_117(&store).unwrap();
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch(include_str!("fixtures/context-114-from-current.sql"))
        .unwrap();
    let db = store.to_str().unwrap();
    let refused = |option: &str| format!("ck-mc rollback-context-114: {option}");
    // (arguments, exit code, whether the first line is on stdout, first line)
    let rows: Vec<(Vec<&str>, i32, bool, String)> = vec![
        (vec![], 1, false, refused("missing --db")),
        (vec!["--help"], 0, true, USAGE.into()),
        (vec!["-h"], 0, true, USAGE.into()),
        (vec!["--db"], 1, false, refused("--db needs a path")),
        (vec!["--db", "--help"], 0, true, USAGE.into()),
        (
            vec!["--unknown-option"],
            1,
            false,
            refused("unknown argument \"--unknown-option\""),
        ),
        (vec!["--unknown-option", "--help"], 0, true, USAGE.into()),
        (vec!["--help", "--unknown-option"], 0, true, USAGE.into()),
        (
            vec!["--json"],
            2,
            false,
            "--json is not supported by `ck-mc rollback-context-114`".into(),
        ),
        (
            vec!["--db", db, "--check"],
            0,
            true,
            format!("{db}: would downgrade schema 114 to 113 and drop session_agent"),
        ),
        (
            vec![
                "--db",
                db,
                "--check",
                "--give-up-deleted-record",
                "--give-up-deleted-record",
            ],
            1,
            false,
            refused("repeated --give-up-deleted-record"),
        ),
        (
            vec!["--db", db, "--check", "--check"],
            1,
            false,
            refused("repeated --check"),
        ),
        (
            vec!["--db", db, "--db", db, "--check"],
            1,
            false,
            refused("repeated --db"),
        ),
    ];
    let before = std::fs::read(&store).unwrap();
    for (args, code, on_stdout, line) in rows {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        let (shown, other) = if on_stdout {
            (&output.stdout, &output.stderr)
        } else {
            (&output.stderr, &output.stdout)
        };
        assert_eq!(first_line(shown), line, "{args:?}: {output:?}");
        assert!(other.is_empty(), "{args:?}: {output:?}");
    }
    // Only checks and refusals ran: the store's content is as it was.
    assert_eq!(std::fs::read(&store).unwrap(), before);
}
