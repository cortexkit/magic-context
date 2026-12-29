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

const SUMMARY: &str = "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
    VALUES (?1,?2,'pi',?1,?1,?1,'summary','summary text',0)";
const VECTOR: &str =
    "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness,
    window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
    VALUES (?1,?2,'project','pi',?3,?1,?1,'h','m',128,zeroblob(512),1) RETURNING id";

#[test]
fn replacing_the_transcript_discards_its_search_gaps_with_its_watermark() {
    use mc_db::search_gaps::{self, Gap, Reason};

    for (mode, retains_index) in [
        (InstallMode::SameLineage, true),
        (InstallMode::OtherLineage, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let mut live = crate::agent_data::source::connect(&path).unwrap();
        let key =
            cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "chat");
        live.execute(SUMMARY, params![1, "chat"]).unwrap();
        let outgoing = crate::agent_data::snapshot::read(&mut live, &key).unwrap();
        let incoming = crate::agent_data::snapshot::decode(&outgoing.bytes).unwrap();
        let tx = live.transaction().unwrap();
        tx.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES ('chat','pi',2,0)", []).unwrap();
        search_gaps::append(
            &tx,
            "chat",
            Gap {
                first: 2,
                through: 2,
                reason: Reason::Missing,
            },
        )
        .unwrap();
        tx.commit().unwrap();

        install::prepare(&live, &incoming, "cut", mode)
            .unwrap()
            .stage(&mut live)
            .unwrap();

        assert_eq!(
            !search_gaps::read(&live, "chat").unwrap().is_empty(),
            retains_index
        );
        assert_eq!(
            crate::search::messages::watermark(&live, "chat").unwrap(),
            if retains_index { 2 } else { 0 }
        );
    }
}

