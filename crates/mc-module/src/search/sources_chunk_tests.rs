use std::cell::Cell;

use rusqlite::types::{FromSql, FromSqlResult, ValueRef};

use super::*;

const SESSION: &str = "chunk-session";
const PROJECT: &str = "chunk-project";
const MODEL: &str = "chunk-model";
const SUMMARIES: i64 = 320;
const CHUNKS: i64 = 7;
const QUERY: [f32; 12] = [1., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0.];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BlobCounts {
    read: i64,
    live: usize,
    peak: usize,
}

thread_local! {
    static COUNTS: Cell<Option<BlobCounts>> = const { Cell::new(None) };
}

/// Count Rust-owned raw blobs from the SQL column read until the allocation drops.
pub(super) struct CountedBlob(Vec<u8>);

impl FromSql for CountedBlob {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let blob = Vec::<u8>::column_result(value)?;
        COUNTS.with(|counts| {
            if let Some(mut current) = counts.get() {
                current.read += 1;
                current.live += 1;
                current.peak = current.peak.max(current.live);
                counts.set(Some(current));
            }
        });
        Ok(Self(blob))
    }
}

impl AsRef<[u8]> for CountedBlob {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for CountedBlob {
    fn drop(&mut self) {
        COUNTS.with(|counts| {
            if let Some(mut current) = counts.get() {
                current.live -= 1;
                counts.set(Some(current));
            }
        });
    }
}

fn semantic(vector: &[f32]) -> Semantic<'_> {
    Semantic {
        vector,
        model_id: "unused",
        chunk_model_id: MODEL,
    }
}

fn seed_chunks(
    conn: &mut Connection,
    summaries: i64,
    chunks: i64,
    query: &[f32],
    edge_cases: bool,
) {
    conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
         VALUES (?1, 'broca', ?2, 1)",
        params![SESSION, PROJECT],
    )
    .unwrap();
    let mut seed = 0x7439_1049u32;
    let mut random_vector = vec![0.; query.len()];
    let positive = embedding::encode(query);
    let zero = embedding::encode(&vec![0.; query.len()]);
    let negative = embedding::encode(&query.iter().map(|x| -x).collect::<Vec<_>>());
    {
        let mut summary = tx
            .prepare(
                "INSERT INTO compartments (id, session_id, harness, sequence, start_message,
                       end_message, title, content, created_at)
                      VALUES (?1, ?2, 'broca', ?1, ?3, ?4, ?5, 'summary text', 1)",
            )
            .unwrap();
        let mut time = tx
            .prepare("INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                      VALUES (?1, ?2, ?2, ?2 * 1000)")
            .unwrap();
        let mut chunk = tx
            .prepare("INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path, harness,
                       window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6 + 1, 'hash', ?7, ?8, ?9, 1)")
            .unwrap();
        for id in 1..=summaries {
            let case = if edge_cases { id } else { 0 };
            let start = id * (chunks + 1);
            let end = start + chunks;
            summary
                .execute(params![id, SESSION, start, end, format!("summary {id}")])
                .unwrap();
            if case != 7 {
                time.execute(params![SESSION, start]).unwrap();
            }
            if !matches!(case, 7 | 8) {
                time.execute(params![SESSION, end]).unwrap();
            }
            let harness = if case == 6 { "mock" } else { "broca" };
            // Insert windows out of ordinal order so exact ties test SQL row order.
            for window in (0..chunks).rev() {
                let generated;
                let blob: &[u8] = match case {
                    1 | 2 if matches!(window, 1 | 3) => &positive,
                    1..=3 => &zero,
                    4 => &negative,
                    5 => &[1, 2, 3],
                    6..=8 => &positive,
                    _ => {
                        for value in &mut random_vector {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            *value = ((seed >> 16) as f32 - 32_768.) / 32_768.;
                        }
                        generated = embedding::encode(&random_vector);
                        &generated
                    }
                };
                chunk
                    .execute(params![
                        id,
                        SESSION,
                        PROJECT,
                        harness,
                        window,
                        start + window,
                        MODEL,
                        i64::try_from(query.len()).expect("fixture length fits SQLite INTEGER"),
                        blob
                    ])
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
}

fn compare_hits(actual: Vec<ChunkHit>, expected: Vec<ChunkHit>) {
    assert_eq!(actual, expected);
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual.score.to_bits(), expected.score.to_bits());
    }
}

