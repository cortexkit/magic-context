//! The memory and commit lanes answer as they did when each read everything
//! its project has before it chose. The earlier versions are kept below as
//! they were, and both run over generated stores.

use rusqlite::trace::{TraceEvent, TraceEventCodes};

use super::*;

const PROJECT: &str = "pj-a";
const MODEL: &str = "model";
const WORDS: [&str; 9] = [
    "alpha", "beta", "gamma", "parser", "cache", "store", "zebra", "summary", "残差",
];
const DAY: i64 = 86_400_000;

/// Small numbers in a fixed order.
struct Seed(u64);

impl Seed {
    fn below(&mut self, limit: u64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit) as i64
    }

    fn text(&mut self) -> String {
        let count = 2 + self.below(7);
        (0..count)
            .map(|_| WORDS[self.below(WORDS.len() as u64) as usize])
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Few distinct values, so that scores tie; some rows have no vector and
    /// some vectors score 0.
    fn vector(&mut self) -> Option<Vec<u8>> {
        (self.below(8) > 0).then(|| {
            let values: Vec<f32> = (0..4).map(|_| self.below(3) as f32 - 1.0).collect();
            embedding::encode(&values)
        })
    }
}

fn semantic(vector: &[f32]) -> Semantic<'_> {
    Semantic {
        vector,
        model_id: MODEL,
        chunk_model_id: MODEL,
    }
}

/// The scores' bits too, which `==` on an `f64` would not tell apart.
fn bits(score: f64) -> u64 {
    score.to_bits()
}

const DATES: [Option<DateRange>; 3] = [
    None,
    Some(DateRange {
        from: 20 * DAY,
        to: 60 * DAY,
    }),
    // Nothing was written then.
    Some(DateRange {
        from: 900 * DAY,
        to: 901 * DAY,
    }),
];

/// Memories of a project, its workspace and its agent beside other owners'
/// and memories no search lists, and what the prompt shows of them: some
/// with their current text, some with an older one.
fn memories() -> (Connection, BTreeMap<i64, String>) {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let mut seed = Seed(0x2545_f491_4f6c_dd1d);
    let mut seen = BTreeMap::new();
    conn.execute_batch("BEGIN").unwrap();
    for id in 1..=900_i64 {
        let (level, owner) = [
            ("project", PROJECT),
            ("project", PROJECT),
            ("project", PROJECT),
            ("workspace", "team"),
            ("agent", "fonso"),
            ("project", "pj-b"),
            ("workspace", "other"),
        ][seed.below(7) as usize];
        let text = seed.text();
        let status =
            ["active", "active", "active", "permanent", "archived"][seed.below(5) as usize];
        let expires = [None, None, None, Some(1), Some(i64::MAX)][seed.below(5) as usize];
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, expires_at, metadata_json)
             VALUES (?1, ?2, ?3, 'swe:constraints', 'CONSTRAINTS', ?4, ?1, 0, ?5, ?6, 0, ?7, ?8, ?9)",
            params![
                id,
                level,
                owner,
                text,
                seed.below(100) * DAY,
                seed.below(5),
                status,
                expires,
                (seed.below(6) == 0).then_some(r#"{"until":{"condition":"the port lands"}}"#)
            ],
        )
        .unwrap();
        if let Some(vector) = seed.vector() {
            conn.execute(
                "INSERT INTO memory_embeddings (memory_id, embedding, model_id) VALUES (?1, ?2, ?3)",
                params![id, vector, if seed.below(9) == 0 { "other" } else { MODEL }],
            )
            .unwrap();
        }
        match seed.below(4) {
            0 => drop(seen.insert(id, text)),
            1 => drop(seen.insert(id, format!("{text} before an edit"))),
            _ => (),
        }
    }
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();
    (conn, seen)
}

