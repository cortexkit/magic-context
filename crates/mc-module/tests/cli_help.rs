//! Invoke Cargo's binary with no inherited configuration or input.

#[path = "../src/cli/commands.rs"]
mod commands;

use commands::{Command, Kind, Spec, COMMANDS, HELP_OPTION, JSON_OPTION};
use std::process::{Command as Process, Output, Stdio};

fn levels() -> impl Iterator<Item = (Command, &'static Spec)> {
    // The pinned doctor crate owns its parser and currently provides no help.
    COMMANDS
        .iter()
        .filter_map(|(id, spec)| (spec.kind == Kind::Level).then_some((*id, spec)))
}

fn invoke(id: Command, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = id.path();
    let output = Process::new(env!("CARGO_BIN_EXE_ck-mc"))
        .args(path.split_whitespace().skip(1))
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "{path} {args:?} created a file: {output:?}"
    );
    output
}

#[test]
fn every_local_level_prints_its_own_help_before_using_arguments() {
    for (id, spec) in levels() {
        let path = id.path();
        for help in ["--help", "-h"] {
            for args in [
                vec![help],
                vec!["--unknown-census", "--json", help, "extra"],
            ] {
                let output = invoke(id, &args);
                assert_eq!(output.status.code(), Some(0), "{path} {args:?}: {output:?}");
                assert!(output.stderr.is_empty(), "{path} {args:?}: {output:?}");
                let text = std::str::from_utf8(&output.stdout).unwrap();
                let mut header = format!("Usage: {path}");
                if !spec.synopsis.is_empty() {
                    header.push(' ');
                    header.push_str(spec.synopsis);
                }
                assert_eq!(text.lines().next(), Some(header.as_str()));
                assert!(text.lines().any(|line| line == spec.description), "{text}");
                if !spec.writes.is_empty() {
                    assert!(text.lines().any(|line| line == spec.writes), "{text}");
                }
                assert!(
                    text.lines()
                        .any(|line| line == format!("  {}  {}", HELP_OPTION.0, HELP_OPTION.1)),
                    "{text}"
                );
                for (name, meaning) in spec
                    .options
                    .iter()
                    .copied()
                    .chain(spec.always_json.then_some(JSON_OPTION))
                {
                    assert!(
                        text.lines()
                            .any(|line| line == format!("  {name}  {meaning}")),
                        "{text}"
                    );
                }
                for (_, child) in id.children() {
                    let name = if matches!(child.kind, Kind::Serve | Kind::Probe)
                        && !child.synopsis.is_empty()
                    {
                        format!("{} {}", child.name, child.synopsis)
                    } else {
                        child.name.to_owned()
                    };
                    assert!(
                        text.lines()
                            .any(|line| line
                                .starts_with(&format!("  {name}  {}", child.description))),
                        "{text}"
                    );
                }
                assert_eq!(text, id.usage());
            }
        }
    }
}

#[test]
fn every_local_level_names_an_unknown_option_and_points_to_help() {
    let assert_refusal = |id: Command, option: &str, code, message: &str| {
        let output = invoke(id, &[option]);
        let path = id.path();
        assert_eq!(output.status.code(), Some(code), "{path}: {output:?}");
        assert!(output.stdout.is_empty(), "{path}: {output:?}");
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        let lines: Vec<_> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{path}: {stderr}");
        assert!(lines[0].contains(message), "{path}: {stderr}");
        assert_eq!(lines[1], format!("Try `{path} --help`."));
    };
    for (id, spec) in levels() {
        assert_refusal(
            id,
            "--unknown-census",
            i32::from(spec.usage_exit),
            "--unknown-census",
        );
        if !spec.always_json {
            assert_refusal(
                id,
                "--json",
                2,
                &format!("--json is not supported by `{}`", id.path()),
            );
        }
    }
    assert_refusal(Command::Root, "unknown-command", 2, "unknown-command");
}