#[test]
fn chunk_search_matches_collecting_reference() {
    let mut conn = Connection::open_in_memory().unwrap();
    seed_chunks(&mut conn, SUMMARIES, CHUNKS, &QUERY, true);
    let semantic = semantic(&QUERY);
    let stride = CHUNKS + 1;
    let cutoff = 250 * stride;
    let dates = DateRange {
        from: (stride + CHUNKS) * 1000,
        to: 200 * stride * 1000,
    };
    let reverse_id =
        |left: &ChunkHit, right: &ChunkHit| right.compartment_id.cmp(&left.compartment_id);
    let all = SUMMARIES as usize + 1;
    let full = search_chunks(
        &conn,
        SESSION,
        Some(&StorageId::own(SESSION)),
        PROJECT,
        all,
        cutoff,
        None,
        semantic,
    );
    assert!(full.len() > 200);
    assert_eq!((full[0].compartment_id, full[1].compartment_id), (1, 2));
    assert_eq!(full[0].window, (stride + 3, stride + 4));
    assert_eq!(full[0].score.to_bits(), SINGLE_SOURCE_PENALTY.to_bits());
    let ids: Vec<_> = full.iter().map(|hit| hit.compartment_id).collect();
    for id in [6, 7, 8] {
        assert!(ids.contains(&id));
    }
    for id in [3, 4, 5, 250, SUMMARIES] {
        assert!(!ids.contains(&id));
    }
    let dated = search_chunks(
        &conn,
        SESSION,
        Some(&StorageId::own(SESSION)),
        PROJECT,
        all,
        cutoff,
        Some(dates),
        semantic,
    );
    let ids: Vec<_> = dated.iter().map(|hit| hit.compartment_id).collect();
    assert!(ids.contains(&1) && ids.contains(&200));
    assert!(!ids.contains(&7) && !ids.contains(&8) && !ids.contains(&201));
    let project_first = |tie| {
        search_chunks_in_project(
            &conn,
            SESSION,
            Some(&StorageId::own(SESSION)),
            PROJECT,
            1,
            Some(dates),
            semantic,
            tie,
        )[0]
        .compartment_id
    };
    assert_eq!(project_first(None), 1);
    assert_eq!(project_first(Some(&reverse_id)), 2);

    for limit in [0, 1, 5, all] {
        for dates in [None, Some(dates)] {
            compare_hits(
                search_chunks(
                    &conn,
                    SESSION,
                    Some(&StorageId::own(SESSION)),
                    PROJECT,
                    limit,
                    cutoff,
                    dates,
                    semantic,
                ),
                search_chunks_collecting_reference(
                    &conn,
                    ChunkSession {
                        id: SESSION,
                        stored: Some(&StorageId::own(SESSION)),
                        check_harness: false,
                        tie: None,
                    },
                    PROJECT,
                    limit,
                    cutoff,
                    dates,
                    semantic,
                ),
            );
            for tie in [None, Some(&reverse_id as ChunkTie<'_>)] {
                compare_hits(
                    search_chunks_in_project(
                        &conn,
                        SESSION,
                        Some(&StorageId::own(SESSION)),
                        PROJECT,
                        limit,
                        dates,
                        semantic,
                        tie,
                    ),
                    search_chunks_collecting_reference(
                        &conn,
                        ChunkSession {
                            id: SESSION,
                            stored: Some(&StorageId::own(SESSION)),
                            check_harness: true,
                            tie,
                        },
                        PROJECT,
                        limit,
                        i64::MAX,
                        dates,
                        semantic,
                    ),
                );
            }
        }
    }
}

#[test]
fn chunk_search_holds_at_most_one_raw_blob() {
    let mut conn = Connection::open_in_memory().unwrap();
    seed_chunks(&mut conn, SUMMARIES, CHUNKS, &QUERY, true);
    COUNTS.set(Some(BlobCounts::default()));
    let hits = search_chunks(
        &conn,
        SESSION,
        Some(&StorageId::own(SESSION)),
        PROJECT,
        1,
        i64::MAX,
        None,
        semantic(&QUERY),
    );
    let counts = COUNTS.take().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        counts,
        BlobCounts {
            read: SUMMARIES * CHUNKS,
            live: 0,
            peak: 1
        }
    );
}

#[test]
fn chunk_search_discards_hits_when_a_later_row_cannot_be_read() {
    let mut conn = Connection::open_in_memory().unwrap();
    seed_chunks(&mut conn, 2, CHUNKS, &QUERY, true);
    let search = || {
        search_chunks(
            &conn,
            SESSION,
            Some(&StorageId::own(SESSION)),
            PROJECT,
            5,
            CHUNKS * 2 + 1,
            None,
            semantic(&QUERY),
        )
    };
    assert_eq!(search()[0].compartment_id, 1);
    conn.execute(
        "UPDATE compartment_chunk_embeddings SET vector = 'not a blob'
          WHERE id = (SELECT max(id) FROM compartment_chunk_embeddings)",
        [],
    )
    .unwrap();
    // The bad column type is a read error, even on a row beyond the cutoff.
    assert!(search().is_empty());
}

