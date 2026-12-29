//! Lexical history hits sourced from summaries, not from their messages.

use std::sync::LazyLock;

use rusqlite::{params, Connection};

use super::{messages::DateRange, sources::ChunkHit, text, Hit, Scope, StorageName};
use crate::context_migrations::summary_search_123 as schema;

pub(super) fn statement() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(query_sql);
    &SQL
}

/// A summary's date bounds come from the nearest timed messages *inside*
/// its range. A neighboring message cannot date a summary with no times.
/// Both callers cap the summary's end at the last usable indexed ordinal.
pub(super) fn date_overlap(storage_harness: &str) -> String {
    let nearest = |order| {
        format!(
            "(SELECT map.message_time_ms FROM message_fts_rowid_map map
               WHERE map.session_id = ?5
                 AND map.message_ordinal BETWEEN c.start_message AND c.end_message
                 AND map.message_time_ms > 0
                 AND NOT EXISTS (SELECT 1 FROM message_history_source src
                       WHERE src.session_id = map.session_id
                         AND src.message_ordinal = map.message_ordinal
                         AND src.harness <> COALESCE({storage_harness}, c.harness))
               ORDER BY map.message_ordinal {order} LIMIT 1)"
        )
    };
    format!(
        "(?7 IS NULL OR ({} <= ?8 AND {} >= ?7))",
        nearest("ASC"),
        nearest("DESC")
    )
}

fn query_sql() -> String {
    let chat = schema::SCOPE.replace("%h", "?1").replace("%s", "?2");
    let body = schema::body("c");
    let clean_slate = crate::preset::HistorySource::is_clean_slate("c");
    let overlap = date_overlap("?10");
    format!(
        "SELECT c.id, c.title, c.start_message, c.end_message,
                CASE WHEN c.start_message=0 AND c.end_message=0 THEN {body} END
           FROM compartments_fts
          CROSS JOIN compartments c ON c.id = compartments_fts.rowid
          WHERE compartments_fts MATCH ('chat : ' || {chat} || ' AND {{title body}} : (' || ?3 || ')')
            AND c.harness = ?1 AND c.session_id = ?2 AND NOT {clean_slate}
            AND c.sequence NOT IN (SELECT value FROM json_each(?4))
            AND c.end_message <= ?6
            AND {overlap}
          ORDER BY bm25(compartments_fts, 1.0, 1.0, 0.0), c.start_message, c.id LIMIT ?9",
    )
}

pub(super) fn search(
    conn: &Connection,
    scope: &Scope,
    name: Option<&StorageName>,
    query: &str,
    dates: Option<DateRange>,
    limit: usize,
) -> Vec<ChunkHit> {
    let run = || -> rusqlite::Result<Vec<ChunkHit>> {
        let through = match name.filter(|_| dates.is_some()) {
            Some(name) => crate::storage_name::rows_through(conn, name)?,
            None => i64::MAX,
        };
        let visible =
            serde_json::to_string(&scope.visible_summaries).expect("summary sequences serialize");
        let mut stmt = conn.prepare_cached(statement())?;
        let mut read = |terms: String| -> rusqlite::Result<Vec<ChunkHit>> {
            if terms.is_empty() {
                return Ok(Vec::new());
            }
            let rows = stmt.query_map(
                params![
                    scope.harness,
                    scope.session,
                    terms,
                    visible,
                    name.map(StorageName::id),
                    scope.cutoff.min(through),
                    dates.map(|d| d.from),
                    dates.map(|d| d.to),
                    limit as i64,
                    name.map(StorageName::harness),
                ],
                |row| {
                    let start = row.get(2)?;
                    let end = row.get(3)?;
                    Ok(ChunkHit {
                        compartment_id: row.get(0)?,
                        title: row.get(1)?,
                        start,
                        end,
                        window: (start, end),
                        score: 0.0,
                        match_type: "fts",
                        snippet: row.get(4)?,
                    })
                },
            )?;
            rows.enumerate()
                .map(|(rank, row)| {
                    let mut hit = row?;
                    hit.score = 1.0 / (rank as f64 + 1.0);
                    Ok(hit)
                })
                .collect()
        };
        let strict = read(text::sanitize_fts_query(query))?;
        if strict.is_empty() {
            read(text::relaxed_fts_query(query))
        } else {
            Ok(strict)
        }
    };
    run().unwrap_or_default()
}

pub(super) fn candidate_summary(
    conn: &Connection,
    id: i64,
    session: &str,
) -> Option<(String, String)> {
    conn.prepare_cached(&format!(
        "SELECT c.title, {} FROM compartments AS c WHERE c.id = ?1 AND c.session_id = ?2",
        schema::body("c"),
    ))
    .ok()?
    .query_row(params![id, session], |row| Ok((row.get(0)?, row.get(1)?)))
    .ok()
}

/// How much of a summary a hit shows, in UTF-16 code units: about 150 tokens,
/// enough to tell whether the summary holds the answer without expanding it.
const PASSAGE_LIMIT: usize = 600;

/// Give every summary hit that no message speaks for the passage of its own
/// text that covers the most words of the query, or the start of the text when
/// it was found by meaning alone. The title by itself doesn't tell the agent
/// whether the answer is in there. A hit whose text can't be read keeps its
/// title.
pub(super) fn add_passages(conn: &Connection, session: &str, query: &str, hits: &mut [Hit]) {
    for hit in hits {
        let Hit::Chunk(chunk) = hit else { continue };
        if chunk.snippet.is_some() {
            continue;
        }
        let Some((_, body)) = candidate_summary(conn, chunk.compartment_id, session) else {
            continue;
        };
        let matched = text::matched_snippet(&body, query, PASSAGE_LIMIT);
        let passage = if matched.is_empty() {
            text::preview_within(&body, PASSAGE_LIMIT)
        } else {
            matched
        };
        chunk.snippet = (!passage.is_empty()).then_some(passage);
    }
}

#[cfg(test)]
#[path = "summary_words_measurement.rs"]
mod measurement;
#[cfg(test)]
#[path = "summary_words_tests.rs"]
mod tests;
