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
pub(super) struct BlobCounts {
    pub(super) read: i64,
    live: usize,
    pub(super) peak: usize,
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

/// The vectors `search` reads on this thread, and how many it holds at once.
pub(super) fn counting<T>(search: impl FnOnce() -> T) -> (T, BlobCounts) {
    COUNTS.set(Some(BlobCounts::default()));
    let answer = search();
    (answer, COUNTS.take().unwrap())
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
    assert!(ids.contains(&8), "its first timed message is also its last");
    assert!(!ids.contains(&7) && !ids.contains(&201));
    let tie_dates = DateRange {
        to: (2 * stride + CHUNKS) * 1000,
        ..dates
    };
    let project_first = |tie| {
        search_chunks_in_project(
            &conn,
            SESSION,
            Some(&StorageId::own(SESSION)),
            PROJECT,
            1,
            Some(tie_dates),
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
                        stored_harness: None,
                        harness: None,
                        visible_summaries: &[],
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
                            stored_harness: None,
                            harness: None,
                            visible_summaries: &[],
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
    // The last summary is past the cutoff, so its bad vector is not read.
    assert_eq!(search()[0].compartment_id, 1);
    // A bad vector up to the cutoff is a read error.
    conn.execute(
        "UPDATE compartment_chunk_embeddings SET vector = 'not a blob'
          WHERE id = (SELECT max(id) FROM compartment_chunk_embeddings WHERE compartment_id = 1)",
        [],
    )
    .unwrap();
    assert!(search().is_empty());
}

/// The chunks a cutoff or a date range leaves out cost no vector: none is
/// copied out of SQLite, and SQLite reads none from the file.
#[test]
fn chunk_search_reads_only_the_vectors_it_scores() {
    const SUMMARIES: i64 = 100;
    // A vector fills four pages of its own, so the pages read show whether
    // SQLite loaded it.
    let query = vec![1.0; 4_096];
    let vector_bytes = 4 * query.len() as u64;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    seed_chunks(
        &mut Connection::open(&path).unwrap(),
        SUMMARIES,
        CHUNKS,
        &query,
        false,
    );
    let stride = CHUNKS + 1;
    let search = |cutoff: i64, dates: Option<DateRange>| {
        // A new connection has no page in its cache.
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        COUNTS.set(Some(BlobCounts::default()));
        let before = bytes_read();
        search_chunks(
            &conn,
            SESSION,
            Some(&StorageId::own(SESSION)),
            PROJECT,
            10,
            cutoff,
            dates,
            semantic(&query),
        );
        let read = before.zip(bytes_read()).map(|(before, now)| now - before);
        (COUNTS.take().unwrap().read, read)
    };
    let through = |summaries: i64| summaries * stride + CHUNKS;
    let days = |first: i64, last: i64| {
        Some(DateRange {
            from: through(first) * 1_000,
            to: last * stride * 1_000,
        })
    };
    for (cutoff, dates, summaries) in [
        (i64::MAX, None, SUMMARIES),
        (through(10), None, 10),
        (through(SUMMARIES), days(41, 50), 10),
        (through(45), days(41, 50), 5),
        (0, None, 0),
    ] {
        let (vectors, read) = search(cutoff, dates);
        assert_eq!(vectors, summaries * CHUNKS, "{cutoff} {dates:?}");
        let Some(read) = read else { continue };
        let scored = vectors as u64 * vector_bytes;
        // The rest are the index and the rows without their vectors. All
        // vectors together are 11 MB.
        assert!(
            (scored..scored + 1_500_000).contains(&read),
            "{cutoff} {dates:?}: read {read} bytes for {scored} bytes of scored vectors"
        );
    }
}

/// The bytes this thread has read, on Linux; no other system counts them.
fn bytes_read() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
    let read = io.lines().find_map(|line| line.strip_prefix("rchar: "));
    Some(read.expect("rchar").trim().parse().unwrap())
}

/// A store with several projects, models, chats and harnesses, summaries
/// that overlap, messages without a time or with one that may belong to
/// another message, and summaries without messages:
/// every cutoff and date range gives the hits, order and scores that
/// filtering after the read gave.
#[test]
fn chunk_search_matches_the_reference_on_a_mixed_store() {
    const PROJECTS: [&str; 3] = ["mixed-a", "mixed-b", "mixed-c"];
    const MODELS: [&str; 2] = [MODEL, "other-model"];
    const CHATS: [(&str, &str); 3] = [("one", "broca"), ("two", "broca"), ("three", "mock")];
    const DAY: i64 = 86_400_000;
    const START: i64 = 1_790_812_800_000;
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut below = |limit: i64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as i64
    };
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let tx = conn.transaction().unwrap();
    for (chat, harness) in CHATS {
        for project in &PROJECTS[..2] {
            tx.execute(
                "INSERT OR IGNORE INTO session_projects (session_id, harness, project_path, updated_at)
                 VALUES (?1, ?2, ?3, 1)",
                params![chat, harness, project],
            )
            .unwrap();
        }
        for ordinal in 1..=600 {
            if below(10) > 0 {
                tx.execute(
                    "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                     VALUES (?1, ?2, (SELECT 1 + count(*) FROM message_fts_rowid_map), ?3)",
                    params![chat, ordinal, START + ordinal * DAY / 20 + below(DAY)],
                )
                .unwrap();
            }
        }
        for sequence in 0..150 {
            let (start, end) = if below(20) == 0 {
                (0, 0)
            } else {
                let start = 1 + below(590);
                (start, start + below(10))
            };
            tx.execute(
                "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                    title, content, p1, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'the summary', nullif(?7, ''), ?8)",
                params![
                    chat,
                    harness,
                    sequence,
                    start,
                    end,
                    format!("{chat} {sequence}"),
                    if sequence % 2 == 0 { "its first tier" } else { "" },
                    START + sequence
                ],
            )
            .unwrap();
            let summary = tx.last_insert_rowid();
            for model in MODELS {
                let project = PROJECTS[below(3) as usize];
                let harness = if below(10) == 0 { "elsewhere" } else { harness };
                for window in 0..1 + below(5) {
                    // Few distinct values, so that scores tie.
                    let vector: Vec<f32> =
                        (0..QUERY.len()).map(|_| below(3) as f32 - 0.5).collect();
                    tx.execute(
                        "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id,
                            project_path, harness, window_index, start_ordinal, end_ordinal,
                            chunk_hash, model_id, dims, vector, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'hash', ?8, ?9, ?10, ?11)",
                        params![
                            summary,
                            chat,
                            project,
                            harness,
                            window,
                            start + window,
                            end + window,
                            model,
                            QUERY.len() as i64,
                            embedding::encode(&vector),
                            START + window
                        ],
                    )
                    .unwrap();
                }
            }
        }
    }
    // The first chat switched harness, and the index has not yet read its
    // messages again from the 300th on, so their times count for nothing.
    tx.execute_batch(
        "INSERT INTO chat_storage_names (session_id, harness, storage_session_id, storage_harness)
         VALUES ('one-now', 'mock', 'one', 'broca');
         INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal,
            updated_at, harness)
         VALUES ('one-now', 600, 300, 1, 'mock');",
    )
    .unwrap();
    tx.commit().unwrap();
    let mut compared = 0;
    for (chat, _) in CHATS {
        let stored = StorageId::own(chat);
        for project in PROJECTS {
            for model in MODELS {
                let semantic = Semantic {
                    chunk_model_id: model,
                    ..semantic(&QUERY)
                };
                for round in 0..40 {
                    let cutoff = [i64::MAX, 0, 1 + below(600)][(round % 3) as usize];
                    let limit = [1, 10, 1_000][(round / 3 % 3) as usize];
                    let dates = (round % 2 == 0).then(|| {
                        let from = START + below(30) * DAY;
                        DateRange {
                            from,
                            to: from + below(10) * DAY,
                        }
                    });
                    let scope = |check_harness| ChunkSession {
                        id: chat,
                        stored: Some(&stored),
                        stored_harness: None,
                        harness: None,
                        visible_summaries: &[],
                        check_harness,
                        tie: None,
                    };
                    let expected = search_chunks_collecting_reference(
                        &conn,
                        scope(false),
                        project,
                        limit,
                        cutoff,
                        dates,
                        semantic,
                    );
                    compared += expected.len();
                    compare_hits(
                        search_chunks(
                            &conn,
                            chat,
                            Some(&stored),
                            project,
                            limit,
                            cutoff,
                            dates,
                            semantic,
                        ),
                        expected,
                    );
                    compare_hits(
                        search_chunks_in_project(
                            &conn,
                            chat,
                            Some(&stored),
                            project,
                            limit,
                            dates,
                            semantic,
                            None,
                        ),
                        search_chunks_collecting_reference(
                            &conn,
                            scope(true),
                            project,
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
    assert!(compared > 2_000, "only {compared} hits compared");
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
                stored_harness: None,
                harness: None,
                visible_summaries: &[],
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

// Score after collecting every vector. Filter dates from the message
// timestamps in memory, independently of the streaming SQL query.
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
        Vec<u8>,
        (i64, i64),
        Option<String>,
        i64,
    );
    let read = || -> rusqlite::Result<Vec<Row>> {
        let mut statement = conn.prepare_cached(
            "SELECT e.compartment_id, c.title, c.start_message, c.end_message,
                    e.vector, e.start_ordinal, e.end_ordinal,
                    CASE WHEN c.start_message=0 AND c.end_message=0
                          THEN COALESCE(NULLIF(trim(c.p1),''),c.content) END, e.window_index
               FROM compartment_chunk_embeddings e
               JOIN compartments c ON c.id = e.compartment_id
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
                    (row.get(5)?, row.get(6)?),
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )?;
        rows.collect()
    };
    let through = session
        .stored
        .filter(|_| dates.is_some())
        .map_or(i64::MAX, |stored| {
            crate::storage_name::rows_through_id(conn, stored).unwrap()
        });
    let mut best: BTreeMap<i64, ChunkHit> = BTreeMap::new();
    let times: BTreeMap<i64, i64> = if let Some(stored) = session.stored.filter(|_| dates.is_some())
    {
        conn.prepare(
            "SELECT message_ordinal, message_time_ms FROM message_fts_rowid_map
                      WHERE session_id = ?1 AND message_time_ms > 0",
        )
        .unwrap()
        .query_map([stored], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    } else {
        BTreeMap::new()
    };
    for (id, title, start, end, blob, window, snippet, index) in read().unwrap_or_default() {
        if end > cutoff {
            continue;
        }
        if let Some(dates) = dates {
            let mut inside = times.range(start..=end);
            let Some((_, first)) = inside.next() else {
                continue;
            };
            let last = inside.next_back().map_or(first, |(_, last)| last);
            if end > through || *first > dates.to || *last < dates.from {
                continue;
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
                    message_window: index != crate::chunk_embedding::SUMMARY_WINDOW as i64,
                    score,
                    match_type: "semantic",
                    snippet,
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

/// A vector of another length or with a cut last number says nothing about
/// the query, also when its first numbers match.
#[test]
fn a_vector_of_another_length_scores_nothing() {
    let query = [0.6f32, 0.8, 0.0];
    let bytes =
        |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
    let same = bytes(&query);
    assert!(chunk_similarity(&query, 1.0, &same) > 0.999);
    assert_eq!(chunk_similarity(&query, 1.0, &bytes(&query[..2])), 0.0);
    assert_eq!(
        chunk_similarity(&query, 1.0, &bytes(&[0.6, 0.8, 0.0, 0.0])),
        0.0
    );
    assert_eq!(
        chunk_similarity(&query, 1.0, &[same, vec![0]].concat()),
        0.0
    );
}