#[test]
fn summary_vector_deletes_do_linear_sqlite_work() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    let mut live = crate::context_db::ContextDb::fresh_in_memory();
    let session =
        cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "chat");
    let mut samples = Vec::new();
    for (from, to) in [(1, 250), (251, 500)] {
        let tx = live.transaction().unwrap();
        for id in from..=to {
            tx.prepare_cached(SUMMARY)
                .unwrap()
                .execute(params![id, "chat"])
                .unwrap();
            for slot in [0, i32::MAX] {
                tx.prepare_cached(VECTOR)
                    .unwrap()
                    .query_row(params![id, "chat", slot], |row| row.get::<_, i64>(0))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        let outgoing = crate::agent_data::snapshot::read(&mut live, &session).unwrap();
        let incoming = crate::agent_data::snapshot::decode(&outgoing.bytes).unwrap();
        let plan = install::prepare(&live, &incoming, "cut", InstallMode::SameLineage).unwrap();
        let deletes: Vec<_> = plan
            .steps
            .iter()
            .filter(|step| step.phase == "agent_data/delete/compartment_chunk_embeddings")
            .collect();
        assert_eq!(deletes.len(), to as usize * 2);
        let counter = Arc::new(AtomicU64::new(0));
        let count = counter.clone();
        live.progress_handler(
            100,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        let tx = live.transaction().unwrap();
        for step in deletes {
            assert_eq!(
                tx.prepare_cached(&step.sql)
                    .unwrap()
                    .execute(params_from_iter(&step.args))
                    .unwrap(),
                1
            );
        }
        tx.rollback().unwrap();
        live.progress_handler(0, None::<fn() -> bool>).unwrap();
        samples.push(counter.load(Ordering::Relaxed));
    }
    assert!(samples[0] > 0, "SQLite steps were not counted");
    assert!(
        samples[1] < samples[0] * 3,
        "SQLite step samples: {samples:?}"
    );
}

#[test]
fn install_removes_late_vectors_without_following_reassigned_vector_ids() {
    let mut live = crate::context_db::ContextDb::fresh_in_memory();
    live.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    for (id, name) in [(1, "chat"), (2, "chat"), (3, "another chat")] {
        live.execute(SUMMARY, params![id, name]).unwrap();
    }
    let vector = |conn: &Connection, parent, chat, slot| -> i64 {
        conn.query_row(VECTOR, params![parent, chat, slot], |row| row.get(0))
            .unwrap()
    };
    let reused_id = vector(&live, 1, "chat", 0);
    let session =
        cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "chat");
    let outgoing = crate::agent_data::snapshot::read(&mut live, &session).unwrap();
    let incoming = crate::agent_data::snapshot::decode(&outgoing.bytes).unwrap();
    let plan = install::prepare(&live, &incoming, "cut", InstallMode::SameLineage).unwrap();
    live.execute("UPDATE compartment_chunk_embeddings SET compartment_id=3, session_id='another chat' WHERE id=?1", [reused_id]).unwrap();
    vector(&live, 1, "chat", 0);
    vector(&live, 2, "chat", 0);
    plan.stage(&mut live).unwrap();
    let remaining: Vec<i64> = live
        .prepare("SELECT id FROM compartment_chunk_embeddings ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(remaining, [reused_id]);
}

#[test]
fn staged_vector_deletes_check_each_part_of_the_old_identity() {
    let mut live = crate::context_db::ContextDb::fresh_in_memory();
    live.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    for id in [1, 2] {
        live.execute(SUMMARY, params![id, "chat"]).unwrap();
    }
    live.query_row(VECTOR, params![1, "chat", 0], |row| row.get::<_, i64>(0))
        .unwrap();
    let session =
        cortexkit_role_compaction::read::SessionRef::new("thalamus-harness", "pi", "chat");
    let outgoing = crate::agent_data::snapshot::read(&mut live, &session).unwrap();
    let incoming = crate::agent_data::snapshot::decode(&outgoing.bytes).unwrap();
    let plan = install::prepare(&live, &incoming, "cut", InstallMode::SameLineage).unwrap();
    let fast = plan
        .steps
        .iter()
        .find(|step| step.phase == "agent_data/delete/compartment_chunk_embeddings")
        .unwrap();
    for change in [
        "UPDATE compartment_chunk_embeddings SET compartment_id=2",
        "UPDATE compartment_chunk_embeddings SET session_id='another chat'",
        "UPDATE compartment_chunk_embeddings SET harness='another harness'",
        "UPDATE compartments SET session_id='another chat' WHERE id=1",
        "UPDATE compartments SET harness='another harness' WHERE id=1",
    ] {
        let tx = live.transaction().unwrap();
        tx.execute(change, []).unwrap();
        assert_eq!(
            tx.execute(&fast.sql, params_from_iter(&fast.args)).unwrap(),
            0,
            "{change}"
        );
        tx.rollback().unwrap();
    }

    let late = plan
        .steps
        .iter()
        .find(|step| step.phase == "agent_data/clear/late_summary_vectors")
        .unwrap();
    live.query_row(VECTOR, params![3, "chat", 0], |row| row.get::<_, i64>(0))
        .unwrap();
    live.query_row(VECTOR, params![1, "another chat", 1], |row| {
        row.get::<_, i64>(0)
    })
    .unwrap();
    live.query_row(VECTOR, params![1, "chat", 2], |row| row.get::<_, i64>(0))
        .unwrap();
    live.execute(
        "UPDATE compartment_chunk_embeddings SET harness='another harness' WHERE window_index=2",
        [],
    )
    .unwrap();
    assert_eq!(
        live.execute(&late.sql, params_from_iter(&late.args))
            .unwrap(),
        0,
        "known parent still exists"
    );
    live.execute("DELETE FROM compartments WHERE id=1", [])
        .unwrap();
    assert_eq!(
        live.execute(&late.sql, params_from_iter(&late.args))
            .unwrap(),
        1,
        "only the old vector of this chat is removed"
    );
}