#[test]
fn memories_read_once_rank_and_hide_as_memories_read_twice_did() {
    let (conn, seen) = memories();
    let reader = Default::default();
    let query_vector = [1.0, 0.0, -1.0, 0.0];
    let (mut found, mut hidden) = (0, 0);
    for (project, workspace, agent) in [
        (Some(PROJECT), None, None),
        (Some(PROJECT), Some("team"), Some("fonso")),
        (None, None, Some("fonso")),
        (Some("pj-none"), None, None),
    ] {
        let owners = MemoryOwners {
            project,
            workspace,
            agent,
            reader: &reader,
        };
        for query in ["alpha", "alpha beta", "zebra nothing", "残差", "nothing"] {
            for seen in [&seen, &BTreeMap::new()] {
                for dates in DATES {
                    for semantic in [None, Some(semantic(&query_vector))] {
                        for (limit, suppressed) in [(30, 10), (75, 25), (30, 0)] {
                            let visible: BTreeSet<i64> = searchable_memories(&conn, owners)
                                .unwrap()
                                .iter()
                                .filter(|memory| seen.get(&memory.id) == Some(&memory.content))
                                .map(|memory| memory.id)
                                .collect();
                            let mut before = Halves::default();
                            let expected = search_memories_reading_twice(
                                &conn,
                                owners,
                                query,
                                limit,
                                suppressed,
                                &visible,
                                dates,
                                semantic,
                                Some(&mut before),
                                Some(&reader),
                            );
                            let mut halves = Halves::default();
                            let answer = search_memories_with_suppression(
                                &conn,
                                owners,
                                query,
                                limit,
                                suppressed,
                                seen,
                                dates,
                                semantic,
                                Some(&mut halves),
                            );
                            assert_eq!(answer, expected, "{query} {dates:?}");
                            assert_eq!(
                                (&halves.words, &halves.meaning),
                                (&before.words, &before.meaning),
                                "{query} {dates:?}"
                            );
                            for (hit, expected) in answer.0.iter().zip(&expected.0) {
                                assert_eq!(bits(hit.score), bits(expected.score));
                            }
                            found += answer.0.len();
                            hidden += answer.1.len();
                        }
                    }
                }
            }
        }
    }
    assert!(
        found > 3_000 && hidden > 200,
        "{found} hits, {hidden} hidden"
    );
}

/// On a store with statistics too, a lookup by id reads the named memories
/// alone.
#[test]
fn named_memories_are_looked_up_by_their_key() {
    let (mut conn, _) = memories();
    let reader = Default::default();
    let owners = MemoryOwners {
        project: Some(PROJECT),
        workspace: Some("team"),
        agent: Some("fonso"),
        reader: &reader,
    };
    let rows = std::sync::Arc::new(crate::search::held_rows::HeldRows::default());
    rows.count_memories(&conn);
    let all = searchable_memories(&conn, owners).unwrap();
    assert!(all.len() > 200, "{}", all.len());
    assert_eq!(rows.read(), all.len() as u64);
    for wanted in all.chunks(5) {
        let ids: Vec<i64> = wanted.iter().map(|memory| memory.id).collect();
        rows.reset();
        let named = searchable_memories_named(&conn, owners, &ids).unwrap();
        assert_eq!(rows.read(), ids.len() as u64);
        assert_eq!(named.len(), ids.len());
        for memory in wanted {
            let found = &named[&memory.id];
            assert_eq!(
                (
                    found.preview(),
                    found.level,
                    &found.category,
                    found.created_at
                ),
                (
                    memory.preview(),
                    memory.level,
                    &memory.category,
                    memory.created_at
                )
            );
        }
    }
    let plan: Vec<String> = {
        let mut steps = Vec::new();
        thread_local! {
            static SQL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        }
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(statement, _) = event {
                    SQL.set(Some(statement.sql().into_owned()));
                }
            }),
        )
        .unwrap();
        searchable_memories_named(&conn, owners, &[1, 2]).unwrap();
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        let sql = SQL.take().unwrap();
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let mut rows = statement
            .query(params![
                PROJECT,
                "team",
                "fonso",
                0,
                reader.sql_arg(),
                "[1,2]"
            ])
            .unwrap();
        while let Some(row) = rows.next().unwrap() {
            steps.push(row.get(3).unwrap());
        }
        steps
    };
    assert!(
        plan.iter()
            .any(|step| step.starts_with("SEARCH m USING INTEGER PRIMARY KEY (rowid=?)")),
        "{plan:#?}"
    );
}

