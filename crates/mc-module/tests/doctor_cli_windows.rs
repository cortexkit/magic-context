#![cfg(windows)]

use std::fs;
use std::process::Command;

use cortexkit_doctor::{runner, FixClass, FixResult, Mode};
use mc_module::context_db::{ContextDb, SCHEMA_VERSION};
use rusqlite::Connection;

const CK_MC: &str = env!("CARGO_BIN_EXE_ck-mc");

#[test]
fn windows_doctor_reads_the_context_ledger_without_offering_or_applying_a_fix() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("data % # 雪");
    let data = home.join("cortexkit").join("magic-context");
    fs::create_dir_all(&data).unwrap();
    let path = data.join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
        [SCHEMA_VERSION + 1],
    )
    .unwrap();
    drop(conn);
    let before = fs::read(&path).unwrap();
    let options = runner::Options::new()
        .with_data_home(&home)
        .with_config_home(temp.path());
    for mode in [Mode::Quick, Mode::Full] {
        let report = runner::check(CK_MC, mode, &options)
            .expect("Windows ck-mc doctor must return a valid check document, not a stub");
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
    let refusal = runner::fix(
        CK_MC,
        &"files.not_private".parse().unwrap(),
        &format!("sha256:{}", "0".repeat(64)),
        30_000,
        Mode::Quick,
        &options,
    )
    .expect("Windows doctor must emit a refusal document for an absent finding");
    assert_eq!(refusal.result(), FixResult::Refused);
    assert_eq!(refusal.code(), Some("unknown_finding"));
    let output = Command::new(CK_MC)
        .env_clear()
        .args(["doctor", "manifest"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "doctor manifest failed: {output:?}"
    );
    assert_eq!(output.stdout, mc_module::doctor::MANIFEST.as_bytes());
    assert_eq!(fs::read(&path).unwrap(), before, "doctor changed the store");
    assert_eq!(
        fs::read_dir(&data).unwrap().count(),
        1,
        "doctor created a database sidecar or another file"
    );
}