#[test]
#[ignore = "generates or reads a 625 MiB vector fixture for manual timing"]
fn measure_chunk_search() {
    let path = std::env::var_os("MC_CHUNK_TIMING_DB").expect("path to a temporary store");
    let mode = std::env::var("MC_CHUNK_TIMING_MODE").expect("seed, collecting, or streaming");
    let query = vec![1.0; 4_096];
    if mode == "seed" {
        let mut conn = Connection::open(path).unwrap();
        seed_chunks(&mut conn, 2_000, 20, &query, false);
        return;
    }
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let semantic = semantic(&query);
    let start = std::time::Instant::now();
    let hits = match mode.as_str() {
        "collecting" => search_chunks_collecting_reference(
            &conn,
            ChunkSession {
                id: SESSION,
                stored: Some(&StorageId::own(SESSION)),
                check_harness: false,
                tie: None,
            },
            PROJECT,
            25,
            i64::MAX,
            None,
            semantic,
        ),
        "streaming" => search_chunks(
            &conn,
            SESSION,
            Some(&StorageId::own(SESSION)),
            PROJECT,
            25,
            i64::MAX,
            None,
            semantic,
        ),
        _ => panic!("expected seed, collecting, or streaming"),
    };
    eprintln!(
        "{mode}: search elapsed {:?}, {} hits",
        start.elapsed(),
        hits.len()
    );
    assert_eq!(hits.len(), 25);
}

// This copy of the old collecting body checks that streaming preserves the rankings.
fn search_chunks_collecting_reference(
    conn: &Connection,
    session: ChunkSession<'_>,
    project: &str,
    limit: usize,
    cutoff: i64,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
) -> Vec<ChunkHit> {
    if limit == 0 {
        return Vec::new();
    }
    type Row = (
        i64,
        String,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        Vec<u8>,
        (i64, i64),
    );
    let read = || -> rusqlite::Result<Vec<Row>> {
        let mut statement = conn.prepare_cached(
            "SELECT e.compartment_id, c.title, c.start_message, c.end_message,
                    start_map.message_time_ms, end_map.message_time_ms, e.vector, e.start_ordinal, e.end_ordinal
               FROM compartment_chunk_embeddings e
               JOIN compartments c ON c.id = e.compartment_id
               LEFT JOIN message_fts_rowid_map start_map
                 ON start_map.session_id = c.session_id AND start_map.message_ordinal = c.start_message
               LEFT JOIN message_fts_rowid_map end_map
                 ON end_map.session_id = c.session_id AND end_map.message_ordinal = c.end_message
               WHERE e.session_id = ?1 AND e.project_path = ?2 AND e.model_id = ?3
                 AND (?4 = 0 OR (e.session_id = c.session_id AND e.harness = c.harness AND EXISTS (
                       SELECT 1 FROM session_projects p WHERE p.session_id = c.session_id
                         AND p.harness = c.harness AND p.project_path = ?2)))
              ORDER BY e.id ASC",
        )?;
        let rows = statement.query_map(
            params![
                session.id,
                project,
                semantic.chunk_model_id,
                session.check_harness
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    (row.get(7)?, row.get(8)?),
                ))
            },
        )?;
        rows.collect()
    };
    let mut best: BTreeMap<i64, ChunkHit> = BTreeMap::new();
    for (id, title, start, end, start_time, end_time, blob, window) in read().unwrap_or_default() {
        if end > cutoff {
            continue;
        }
        if let Some(dates) = dates {
            match (start_time, end_time) {
                (Some(start_time), Some(end_time))
                    if start_time <= dates.to && end_time >= dates.from => {}
                _ => continue,
            }
        }
        let Some(vector) = embedding::decode(&blob) else {
            continue;
        };
        let score = embedding::similarity(semantic.vector, &vector);
        if score <= 0.0 {
            continue;
        }
        if best.get(&id).is_none_or(|existing| score > existing.score) {
            best.insert(
                id,
                ChunkHit {
                    compartment_id: id,
                    title,
                    start,
                    end,
                    window,
                    score,
                    match_type: "semantic",
                    snippet: None,
                },
            );
        }
    }
    let mut hits: Vec<ChunkHit> = best.into_values().collect();
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| session.tie.map_or(Ordering::Equal, |tie| tie(left, right)))
            .then(left.start.cmp(&right.start))
    });
    hits.truncate(limit);
    for hit in &mut hits {
        hit.score *= SINGLE_SOURCE_PENALTY;
    }
    hits
}