/// Commits of a project among another's: their dates, messages and vectors
/// repeat, so ranks tie and some matches have no vector.
fn commits(count: i64, always_close: bool) -> Connection {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let mut seed = Seed(0x9e37_79b9_7f4a_7c15);
    conn.execute_batch("BEGIN").unwrap();
    for number in 0..count {
        for project in [PROJECT, "pj-b"] {
            // Not in the order of the dates.
            let sha = format!("{:040x}", (number * 7_919) % 1_000_003);
            conn.execute(
                "INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, 'a', ?5, 1)",
                params![sha, project, &sha[33..], seed.text(), number / 3 * DAY / 4],
            )
            .unwrap();
            let vector = if always_close {
                Some(embedding::encode(&[1.0, 0.0, -1.0, number as f32]))
            } else {
                seed.vector()
            };
            if let Some(vector) = vector {
                conn.execute(
                    "INSERT INTO git_commit_embeddings (project_path, sha, embedding, model_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1)",
                    params![project, sha, vector, MODEL],
                )
                .unwrap();
            }
        }
    }
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();
    conn
}

#[test]
fn commits_scored_within_their_dates_rank_as_when_all_were_read() {
    let conn = commits(900, false);
    let query_vector = [1.0, 0.0, -1.0, 0.0];
    let mut found = 0;
    for project in [PROJECT, "pj-none"] {
        for query in ["alpha", "alpha beta", "ph", "残差", "nothing", " "] {
            for dates in DATES {
                for semantic in [None, Some(semantic(&query_vector))] {
                    for (limit, keep) in [(10, 10), (30, 30), (75, 75), (12, 1_000), (0, 10)] {
                        let mut before = Halves::default();
                        let mut expected = ranked_commits_reading_everything(
                            &conn,
                            project,
                            query,
                            limit,
                            dates,
                            semantic,
                            Some(&mut before),
                            None,
                        );
                        expected.truncate(keep);
                        let mut halves = Halves::default();
                        let answer = ranked_commits(
                            &conn,
                            project,
                            query,
                            limit,
                            keep,
                            dates,
                            semantic,
                            Some(&mut halves),
                            None,
                        );
                        let case = format!("{project} {query:?} {limit}/{keep} {dates:?}");
                        assert_eq!(answer, expected, "{case}");
                        for (hit, expected) in answer.iter().zip(&expected) {
                            assert_eq!(bits(hit.score), bits(expected.score), "{case}");
                        }
                        assert_eq!(
                            (&halves.words, &halves.meaning),
                            (&before.words, &before.meaning),
                            "{case}"
                        );
                        if keep == limit {
                            let alone =
                                search_commits(&conn, project, query, limit, dates, semantic, None);
                            assert_eq!(alone, expected, "{case}");
                        }
                        found += answer.len();
                    }
                }
            }
        }
    }
    assert!(found > 2_000, "{found}");
}

thread_local! {
    static MESSAGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every commit is close to the query, and still a search reads the vectors
/// its dates allow, one at a time, and the messages it may show.
#[test]
fn a_commit_search_reads_the_vectors_of_its_dates_and_the_messages_it_shows() {
    const COUNT: i64 = 2_000;
    let mut conn = commits(COUNT, true);
    let query_vector = [1.0, 0.0, -1.0, 0.0];
    let dates = DateRange {
        from: 20 * DAY,
        to: 21 * DAY - 1,
    };
    // Three commits every quarter of a day.
    for (dates, vectors) in [(None, COUNT), (Some(dates), 12)] {
        for with_halves in [false, true] {
            MESSAGES.set(0);
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_ROW,
                Some(|event: TraceEvent<'_>| {
                    if let TraceEvent::Row(statement) = event {
                        if statement.sql().contains("message") {
                            MESSAGES.set(MESSAGES.get() + 1);
                        }
                    }
                }),
            )
            .unwrap();
            let mut halves = Halves::default();
            let (hits, counts) = super::chunk_tests::counting(|| {
                search_commits(
                    &conn,
                    PROJECT,
                    "nothing",
                    30,
                    dates,
                    Some(semantic(&query_vector)),
                    with_halves.then_some(&mut halves),
                )
            });
            conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
                .unwrap();
            assert_eq!(hits.len() as i64, vectors.min(30));
            assert_eq!((counts.read, counts.peak), (vectors, 1), "{dates:?}");
            assert_eq!(MESSAGES.get(), hits.len(), "{dates:?} halves {with_halves}");
        }
    }
}

