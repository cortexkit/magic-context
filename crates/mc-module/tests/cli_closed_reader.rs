//! What the program does when whoever read its output is gone, as in
//! `ck-mc --help | head -1`.

use std::process::{Command, Output, Stdio};

fn without_a_reader(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Command::new(env!("CARGO_BIN_EXE_ck-mc"))
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap()
}

#[test]
fn help_and_reports_end_quietly() {
    for args in [
        &["--help"][..],
        &["--version"],
        &["packs", "list"],
        &["packs", "list", "--help"],
        &["doctor", "--help"],
    ] {
        let output = without_a_reader(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
}

#[test]
fn a_result_for_another_program_fails_and_says_so() {
    for args in [
        &["--manifest"][..],
        &["--causes"],
        &["--print-tool-pins"],
        &["--print-templates"],
        &["--print-fences"],
        &["--print-store-needs"],
        &["packs", "list", "--json"],
    ] {
        let output = without_a_reader(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("the output could not be written"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("panicked"), "{args:?}: {error}");
    }
}
