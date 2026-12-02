use super::*;
use crate::agent_data::install::Mode as InstallMode;
use rusqlite::params;
use std::time::Instant;

fn r2_rss() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let f = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (f("VmRSS:"), f("VmHWM:"))
}

/// What the trial costs on a chat with 5,000 summaries and 200,000
/// other rows (100,000 session notes, carried; 100,000 tags, cleared on
/// another lineage), in both modes. Run alone: it resets the peak RSS.
#[test]
#[ignore]
fn r2_trial_cost_large_chat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let mut live = crate::agent_data::source::connect(&path).unwrap();
    let body = "summary text ".repeat(256);
    let tx = live.transaction().unwrap();
    for i in 1..=5_000i64 {
        tx.prepare_cached("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES ('chat','pi',?1,?1,?1,'summary',?2,0)").unwrap().execute(params![i, &body]).unwrap();
    }
    for i in 0..100_000i64 {
        tx.prepare_cached("INSERT INTO notes(type,status,content,session_id,project_path,created_at,updated_at,harness)
                 VALUES ('session','active',?1,'chat','git:proj',1,1,'pi')").unwrap()
                .execute(params![format!("note {i} with some text to make it a realistic size")]).unwrap();
        tx.prepare_cached("INSERT INTO tags(session_id,harness,message_id,tag_number,type) VALUES ('chat','pi',?1,?2,'tool')").unwrap()
                .execute(params![format!("m{i}"), i]).unwrap();
    }
    tx.execute(
        "INSERT OR IGNORE INTO session_meta(session_id,harness) VALUES ('chat','pi')",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
    let session =
        cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "chat");
    let t = Instant::now();
    super::super::snapshot::check_exportable(&mut live, std::slice::from_ref(&session)).unwrap();
    eprintln!("R2TRIAL source_preflight_ms={}", t.elapsed().as_millis());
    let t = Instant::now();
    let outgoing = crate::agent_data::snapshot::read(&mut live, &session).unwrap();
    eprintln!(
        "R2TRIAL source_snapshot_read_encode_ms={}",
        t.elapsed().as_millis()
    );
    eprintln!("R2TRIAL snapshot_bytes={}", outgoing.bytes.len());
    let staged_file = dir.path().join("staged.snapshot");
    std::fs::write(&staged_file, &outgoing.bytes).unwrap();
    drop(outgoing);
    let t = Instant::now();
    let incoming =
        crate::agent_data::snapshot::decode(&std::fs::read(&staged_file).unwrap()).unwrap();
    eprintln!(
        "R2TRIAL local_snapshot_read_and_decode_ms={}",
        t.elapsed().as_millis()
    );
    for (name, mode) in [
        ("same", InstallMode::SameLineage),
        ("other", InstallMode::OtherLineage),
    ] {
        let t = Instant::now();
        let plan = install::prepare(&live, &incoming, name, mode).unwrap();
        let steps = plan.steps.len();
        let plan_ms = t.elapsed().as_millis();
        for phase in ["import", "activate"] {
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            let (rss0, hwm0) = r2_rss();
            let t = Instant::now();
            let tx = live.transaction().unwrap();
            let result = run(&tx, &incoming, mode, &plan.steps, phase == "activate");
            tx.rollback().unwrap();
            let (rss1, hwm1) = r2_rss();
            eprintln!(
                "R2TRIAL mode={name} phase={phase} ok={} steps={steps} plan_ms={plan_ms} trial_ms={} rss_before_kib={rss0} hwm_reset_kib={hwm0} peak_kib={hwm1} rss_after_kib={rss1} err={:?}",
                result.is_ok(),
                t.elapsed().as_millis(),
                result.as_ref().err()
            );
            result.unwrap();
        }
        let t = Instant::now();
        plan.stage(&mut live).unwrap();
        eprintln!(
            "R2TRIAL mode={name} staged_and_applied_ms={}",
            t.elapsed().as_millis()
        );
    }
}