/// Stored vectors for `model_id`, keyed by the row they belong to.
fn collected_vectors<K: Ord + rusqlite::types::FromSql>(
    conn: &Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
) -> BTreeMap<K, Vec<f32>> {
    let read = || -> rusqlite::Result<BTreeMap<K, Vec<f32>>> {
        let mut statement = conn.prepare_cached(sql)?;
        let rows = statement.query_map(bindings, |row| {
            Ok((row.get::<_, K>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut found = BTreeMap::new();
        for row in rows {
            let (key, blob) = row?;
            if let Some(vector) = embedding::decode(&blob) {
                found.insert(key, vector);
            }
        }
        Ok(found)
    };
    read().unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn search_memories_reading_twice(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    query: &str,
    limit: usize,
    suppression_limit: usize,
    visible: &BTreeSet<i64>,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<MemoryHit>>,
    reader: Option<&crate::search::MemoryReader>,
) -> (Vec<MemoryHit>, Vec<(i64, MemoryLevel)>) {
    let memories: Vec<SearchMemory> = searchable_memories_inner(conn, owners, reader, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|memory| dates.is_none_or(|dates| dates.contains(memory.created_at)))
        .collect();
    if memories.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let trimmed = query.trim();
    // At most `visible.len()` rows can occupy slots meant for hidden hits.
    // Keep the original word ranks for scoring; only hidden candidates can
    // use the extra slots.
    let word_scores = |fts: &str| {
        let mut hidden = 0;
        memory_fts_ids(
            conn,
            owners,
            fts,
            dates,
            MEMORY_FTS_CANDIDATES + visible.len(),
            reader,
        )
        .into_iter()
        .enumerate()
        .filter_map(|(rank, id)| {
            let include = if visible.contains(&id) {
                rank < MEMORY_FTS_CANDIDATES
            } else {
                hidden += 1;
                hidden <= MEMORY_FTS_CANDIDATES
            };
            include.then_some((id, 1.0 / (rank as f64 + 1.0)))
        })
        .collect::<BTreeMap<_, _>>()
    };
    let mut fts = word_scores(&sanitize_fts_query(trimmed));
    if fts.keys().all(|id| visible.contains(id)) {
        let relaxed = word_scores(&relaxed_fts_query(trimmed));
        if fts.is_empty() {
            fts = relaxed;
        } else {
            fts.extend(relaxed.into_iter().filter(|(id, _)| !visible.contains(id)));
        }
    }
    let mut meaning: BTreeMap<i64, f64> = BTreeMap::new();
    if let Some(semantic) = semantic {
        let stored: BTreeMap<i64, Vec<f32>> = collected_vectors(
            conn,
            "SELECT e.memory_id, e.embedding FROM memory_embeddings e
               JOIN memories m ON m.id = e.memory_id
              WHERE m.id IN (SELECT value FROM json_each(?1)) AND e.model_id = ?2",
            params![
                serde_json::to_string(&memories.iter().map(|memory| memory.id).collect::<Vec<_>>())
                    .unwrap(),
                semantic.model_id
            ],
        );
        for memory in &memories {
            if let Some(vector) = stored.get(&memory.id) {
                meaning.insert(memory.id, embedding::similarity(semantic.vector, vector));
            }
        }
    }
    if let Some(halves) = halves {
        let half = |scores: &BTreeMap<i64, f64>, factor: f64, match_type: &'static str| {
            let hits = memories
                .iter()
                .filter(|memory| !visible.contains(&memory.id))
                .filter_map(|memory| {
                    let score = scores.get(&memory.id)? * factor;
                    (score > 0.0).then(|| MemoryHit {
                        id: memory.id,
                        level: memory.level,
                        category: memory.category.clone(),
                        content: memory.preview(),
                        hint_content: memory.content.clone(),
                        score,
                        match_type,
                    })
                })
                .collect();
            rank_half(hits, |hit| hit.score, |left, right| left.id.cmp(&right.id))
        };
        // Words alone carry the single-source penalty; meaning alone does not,
        // as in the plugin's lanes.
        halves.words = half(&fts, SINGLE_SOURCE_PENALTY, "fts");
        halves.meaning = half(&meaning, 1.0, "semantic");
    }
    let mut ranked: Vec<_> = memories
        .iter()
        .filter(|memory| suppression_limit > 0 || !visible.contains(&memory.id))
        .filter_map(|memory| {
            let (score, match_type) = hybrid(
                meaning.get(&memory.id).copied(),
                fts.get(&memory.id).copied(),
            )?;
            Some((memory, score, match_type))
        })
        .collect();
    ranked.sort_by(|(left, left_score, _), (right, right_score, _)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(Ordering::Equal)
            .then(left.id.cmp(&right.id))
    });
    // The note describes the ranks visibility hid, not every positive score.
    let suppressed = ranked
        .iter()
        .take(suppression_limit)
        .filter(|(memory, _, _)| visible.contains(&memory.id))
        .map(|(memory, _, _)| (memory.id, memory.level))
        .collect();
    // Visible candidates never take a slot from the hidden lane.
    let hits = ranked
        .into_iter()
        .filter(|(memory, _, _)| !visible.contains(&memory.id))
        .take(limit)
        .map(|(memory, score, match_type)| MemoryHit {
            id: memory.id,
            level: memory.level,
            category: memory.category.clone(),
            content: memory.preview(),
            hint_content: memory.content.clone(),
            score,
            match_type,
        })
        .collect();
    (hits, suppressed)
}

#[allow(clippy::too_many_arguments)]
fn ranked_commits_reading_everything(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<CommitHit>>,
    mut timing: Option<&mut HistorySearchTiming>,
) -> Vec<CommitHit> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let fetch = (limit * 3).max(30) as i64;
    let (from, to) = dates.map_or((i64::MIN, i64::MAX), |dates| (dates.from, dates.to));
    type Row = (String, String, String, i64);
    let words_started = timing.as_ref().map(|_| Instant::now());
    let read = |sql: &str, needle: &str| -> Vec<Row> {
        let run = || -> rusqlite::Result<Vec<Row>> {
            let mut statement = conn.prepare_cached(sql)?;
            let rows = statement.query_map(params![project, from, to, needle, fetch], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect()
        };
        run().unwrap_or_default()
    };
    let fts = sanitize_fts_query(trimmed);
    let mut rows = if fts.is_empty() {
        Vec::new()
    } else {
        read(
            "SELECT c.sha, c.short_sha, c.message, c.committed_at FROM git_commits_fts
              INNER JOIN git_commits c
                 ON c.project_path = git_commits_fts.project_path AND c.sha = git_commits_fts.sha
              WHERE c.project_path = ?1 AND c.committed_at BETWEEN ?2 AND ?3 AND git_commits_fts MATCH ?4
              ORDER BY bm25(git_commits_fts) LIMIT ?5",
            &fts,
        )
    };
    if rows.is_empty() {
        let escaped: String = trimmed
            .chars()
            .flat_map(|ch| match ch {
                '\\' | '%' | '_' => vec!['\\', ch],
                _ => vec![ch],
            })
            .collect();
        rows = read(
            "SELECT sha, short_sha, message, committed_at FROM git_commits
              WHERE project_path = ?1 AND committed_at BETWEEN ?2 AND ?3
                AND lower(message) LIKE '%' || lower(?4) || '%' ESCAPE '\\'
              ORDER BY committed_at DESC LIMIT ?5",
            &escaped,
        );
    }
    let fts_scores: BTreeMap<String, f64> = rows
        .iter()
        .enumerate()
        .map(|(rank, row)| (row.0.clone(), 1.0 / (rank as f64 + 1.0)))
        .collect();
    let mut commits: BTreeMap<String, (String, String, i64)> = rows
        .into_iter()
        .map(|(sha, short_sha, message, committed_at)| (sha, (short_sha, message, committed_at)))
        .collect();
    let mut meaning: BTreeMap<String, f64> = BTreeMap::new();
    if let (Some(timing), Some(started)) = (timing.as_deref_mut(), words_started) {
        timing.fts += started.elapsed();
        if timing.check().is_err() {
            return Vec::new();
        }
    }
    if let Some(semantic) = semantic {
        let meaning_started = timing.as_ref().map(|_| Instant::now());
        let stored: BTreeMap<String, Vec<f32>> = collected_vectors(
            conn,
            "SELECT e.sha, e.embedding FROM git_commit_embeddings e
               JOIN git_commits c ON c.project_path = e.project_path AND c.sha = e.sha
              WHERE c.project_path = ?1 AND e.model_id = ?2",
            params![project, semantic.model_id],
        );
        for (index, (sha, vector)) in stored.iter().enumerate() {
            if index.is_multiple_of(128)
                && timing
                    .as_ref()
                    .is_some_and(|timing| timing.check().is_err())
            {
                break;
            }
            let similarity = embedding::similarity(semantic.vector, vector);
            if similarity > 0.0 {
                meaning.insert(sha.clone(), similarity);
            }
        }
        // Commits found by meaning alone, read in one statement as the plugin
        // does; the date range applies to them too.
        if timing.as_ref().is_none_or(|timing| timing.check().is_ok())
            && meaning.keys().any(|sha| !commits.contains_key(sha))
        {
            let read_all = || -> rusqlite::Result<Vec<Row>> {
                let mut statement = conn.prepare_cached(
                    "SELECT sha, short_sha, message, committed_at FROM git_commits
                      WHERE project_path = ?1 AND committed_at BETWEEN ?2 AND ?3",
                )?;
                let rows = statement.query_map(params![project, from, to], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?;
                rows.collect()
            };
            for (sha, short_sha, message, committed_at) in read_all().unwrap_or_default() {
                if meaning.contains_key(&sha) && !commits.contains_key(&sha) {
                    commits.insert(sha, (short_sha, message, committed_at));
                }
            }
        }
        if let (Some(timing), Some(started)) = (timing, meaning_started) {
            timing.vector += started.elapsed();
            if timing.check().is_err() {
                return Vec::new();
            }
        }
    }
    if let Some(halves) = halves {
        let half = |scores: &BTreeMap<String, f64>, factor: f64, match_type: &'static str| {
            let hits = commits
                .iter()
                .filter_map(|(sha, (short_sha, message, committed_at))| {
                    let score = scores.get(sha)? * factor;
                    (score > 0.0).then(|| CommitHit {
                        sha: sha.clone(),
                        short_sha: short_sha.clone(),
                        committed_at: *committed_at,
                        content: preview(message),
                        score,
                        match_type,
                    })
                })
                .collect();
            rank_half(
                hits,
                |hit| hit.score,
                |left, right| right.committed_at.cmp(&left.committed_at),
            )
        };
        halves.words = half(&fts_scores, SINGLE_SOURCE_PENALTY, "fts");
        halves.meaning = half(&meaning, 1.0, "semantic");
    }
    let mut hits: Vec<CommitHit> = commits
        .into_iter()
        .filter_map(|(sha, (short_sha, message, committed_at))| {
            let (score, match_type) =
                hybrid(meaning.get(&sha).copied(), fts_scores.get(&sha).copied())?;
            Some(CommitHit {
                sha,
                short_sha,
                committed_at,
                content: preview(&message),
                score,
                match_type,
            })
        })
        .collect();
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(right.committed_at.cmp(&left.committed_at))
    });
    hits
}
