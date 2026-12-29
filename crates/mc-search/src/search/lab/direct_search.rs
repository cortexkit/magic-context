//! The history search as it was before its parts were kept between searches:
//! every call indexes the person's messages again, reads every summary, and
//! asks the message index once per chat. The tests compare the two.

use super::people::{clean, PERSON_ROWS_SQL};
use super::*;

pub(super) fn people(source: &Connection, history: &History) -> Result<Connection, String> {
    let mut index = Connection::open_in_memory().map_err(show)?;
    // Match the persistent message index's tokenizer and use the ordinary
    // message search against this projection, so its lexical fusion stays shared.
    index.execute_batch("CREATE VIRTUAL TABLE message_history_fts USING fts5(
        session_id UNINDEXED, message_ordinal UNINDEXED, message_id UNINDEXED,
        role, content, tokenize='porter unicode61');
        CREATE TABLE message_fts_rowid_map (
            session_id TEXT NOT NULL, message_ordinal INTEGER NOT NULL,
            fts_rowid INTEGER NOT NULL, message_time_ms INTEGER,
            PRIMARY KEY(session_id, message_ordinal, fts_rowid));
        CREATE TABLE message_history_index (session_id TEXT PRIMARY KEY, last_indexed_ordinal INTEGER,
            dirty_floor_ordinal INTEGER);").map_err(show)?;
    let tx = index.transaction().map_err(show)?;
    // The projection keeps each row's stored id, so one storage name
    // finds a chat's messages here and in the store it was taken from.
    let sessions: Vec<_> = history
        .sessions
        .iter()
        .filter(|s| !s.ambiguous)
        .filter_map(|s| s.stored.as_ref())
        .collect();
    for session in sessions.iter().map(|name| name.chat()) {
        let progress: Option<(i64, i64)> = source
            .query_row(
                "SELECT last_indexed_ordinal, dirty_floor_ordinal FROM message_history_index WHERE session_id = ?1",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(show)?;
        // The search over this projection leaves out the rows of a
        // switched chat from the dirty mark on, as it does in the store.
        let (watermark, dirty) = progress.unwrap_or_default();
        tx.execute(
            "INSERT INTO message_history_index VALUES (?1, ?2, ?3)",
            params![session, watermark, dirty],
        )
        .map_err(show)?;
    }
    if !sessions.is_empty() {
        let mut statement = source.prepare(PERSON_ROWS_SQL).map_err(show)?;
        let selected = serde_json::to_string(
            &sessions
                .iter()
                .map(|name| name.session())
                .collect::<Vec<_>>(),
        )
        .expect("session IDs serialize");
        let mut source_rows = statement.query([selected]).map_err(show)?;
        let mut insert = tx.prepare("INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
            VALUES (?1, ?2, ?3, ?4, 'user', ?5)").map_err(show)?;
        let mut map = tx
            .prepare("INSERT INTO message_fts_rowid_map VALUES (?1, ?2, ?3, ?4)")
            .map_err(show)?;
        while let Some(row) = source_rows.next().map_err(show)? {
            let session: String = row.get(1).map_err(show)?;
            let content: String = row.get(4).map_err(show)?;
            let content = clean(&content);
            if content.is_empty() {
                continue;
            }
            let rowid: i64 = row.get(0).map_err(show)?;
            let number: i64 = row.get(2).map_err(show)?;
            let id: String = row.get(3).map_err(show)?;
            let time: Option<i64> = row.get(5).map_err(show)?;
            insert
                .execute(params![
                    rowid,
                    session,
                    number,
                    id,
                    crate::cjk::cjk_split(&content).as_ref()
                ])
                .map_err(show)?;
            map.execute(params![session, number, rowid, time])
                .map_err(show)?;
        }
    }
    tx.commit().map_err(show)?;
    Ok(index)
}

pub(super) fn find(
    history: &History,
    conn: &Connection,
    person_index: &Connection,
    wanted: &Search<'_>,
    coverage: &mut messages::Coverage,
) -> Result<Found, String> {
    let mut found = Found {
        skipped: history.scope.skipped,
        ..Found::default()
    };
    let raw = &wanted.messages;
    let summary_query = SummaryQuery {
        query: raw.text,
        limit: raw.limit,
        dates: raw.dates,
        semantic: wanted.semantic,
        excerpt_chars: history.excerpt_chars,
    };
    for session in &history.sessions {
        if session.ambiguous {
            found.skipped += 1;
        } else if !wanted.summaries_only {
            found.people.extend(raw_hits(
                person_index,
                session,
                raw,
                &messages::Reach::Mapped,
                LabRole::Person,
            )?);
            if let Some(name) = session.stored.as_ref().filter(|_| wanted.include_agent) {
                let reach = messages::reach(conn, coverage, name, raw.dates);
                found
                    .agents
                    .extend(raw_hits(conn, session, raw, &reach, LabRole::Agent)?);
            }
        }
        found.summaries.extend(summary_hits(
            conn,
            &history.project,
            session,
            &summary_query,
        )?);
    }
    Ok(found)
}

fn raw_hits(
    conn: &Connection,
    session: &HistorySession,
    query: &messages::Query<'_>,
    reach: &messages::Reach,
    role: LabRole,
) -> Result<Vec<Evidence>, String> {
    let Some(name) = &session.stored else {
        return Ok(Vec::new());
    };
    let list = messages::search_at_with_role(
        conn,
        name,
        query,
        &[query.limit],
        i64::MAX,
        true,
        reach,
        Some(role),
    )
    .pop()
    .unwrap_or_default();
    let mut details = conn.prepare_cached("SELECT m.message_time_ms, f.content FROM message_fts_rowid_map m
        JOIN message_history_fts f ON f.rowid = m.fts_rowid
        WHERE m.session_id = ?1 AND m.message_ordinal = ?2 AND f.session_id = ?1 AND f.message_id = ?3").map_err(show)?;
    list.into_iter()
        .enumerate()
        .map(|(rank, hit)| {
            let (time, content): (Option<i64>, String) = details
                .query_row(params![name.id(), hit.number, hit.message_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()
                .map_err(show)?
                .unwrap_or_else(|| (None, hit.content.clone()));
            let content = crate::cjk::original(&content);
            Ok(Evidence {
                date: EvidenceDate::Instant(time),
                headline: Some(text::preview(content.lines().next().unwrap_or(""))),
                order: hit.number,
                rank: contribution(rank),
                rerank_score: None,
                missing: None,
                session: Some(session.id.clone()),
                stored: Some(name.id().clone()),
                hit: Hit::Message(hit),
            })
        })
        .collect()
}
struct SummaryQuery<'a> {
    query: &'a str,
    limit: usize,
    dates: Option<messages::DateRange>,
    semantic: Option<sources::Semantic<'a>>,
    excerpt_chars: usize,
}

fn summary_hits(
    conn: &Connection,
    project: &str,
    session: &HistorySession,
    query: &SummaryQuery<'_>,
) -> Result<Vec<Evidence>, String> {
    let SummaryQuery {
        limit,
        dates,
        semantic,
        ..
    } = *query;
    if dates.is_some() && session.times.0.is_empty() {
        return Ok(Vec::new());
    }
    let (words, excluded) = lexical_summaries(conn, project, session, query)?;
    let meaning = semantic.map_or_else(Vec::new, |semantic| {
        sources::search_chunks_in_project(
            conn,
            &session.id,
            session.stored.as_ref().map(StorageName::id),
            project,
            limit + excluded,
            None,
            semantic,
            None,
        )
        .into_iter()
        .filter(|hit| session.times.matches(hit.start, hit.end, dates))
        .take(limit)
        .collect()
    });
    let mut fused = BTreeMap::<_, (sources::ChunkHit, f64)>::new();
    for lane in [meaning, words] {
        for (rank, hit) in lane.into_iter().enumerate() {
            let weight = contribution(rank);
            let slot = fused.entry(hit.compartment_id);
            match slot {
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let (prior, score) = slot.get_mut();
                    *score += weight;
                    prior.snippet = hit.snippet;
                    prior.match_type = "lexical+semantic";
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((hit, weight));
                }
            }
        }
    }
    Ok(fused
        .into_values()
        .map(|(hit, rank)| Evidence {
            date: EvidenceDate::Range(session.times.range(hit.start, hit.end)),
            headline: None,
            order: hit.start,
            rank,
            rerank_score: None,
            missing: hit.snippet.is_none().then_some(Missing::Opening),
            hit: Hit::Chunk(hit),
            session: Some(session.id.clone()),
            stored: None,
        })
        .collect())
}

fn lexical_summaries(
    conn: &Connection,
    project: &str,
    session: &HistorySession,
    wanted: &SummaryQuery<'_>,
) -> Result<(Vec<sources::ChunkHit>, usize), String> {
    let SummaryQuery {
        query,
        limit,
        dates,
        excerpt_chars,
        ..
    } = *wanted;
    // Compartments have an index by session and are much fewer than raw
    // messages. Stream only the selected session's summaries, keeping top hits.
    let mut statement = conn
        .prepare_cached(
            "SELECT c.id, c.title, c.start_message, c.end_message, c.content, c.p1
               FROM compartments c
               JOIN session_projects p ON p.session_id = c.session_id AND p.harness = c.harness
              WHERE c.session_id = ?1 AND p.project_path = ?2",
        )
        .map_err(show)?;
    let mut rows = statement
        .query(params![session.id, project])
        .map_err(show)?;
    let mut hits: Vec<sources::ChunkHit> = Vec::new();
    let mut excluded = 0;
    while let Some(row) = rows.next().map_err(show)? {
        let (start, end) = (row.get(2).map_err(show)?, row.get(3).map_err(show)?);
        if !session.times.matches(start, end, dates) {
            excluded += 1;
            continue;
        }
        let title: String = row.get(1).map_err(show)?;
        let content: String = row.get(4).map_err(show)?;
        let detail: Option<String> = row.get(5).map_err(show)?;
        let (score, matched) = [
            title.as_str(),
            content.as_str(),
            detail.as_deref().unwrap_or(""),
        ]
        .into_iter()
        .map(|candidate| (text::keyword_relevance(query, candidate), candidate))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .expect("summary text");
        if score <= 0.0 {
            continue;
        }
        let snippet = Some(text::matched_snippet(matched, query, excerpt_chars));
        hits.push(sources::ChunkHit {
            compartment_id: row.get(0).map_err(show)?,
            title,
            start,
            end,
            window: (start, end),
            message_window: false,
            score,
            match_type: "lexical",
            snippet,
        });
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(a.start.cmp(&b.start))
                .then(a.compartment_id.cmp(&b.compartment_id))
        });
        hits.truncate(limit);
    }
    Ok((hits, excluded))
}
