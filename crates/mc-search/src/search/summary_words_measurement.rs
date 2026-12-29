use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use rusqlite::{params, Connection};
use serde_json::json;

use super::super::{prepare, sources, Scope};
use crate::context_db::ContextDb;

fn seed_window(conn: &Connection, index: usize, blob: &[u8]) {
    conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
         SELECT id, session_id, 'project', harness, ?1, start_message, end_message, 'sample', 'model', 1024, ?2, 1
         FROM compartments WHERE session_id='large'",
        params![index as i64, blob],
    ).unwrap();
}

#[test]
#[ignore = "generates a 140,000-message chat and backfills a 50,000-summary store"]
fn compare_summary_search_and_time_the_backfill() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create(&path).unwrap());
    crate::context_db::rollback_context_125(&path).unwrap();
    crate::context_db::rollback_context_124(&path).unwrap();
    crate::context_db::rollback_context_123(&path).unwrap();
    let conn = crate::context_db::open_connection(&path, Default::default()).unwrap();
    conn.execute_batch(
        "BEGIN;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<140000)
         INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
         SELECT i,'large',i,i,'user',printf('Triage issue %03d. Compare the search index and transcript checks in the next report. Scope is %s.', i%920,
              CASE WHEN i%11=0 THEN 'the parser cache' ELSE 'an import' END) FROM n;
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         SELECT 'large',id,id,id FROM message_history_fts_docsize;
         INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at,dirty_floor_ordinal)
         VALUES('large','mock',140000,0,0);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<50000)
         INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         SELECT i, CASE WHEN i<=2000 THEN 'large' ELSE 'other-' || (i/500) END,
                'mock', i, (i-1)*70+1,i*70, 'Investigation ' || (i%920), '',
                printf('Results of the search and transcript investigation %03d. The main concern was %s. The next steps were agreed and the regression cases confirmed.',i%920,
                CASE WHEN i%11=0 THEN 'the parser cache' ELSE 'an import' END), 1 FROM n;
         COMMIT;",
    ).unwrap();
    let vector = vec![0.03125_f32; 1024];
    let blob = crate::embedding::encode(&vector);
    for index in 0..2 {
        seed_window(&conn, index, &blob);
    }
    // Let each fixture retain its warm page and statement caches. Repeated
    // DDL in the timed connection would invalidate one side of the comparison.
    let baseline_path = dir.path().join("baseline.db");
    conn.execute("VACUUM INTO ?1", [baseline_path.to_str().unwrap()])
        .unwrap();
    drop(conn);
    let baseline = crate::context_db::open_connection(
        &baseline_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let db = ContextDb::open(&path).unwrap();
    let start = Instant::now();
    let mut batches = 1;
    while !db
        .with_connection(crate::upkeep::summary_fts::batch)
        .unwrap()
    {
        batches += 1;
        std::thread::sleep(crate::upkeep::cjk_reindex::WRITE_HOLD);
    }
    let elapsed = start.elapsed();
    db.with_connection(|conn| {
        let count = conn.query_row("SELECT count(*) FROM compartments_fts_docsize", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count, 50_000);
        eprintln!("summary backfill: {count} in {batches} batches; {:.3}s including lock-release pauses, plus {:.0}s startup quiet time", elapsed.as_secs_f64(), crate::upkeep::BOOT_QUIET.as_secs_f64());

        seed_window(conn, crate::chunk_embedding::SUMMARY_WINDOW, &blob);
        let seen = BTreeMap::new();
        let mut scope = Scope {
            harness: "mock", session: "large", project: Some("project"),
            workspace: None, agent: None, memory_reader: Default::default(),
            cutoff: 140_000, visible_messages: None, visible_summaries: Vec::new(), seen: &seen,
            memory_enabled: false, git_commits_enabled: false, git_repository: None, semantic: None,
        };
        let mut worst = 0.0_f64;
        for vectors in [false, true] {
            scope.semantic = vectors.then_some(sources::Semantic {vector: &vector, model_id: "model", chunk_model_id: "model"});
            for query in ["search transcript", "parser cache", "triage 030", "investigation 030"] {
                let input = json!({"query":query,"sources":["message"]});
                let sample = |conn: &Connection, before: bool| {
                    sources::BASELINE_CHUNK_SCORER.set(before);
                    let mut coverage = Default::default();
                    prepare(conn, &mut coverage, &scope, &input, None).unwrap();
                    let start = Instant::now();
                    for _ in 0..5 {
                        std::hint::black_box(prepare(conn, &mut coverage, &scope, &input, None).unwrap());
                    }
                    let elapsed = start.elapsed() / 5;
                    sources::BASELINE_CHUNK_SCORER.set(false);
                    elapsed
                };
                let mut before: Vec<Duration> = Vec::new();
                let mut summary = Vec::new();
                for round in 0..5 {
                    if round % 2 == 0 {
                        before.push(sample(&baseline, true));
                        summary.push(sample(conn, false));
                    } else {
                        summary.push(sample(conn, false));
                        before.push(sample(&baseline, true));
                    }
                }
                before.sort_unstable();
                summary.sort_unstable();
                let ratio = summary[2].as_secs_f64() / before[2].as_secs_f64();
                worst = worst.max(ratio);
                eprintln!("summary search: {query:?} vectors={vectors}: {:.3}ms -> {:.3}ms ({ratio:.3}x)", before[2].as_secs_f64()*1000.0, summary[2].as_secs_f64()*1000.0);
            }
        }
        assert!(worst <= 1.10, "slowest paired median: {worst:.3}x baseline");
    });
}
