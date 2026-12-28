#![cfg(windows)]

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use cortexkit_doctor::{runner, CheckOutput, DecodeError, FixClass, FixOutput, FixResult, Mode};
use mc_module::context_db::{open_connection, ContextDb, SCHEMA_VERSION};
use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

const CK_MC: &str = env!("CARGO_BIN_EXE_ck-mc");

fn doctor_output(home: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(CK_MC)
        .creation_flags(DETACHED_PROCESS)
        .env_clear()
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", config)
        .stdin(Stdio::null())
        .arg("doctor")
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("could not launch ck-mc doctor {args:?}: {error}"))
}

fn invalid_document(args: &[&str], output: &Output, reason: impl std::fmt::Display) -> ! {
    let prefix = &output.stdout[..output.stdout.len().min(4_000)];
    eprintln!(
        "ck-mc doctor {args:?} exited with {}\nstderr ({} bytes):\n{}\nstdout (first {} of {} bytes):\n{}",
        output.status,
        output.stderr.len(),
        String::from_utf8_lossy(&output.stderr),
        prefix.len(),
        output.stdout.len(),
        String::from_utf8_lossy(prefix),
    );
    panic!("ck-mc doctor {args:?} did not return the expected document: {reason}");
}

fn decode_document<T>(
    args: &[&str],
    output: &Output,
    decode: impl FnOnce(&[u8]) -> Result<T, DecodeError>,
) -> T {
    if !output.status.success() {
        invalid_document(args, output, "nonzero exit status");
    }
    decode(&output.stdout).unwrap_or_else(|error| invalid_document(args, output, error))
}

fn check(home: &Path, config: &Path, mode: Mode) -> CheckOutput {
    let args: &[&str] = match mode {
        Mode::Quick => &["check", "--json"],
        Mode::Full => &["check", "--full", "--json"],
    };
    // Capture the detached process directly first: runner::check discards
    // the helper's stderr and does not expose stdout for failed checks.
    let output = doctor_output(home, config, args);
    let report = decode_document(args, &output, CheckOutput::decode);
    let options = runner::Options::new()
        .with_data_home(home)
        .with_config_home(config);
    if let Err(error) = runner::check(CK_MC, mode, &options) {
        invalid_document(
            args,
            &output,
            format_args!("shared runner failed with {error:?}; the output above is from the successful direct launch"),
        );
    }
    report
}

#[test]
fn windows_doctor_reads_the_context_ledger_without_offering_or_applying_a_fix() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("data % # 雪");
    let data = home.join("cortexkit").join("magic-context");
    fs::create_dir_all(&data).unwrap();
    let path = data.join("mc.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let conn = open_connection(&path, Default::default()).unwrap();
    conn.execute(
        "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
        [SCHEMA_VERSION + 1],
    )
    .unwrap();
    conn.execute(
        "UPDATE cortexkit_schema_needed SET version = ?1 WHERE namespace = 'context'",
        [SCHEMA_VERSION + 1],
    )
    .unwrap();
    drop(conn);
    let before = fs::read(&path).unwrap();
    for mode in [Mode::Quick, Mode::Full] {
        let report = check(&home, temp.path(), mode);
        let findings = report.findings();
        assert!(
            findings
                .iter()
                .any(|f| f.id().as_str() == "store.context.too_new"),
            "{mode:?} doctor must query the SQLite migration ledger: {findings:?}"
        );
        assert!(
            findings.iter().all(
                |f| f.id().as_str() != "files.not_private" && f.fix().class() == FixClass::None
            ),
            "Windows ck-mc doctor must not check mode bits or offer a fix: {findings:?}"
        );
    }
    let digest = format!("sha256:{}", "0".repeat(64));
    let args = ["fix", "files.not_private", "--digest", &digest];
    let output = doctor_output(&home, temp.path(), &args);
    let refusal = decode_document(&args, &output, FixOutput::decode);
    assert_eq!(refusal.result(), FixResult::Refused);
    assert_eq!(refusal.code(), Some("unknown_finding"));
    assert_eq!(fs::read(&path).unwrap(), before, "doctor changed the store");
    assert_eq!(
        fs::read_dir(&data).unwrap().count(),
        1,
        "doctor created a database sidecar or another file"
    );
}

#[test]
fn windows_doctor_reports_no_findings_and_creates_no_files_in_an_empty_data_folder() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("data % # 雪");
    let data = home.join("cortexkit").join("magic-context");
    fs::create_dir_all(&data).unwrap();

    // The manifest command needs nothing from the data folder. Running it
    // first tells a failure to start apart from a failure in the checks below.
    let args = ["manifest"];
    let output = doctor_output(&home, temp.path(), &args);
    if !output.status.success() || output.stdout != mc_module::doctor::MANIFEST.as_bytes() {
        invalid_document(
            &args,
            &output,
            "manifest bytes differ or the process failed",
        );
    }
    for mode in [Mode::Quick, Mode::Full] {
        let report = check(&home, temp.path(), mode);
        assert!(
            report.findings().is_empty(),
            "{mode:?} doctor must not report findings for an empty data folder: {report:?}"
        );
    }
    assert_eq!(
        fs::read_dir(&data).unwrap().count(),
        0,
        "doctor must not initialize a store or create other files"
    );
}
