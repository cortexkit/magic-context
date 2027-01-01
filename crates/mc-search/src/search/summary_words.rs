//! Lexical history hits sourced from summaries, not from their messages.

use std::{collections::BTreeSet, sync::LazyLock};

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
    let overlap = date_overlap("?9");
    format!(
        "WITH chat_keys(key) AS (
             SELECT {chat}
             UNION
             SELECT words_key FROM compartments
              WHERE session_id=?2 AND harness=?1 AND words_key IS NOT NULL
         )
         SELECT c.id, c.title, c.start_message, c.end_message,
                CASE WHEN c.start_message=0 AND c.end_message=0 THEN {body} END,
                c.sequence
           FROM compartments_fts
          CROSS JOIN compartments c ON c.id = compartments_fts.rowid
          WHERE compartments_fts MATCH (
                'chat : (' || (SELECT group_concat(char(34) || replace(key, char(34), char(34, 34)) || char(34), ' OR ')
                                FROM chat_keys) || ') AND {{title body}} : (' || ?3 || ')')
            AND c.harness = ?1 AND c.session_id = ?2 AND NOT {clean_slate}
            AND c.end_message <= ?6
            AND {overlap}
          ORDER BY bm25(compartments_fts, 1.0, 1.0, 0.0), c.start_message, c.id LIMIT ?4",
    )
}

/// Rank with visibility applied for results and, only when it differs, with
/// visibility ignored for deciding whether the reply should name a summary.
#[derive(Default)]
pub(super) struct SummaryRanks {
    pub(super) hits: Vec<ChunkHit>,
    pub(super) unfiltered: Option<Vec<ChunkHit>>,
    pub(super) visible: BTreeSet<i64>,
}

impl SummaryRanks {
    pub(super) fn all(&self) -> &[ChunkHit] {
        self.unfiltered.as_deref().unwrap_or(&self.hits)
    }
}

pub(super) fn search(
    conn: &Connection,
    scope: &Scope,
    name: Option<&StorageName>,
    query: &str,
    dates: Option<DateRange>,
    limit: usize,
) -> SummaryRanks {
    let run = || -> rusqlite::Result<SummaryRanks> {
        let through = match name.filter(|_| dates.is_some()) {
            Some(name) => crate::storage_name::rows_through(conn, name)?,
            None => i64::MAX,
        };
        let visible: BTreeSet<_> = scope.visible_summaries.iter().copied().collect();
        let mut stmt = conn.prepare_cached(statement())?;
        let mut read = |terms: String| -> rusqlite::Result<SummaryRanks> {
            if terms.is_empty() {
                return Ok(SummaryRanks::default());
            }
            let mut rows = stmt.query(params![
                scope.harness,
                scope.session,
                terms,
                limit.saturating_add(visible.len()) as i64,
                name.map(StorageName::id),
                scope.cutoff.min(through),
                dates.map(|d| d.from),
                dates.map(|d| d.to),
                name.map(StorageName::harness),
            ])?;
            let mut ranked = SummaryRanks::default();
            while ranked.hits.len() < limit {
                let Some(row) = rows.next()? else { break };
                let start = row.get(2)?;
                let end = row.get(3)?;
                let hit = ChunkHit {
                    compartment_id: row.get(0)?,
                    title: row.get(1)?,
                    start,
                    end,
                    window: (start, end),
                    message_window: false,
                    score: 1.0 / (ranked.hits.len() as f64 + 1.0),
                    match_type: "fts",
                    snippet: row.get(4)?,
                };
                let shown = visible.contains(&row.get::<_, i64>(5)?);
                if shown {
                    ranked.visible.insert(hit.compartment_id);
                    ranked.unfiltered.get_or_insert_with(|| ranked.hits.clone());
                }
                if let Some(all) = &mut ranked.unfiltered {
                    if all.len() < limit {
                        let score = 1.0 / (all.len() as f64 + 1.0);
                        all.push(ChunkHit {
                            score,
                            ..hit.clone()
                        });
                    }
                }
                if !shown {
                    ranked.hits.push(hit);
                }
            }
            Ok(ranked)
        };
        let mut strict = read(text::sanitize_fts_query(query))?;
        if strict.hits.is_empty() {
            let relaxed = read(text::relaxed_fts_query(query))?;
            // A visible strict match still wins in the counterfactual, but
            // must not prevent the real lane from trying the relaxed query.
            if strict.unfiltered.is_some() {
                strict.hits = relaxed.hits;
            } else {
                return Ok(relaxed);
            }
        }
        Ok(strict)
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
