//! What a hint's search reads after its deadline, and what a cutoff or a
//! date range saves, on a chat with 20,000 stored history vectors. Run it
//! alone and in release mode, since it counts the whole process's reads:
//!
//! ```text
//! cargo test --locked --release -p mc-module --lib measure_ -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each figure starts with the store out of the system's file cache.

use super::*;
use crate::search::messages::DateRange;
use crate::search::sources::{search_chunks, Semantic};
use crate::storage_name::StorageId;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;

const SUMMARIES: i64 = 200;
const WINDOWS: i64 = 100;
const DIMENSIONS: [usize; 2] = [1_024, 4_096];
/// 2026-09-01, in milliseconds; a message every ten minutes from then on.
const START: i64 = 1_788_220_800_000;
const STEP: i64 = 600_000;

fn seed_history(db: &ContextDb, chunk_model: &str, dimensions: usize) {
    let mut seed = 0x7439_1049_u32;
    let mut vector = vec![0.0_f32; dimensions];
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for summary in 1..=SUMMARIES {
            let (start, end) = ((summary - 1) * WINDOWS + 1, summary * WINDOWS);
            tx.execute(
                "INSERT INTO compartments (id, session_id, harness, sequence, start_message,
                    end_message, title, content, created_at)
                 VALUES (?1, 'surface', 'mock', ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    summary,
                    start,
                    end,
                    format!("Work on the parser, part {summary}"),
                    "What was decided and why. ".repeat(40),
                    START + end * STEP
                ],
            )
            .unwrap();
            for ordinal in [start, end] {
                tx.execute(
                    "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid,
                        message_time_ms)
                     VALUES ('surface', ?1, ?1, ?2)",
                    params![ordinal, START + ordinal * STEP],
                )
                .unwrap();
            }
            for window in 0..WINDOWS {
                for value in &mut vector {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *value = ((seed >> 16) as f32 - 32_768.0) / 32_768.0;
                }
                tx.prepare_cached(
                    "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id,
                        project_path, harness, window_index, start_ordinal, end_ordinal,
                        chunk_hash, model_id, dims, vector, created_at)
                     VALUES (?1, 'surface', 'p', 'mock', ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .unwrap()
                .execute(params![
                    summary,
                    window,
                    start + window,
                    format!("{:064x}", summary * 1_000 + window),
                    chunk_model,
                    dimensions as i64,
                    crate::embedding::encode(&vector),
                    START + end * STEP + window
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    });
}

/// Every byte this process has asked the system to read.
fn bytes_read() -> u64 {
    let io = std::fs::read_to_string("/proc/self/io").unwrap();
    let read = io.lines().find_map(|line| line.strip_prefix("rchar: "));
    read.unwrap().trim().parse().unwrap()
}

/// Ask the system to drop `path` from its file cache.
fn drop_cached(path: &Path) {
    let done = std::process::Command::new("dd")
        .arg(format!("if={}", path.display()))
        .args(["iflag=nocache", "count=0", "status=none"])
        .status();
    assert!(done.unwrap().success());
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))[..16].to_owned()
}

#[tokio::test(start_paused = true)]
#[ignore = "builds stores of up to 330 MB and prints what a cut-short hint reads"]
async fn measure_hint_reads_after_its_deadline() {
    let total = (SUMMARIES * WINDOWS) as u64;
    for dimensions in DIMENSIONS {
        let fixture = Fixture::seeded(
            Lane::HistoryVectors,
            On::Pool,
            dimensions,
            |db, provider| {
                seed_history(db, &provider.chunk_model_id(), dimensions);
            },
        );
        let store = fixture.dir.join("mc.db");
        let (answer, read) = fixture.whole().await;
        println!(
            "dims={dimensions} whole hint: rows={read} hint={}",
            digest(&answer.append.unwrap_or_default())
        );
        for at in [total / 20, total / 2] {
            for run in 1..=3 {
                drop_cached(&store);
                let (reached, release) = fixture.rows.hold_at(at);
                let mut hint = Box::pin(fixture.hint());
                tokio::select! {
                    biased;
                    _ = &mut hint => panic!("the hint answered before its reader was held"),
                    held = reached => held.unwrap(),
                }
                tokio::time::advance(LIMIT).await;
                assert_eq!(hint.await.append, None);
                let (before, started) = (bytes_read(), Instant::now());
                release.send(()).unwrap();
                fixture.reader_is_back();
                let (elapsed, bytes) = (started.elapsed(), bytes_read() - before);
                println!(
                    "dims={dimensions} deadline at row {at} of {total}, run {run}: \
                     rows_after={} bytes_after={bytes} ms_after={:.1}",
                    fixture.rows.read() - at,
                    elapsed.as_secs_f64() * 1_000.0
                );
            }
        }
    }
}

#[test]
#[ignore = "builds stores of up to 330 MB and prints what a bounded search reads"]
fn measure_chunk_search_with_a_cutoff_or_dates() {
    for dimensions in DIMENSIONS {
        let (dir, db) = database();
        seed_history(&db, "model", dimensions);
        let store = dir.join("mc.db");
        let mut query = vec![0.0; dimensions];
        query[0] = 1.0;
        let days = |from: i64, to: i64| DateRange {
            from: START + from * STEP + 1,
            to: START + to * STEP,
        };
        let messages = SUMMARIES * WINDOWS;
        for (name, cutoff, dates) in [
            ("everything", i64::MAX, None),
            ("cutoff after a tenth", messages / 10, None),
            (
                "a tenth by date",
                i64::MAX,
                Some(days(messages / 2, messages * 6 / 10)),
            ),
        ] {
            for run in 1..=3 {
                drop_cached(&store);
                let conn = rusqlite::Connection::open_with_flags(
                    &store,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                let (before, started) = (bytes_read(), Instant::now());
                let hits = search_chunks(
                    &conn,
                    "surface",
                    Some(&StorageId::own("surface")),
                    "p",
                    30,
                    cutoff,
                    dates,
                    Semantic {
                        vector: &query,
                        model_id: "model",
                        chunk_model_id: "model",
                    },
                );
                let (elapsed, bytes) = (started.elapsed(), bytes_read() - before);
                println!(
                    "dims={dimensions} {name}, run {run}: bytes={bytes} ms={:.1} hits={} digest={}",
                    elapsed.as_secs_f64() * 1_000.0,
                    hits.len(),
                    digest(&format!("{hits:?}"))
                );
            }
        }
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
