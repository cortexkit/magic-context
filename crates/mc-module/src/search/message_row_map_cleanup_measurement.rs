use super::*;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct WriterSamples {
    begin: Option<Instant>,
    holds: Vec<Duration>,
}

#[test]
#[ignore = "generates hundreds of megabytes for a cleanup timing sample"]
fn measure_cleanup_for_already_paired_large_messages() {
    const ROWS: i64 = 300_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let paragraph = "The worker read its instructions, checked the store, and wrote the result. ";
    let body = paragraph.repeat(20);
    let long = paragraph.repeat(683);
    let generated = Instant::now();
    db.with_connection(|conn| {
        for start in (1..=ROWS).step_by(2_000) {
            let tx = conn.transaction().unwrap();
            let end = (start + 1_999).min(ROWS);
            tx.execute("WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM n WHERE i<?2)
                INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
                SELECT i,'chat-'||((i-1)/550),((i-1)%550)+1,'message-'||i,'user',
                    'Reply '||i||': '||CASE WHEN i%100=0 THEN ?4 ELSE ?3 END FROM n",
                params![start, end, body, long]).unwrap();
            tx.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
                SELECT 'chat-'||((id-1)/550),((id-1)%550)+1,id FROM message_history_fts_docsize
                WHERE id BETWEEN ?1 AND ?2", params![start, end]).unwrap();
            tx.commit().unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    });
    drop(db);
    eprintln!("fixture: rows={ROWS} chats={} mean_body_bytes={:.1} long_body_bytes={} file_bytes={} generation_s={:.3}",
        (ROWS+549)/550, (body.len() as f64)*0.99 + (long.len() as f64)*0.01 + 13.63,
        long.len()+13, std::fs::metadata(&path).unwrap().len(), generated.elapsed().as_secs_f64());

    let db = crate::context_db::ContextDb::open_background(&path).unwrap();
    let samples = Arc::new(Mutex::new(WriterSamples::default()));
    let (elapsed, rounds) = db.with_connection(|conn| {
        let meter = samples.clone();
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(move |event: TraceEvent<'_>| {
                let TraceEvent::Profile(stmt, _) = event else {
                    return;
                };
                match stmt.sql().as_ref() {
                    "BEGIN IMMEDIATE" => meter.lock().unwrap().begin = Some(Instant::now()),
                    "COMMIT" | "ROLLBACK" => {
                        let mut meter = meter.lock().unwrap();
                        if let Some(begin) = meter.begin.take() {
                            meter.holds.push(begin.elapsed());
                        }
                    }
                    _ => {}
                }
            }),
        )
        .unwrap();
        let start = Instant::now();
        let mut rounds = 1;
        while !run_round(conn, &db.message_index).unwrap() {
            rounds += 1;
            assert!(rounds <= 2);
        }
        let elapsed = start.elapsed();
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        (elapsed, rounds)
    });
    let samples = samples.lock().unwrap();
    let held = samples.holds.iter().sum::<Duration>();
    let longest = samples.holds.iter().max().expect("observed cleanup writer");
    eprintln!("cleanup: rounds={rounds} elapsed_ms={:.3} writes={} held_ms={:.3} longest_ms={:.3} elapsed_ms_per_100k={:.3} held_ms_per_100k={:.3}",
        elapsed.as_secs_f64()*1000.0, samples.holds.len(), held.as_secs_f64()*1000.0, longest.as_secs_f64()*1000.0,
        elapsed.as_secs_f64()*1000.0*100_000.0/(ROWS as f64), held.as_secs_f64()*1000.0*100_000.0/(ROWS as f64));
}
