//! Lexical history hits sourced from summaries, not from their messages.

use std::sync::LazyLock;

use rusqlite::{params, Connection};

use super::{messages::DateRange, sources::ChunkHit, text, Scope, StorageName};
use crate::context_migrations::summary_search_123 as schema;

pub(super) fn statement() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(query_sql);
    &SQL
}

fn query_sql() -> String {
    let chat = schema::SCOPE.replace("%h", "?1").replace("%s", "?2");
    let body = schema::body("c");
    let clean_slate = crate::preset::HistorySource::is_clean_slate("c");
    format!(
        "SELECT c.id, c.title, c.start_message, c.end_message,
                CASE WHEN c.start_message=0 AND c.end_message=0 THEN {body} END
           FROM compartments_fts
          CROSS JOIN compartments c ON c.id = compartments_fts.rowid
           LEFT JOIN message_fts_rowid_map start_map
             ON ?7 IS NOT NULL AND start_map.session_id = ?5
            AND start_map.message_ordinal = c.start_message
           LEFT JOIN message_fts_rowid_map end_map
             ON ?7 IS NOT NULL AND end_map.session_id = ?5
            AND end_map.message_ordinal = c.end_message
          WHERE compartments_fts MATCH ('chat : ' || {chat} || ' AND {{title body}} : (' || ?3 || ')')
            AND c.harness = ?1 AND c.session_id = ?2 AND NOT {clean_slate}
            AND c.sequence NOT IN (SELECT value FROM json_each(?4))
            AND c.end_message <= ?6
            AND (?7 IS NULL OR (start_map.message_time_ms <= ?8 AND end_map.message_time_ms >= ?7))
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
        let visible: Vec<i64> = scope
            .visible_summaries
            .into_iter()
            .flat_map(|items| items.iter())
            .filter(|item| item.tier == 1)
            .filter_map(|item| item.compartment_id.parse().ok())
            .collect();
        let visible = serde_json::to_string(&visible).expect("summary sequences serialize");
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

#[cfg(test)]
#[path = "summary_words_measurement.rs"]
mod measurement;
#[cfg(test)]
#[path = "summary_words_tests.rs"]
mod tests;
