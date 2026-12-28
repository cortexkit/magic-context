//! Invoke Cargo's binary with no inherited configuration or input.

#[path = "../src/cli/commands.rs"]
mod commands;

use commands::{Command, Kind, Spec, COMMANDS, HELP_OPTION, JSON_OPTION};
use std::path::Path;
use std::process::{Command as Process, Output, Stdio};

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-mc");

fn executable_name() -> &'static str {
    Path::new(PROGRAM).file_name().unwrap().to_str().unwrap()
}

fn levels() -> impl Iterator<Item = (Command, &'static Spec)> {
    COMMANDS.iter().filter_map(|(id, spec)| {
        matches!(spec.kind, Kind::Level | Kind::Delegate).then_some((*id, spec))
    })
}

fn invoke(id: Command, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let path = id.path();
    let output = Process::new(PROGRAM)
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
fn every_command_level_prints_its_own_help() {
    for (id, spec) in levels() {
        let path = id.path();
        for help in ["--help", "-h"] {
            let mixed = (spec.kind != Kind::Delegate).then_some(vec![
                "--unknown-census",
                "--json",
                help,
                "extra",
            ]);
            for args in std::iter::once(vec![help]).chain(mixed) {
                let output = invoke(id, &args);
                assert_eq!(output.status.code(), Some(0), "{path} {args:?}: {output:?}");
                assert!(output.stderr.is_empty(), "{path} {args:?}: {output:?}");
                let text = std::str::from_utf8(&output.stdout).unwrap();
                let mut header = if spec.kind == Kind::Delegate {
                    format!("Usage: {}{}", executable_name(), &path["ck-mc".len()..])
                } else {
                    format!("Usage: {path}")
                };
                if !spec.synopsis.is_empty() {
                    header.push(' ');
                    header.push_str(spec.synopsis);
                }
                assert_eq!(text.lines().next(), Some(header.as_str()));
                // The shared doctor crate controls the option and command prose.
                if spec.kind == Kind::Delegate {
                    assert!(
                        text.lines().any(|line| line.starts_with("  -h, --help  ")),
                        "{text}"
                    );
                    for (name, _) in spec.options {
                        assert!(
                            text.lines()
                                .any(|line| line.starts_with(&format!("  {name}  "))),
                            "{text}"
                        );
                    }
                    for (_, child) in id.children() {
                        assert!(
                            text.lines()
                                .any(|line| line.starts_with(&format!("  {}  ", child.name))),
                            "{text}"
                        );
                    }
                    continue;
                }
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
fn causes_prints_the_exact_published_list_without_configuration_or_files() {
    let output = invoke(Command::Root, &["--causes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        output.stdout,
        mc_module::causes::published_list().to_json().as_bytes()
    );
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
        if id == Command::Restore {
            // Every module's program answers a wrong `restore` call alike.
            assert_eq!(lines[1], cortexkit_restore::call::USAGE);
        } else {
            assert_eq!(lines[1], format!("Try `{path} --help`."));
        }
    };
    for (id, spec) in levels() {
        if spec.kind == Kind::Delegate {
            continue;
        }
        assert_refusal(
            id,
            "--unknown-census",
            i32::from(spec.usage_exit),
            "--unknown-census",
        );
        if !spec.supports_json() {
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

#[test]
fn packs_list_prints_the_exact_inventory_in_both_formats() {
    const TEXT: &str = concat!(
        "@cortexkit/memory-base 1.2.2 base 73664eea4721db0cfdd5be7165450392e401456ce7541d68be04766f9d2bbd20 39 66441\n",
        "@cortexkit/memory-swe 1.3.2 project f761d5abf435d4e45d14ad417553b5842f55910e8d66db32115f1a8c13f2629f 49 242808\n",
    );
    const JSON: &str = concat!(
        r#"[{"name":"@cortexkit/memory-base","version":"1.2.2","role":"base","manifest_sha256":"73664eea4721db0cfdd5be7165450392e401456ce7541d68be04766f9d2bbd20","file_count":39,"total_bytes":66441},"#,
        r#"{"name":"@cortexkit/memory-swe","version":"1.3.2","role":"project","manifest_sha256":"f761d5abf435d4e45d14ad417553b5842f55910e8d66db32115f1a8c13f2629f","file_count":49,"total_bytes":242808}]"#,
        "\n",
    );
    for (args, expected) in [(&[][..], TEXT), (&["--json"][..], JSON)] {
        let output = invoke(Command::PacksList, args);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn doctor_usage_errors_name_the_argument_and_point_to_the_command_help() {
    let assert_error = |id: Command, args: &[&str], error: &str| {
        let usage = format!(
            "{}{} --help",
            executable_name(),
            &id.path()["ck-mc".len()..]
        );
        let output = invoke(id, args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{} {args:?}: {output:?}",
            id.path()
        );
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("{error}; run {usage:?} for usage\n"),
            "{} {args:?}",
            id.path()
        );
    };
    for (id, _) in levels().filter(|(_, s)| s.kind == Kind::Delegate) {
        assert_error(
            id,
            &["--unknown-census"],
            "unknown argument \"--unknown-census\"",
        );
    }
    assert_error(
        Command::DoctorFix,
        &["--unknown-census!"],
        "unknown argument \"--unknown-census!\"",
    );
    assert_error(
        Command::DoctorFix,
        &["files.not_private"],
        "fix needs --digest",
    );
}

#[test]
fn doctor_help_takes_precedence_over_an_unknown_option() {
    for (id, _) in levels().filter(|(_, s)| s.kind == Kind::Delegate) {
        let help_only = invoke(id, &["--help"]);
        for help in ["--help", "-h"] {
            let args = ["--unknown-census", help];
            let output = invoke(id, &args);
            assert_eq!(output.status.code(), Some(0), "{} {args:?}", id.path());
            assert!(output.stderr.is_empty(), "{} {args:?}", id.path());
            assert_eq!(output.stdout, help_only.stdout, "{} {args:?}", id.path());
        }
    }
}
