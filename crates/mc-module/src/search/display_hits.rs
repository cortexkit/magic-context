use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use crate::{
    tool_facts::{items::SearchResult, Facts},
    tool_views::{
        detail::{
            Cut, HitMetadata, MatchGroup, MatchHow, MatchLine, MatchSpan, MessageRange,
            SearchDetail, SearchHit, SearchLocator,
        },
        record::{Effect, Outcome, Search},
        summary::SearchAction,
    },
};

use super::{chunk_excerpt, text::word_regex, Diagnostics, Hit};

pub(super) fn observe(
    query: &str,
    hits: &[Hit],
    shown: usize,
    diagnostics: &Diagnostics,
    by_ids: bool,
    matches: Option<&HashMap<String, MatchHow>>,
) -> SearchResult {
    let terms = if by_ids || shown == 0 {
        HashSet::new()
    } else {
        word_regex()
            .find_iter(query)
            .map(|word| word.as_str().to_lowercase())
            .collect()
    };
    let detail_limit = shown.min(200);
    let detail = SearchDetail::new(
        hits[..detail_limit]
            .iter()
            .map(|hit| {
                project(
                    hit,
                    &terms,
                    by_ids,
                    matches
                        .and_then(|m| m.get(&super::rerank::key(hit)))
                        .copied(),
                )
            })
            .collect(),
        (shown > detail_limit).then(|| Cut::new(Some((shown - detail_limit) as u64), None)),
    );
    Facts::new(
        Outcome::Success,
        Some(SearchAction::Search),
        Some(Effect::None),
        crate::tool_facts::count(shown),
        Search {
            shown: i64::try_from(shown).ok(),
            total: i64::try_from(hits.len()).ok(),
            hidden_visible: crate::tool_facts::count(diagnostics.suppressed_visible.len()),
        },
        detail,
    )
}

fn how(kind: &str) -> Option<MatchHow> {
    match kind {
        "fts" => Some(MatchHow::Words),
        "semantic" => Some(MatchHow::Meaning),
        "hybrid" => Some(MatchHow::Both),
        _ => None,
    }
}

fn date(at: i64) -> Option<String> {
    (at > 0)
        .then(|| chrono::DateTime::from_timestamp_millis(at))
        .flatten()
        .map(|time| time.to_rfc3339())
}

fn project(
    hit: &Hit,
    terms: &HashSet<String>,
    by_ids: bool,
    reranked: Option<MatchHow>,
) -> SearchHit {
    let (locator, title, excerpt, mut matched, date, marker) = match hit {
        Hit::Memory(hit) => (
            SearchLocator::Memory {
                id: hit.id.to_string(),
            },
            format!("Memory {}", hit.id),
            Cow::Borrowed(hit.content.as_str()),
            how(hit.match_type),
            date(hit.created_at),
            0,
        ),
        Hit::Note(hit) => (
            SearchLocator::Note {
                id: hit.id.to_string(),
            },
            format!("Note {}", hit.id),
            Cow::Borrowed(hit.content.as_str()),
            // This lane only returns exact substrings and matching words.
            Some(MatchHow::Words),
            date(hit.created_at),
            0,
        ),
        Hit::Primer(hit) => (
            SearchLocator::Primer {
                id: hit.id.to_string(),
            },
            format!("Primer {}", hit.id),
            Cow::Borrowed(hit.content.as_str()),
            how(hit.match_type),
            hit.created_at.and_then(date),
            0,
        ),
        Hit::Message(hit) => (
            SearchLocator::Message(MessageRange {
                first_message: (hit.number - 3).max(1),
                last_message: hit.number + 3,
            }),
            format!("Message {}", hit.number),
            Cow::Borrowed(hit.content.as_str()),
            // A raw message enters this search lane only via FTS.
            Some(MatchHow::Words),
            hit.date.and_then(date),
            0,
        ),
        Hit::Chunk(hit) => (
            SearchLocator::Chunk {
                title: hit.title.clone(),
                range: (!hit.detached()).then_some(MessageRange {
                    first_message: hit.start,
                    last_message: hit.end,
                }),
            },
            "History summary".to_owned(),
            chunk_excerpt(hit),
            how(hit.match_type),
            hit.date.and_then(date),
            if !hit.detached() && hit.snippet.is_some() {
                "Snippet: ".len()
            } else {
                0
            },
        ),
        Hit::Commit(hit) => (
            SearchLocator::Commit {
                hash: hit.short_sha.clone(),
                subject: hit.subject.clone(),
            },
            format!("Commit {}", hit.short_sha),
            Cow::Borrowed(hit.content.as_str()),
            how(hit.match_type),
            date(hit.committed_at),
            0,
        ),
    };
    if by_ids {
        matched = None;
    } else if reranked.is_some() {
        matched = reranked;
    }
    let spans = if matches!(matched, Some(MatchHow::Words | MatchHow::Both)) {
        literal_spans(&excerpt, terms, marker)
    } else {
        Vec::new()
    };
    SearchHit {
        hit: HitMetadata {
            locator,
            score: hit.score().is_finite().then(|| hit.score()),
            date,
        },
        group: MatchGroup {
            title,
            subtitle: None,
            open: None,
            lines: vec![MatchLine {
                n: None,
                text: excerpt.into_owned(),
                spans,
                how: matched,
            }],
        },
    }
}

fn literal_spans(excerpt: &str, terms: &HashSet<String>, marker: usize) -> Vec<MatchSpan> {
    if terms.is_empty() || excerpt.contains(crate::neutral::OMITTED_PART_LABEL) {
        // A recovery annotation is not search evidence. Leave annotated
        // excerpts unmarked rather than guessing which words came from it.
        return Vec::new();
    }
    word_regex()
        .find_iter(&excerpt[marker..])
        .filter_map(|word| {
            let start = marker + word.start();
            let end = marker + word.end();
            // A word touching an ellipsis may be only the surviving piece of
            // a clipped word. Offsets come from the emitted string, not a fold.
            (!excerpt[..start].ends_with('…')
                && !excerpt[end..].starts_with('…')
                && terms.contains(&word.as_str().to_lowercase()))
            .then_some(MatchSpan { start, end })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{self, sources::ChunkHit, Prepared};

    #[test]
    fn reranked_detail_uses_the_served_pair_and_only_literal_utf8_spans() {
        use crate::search::sources::{MemoryHit, MemoryLevel};

        let hit = |id, text: &str, match_type| {
            Hit::Memory(MemoryHit {
                id,
                level: MemoryLevel::Project,
                category: "CONSTRAINTS".into(),
                content: text.into(),
                hint_content: "not served".into(),
                score: 0.8,
                match_type,
                created_at: 1700000000000,
            })
        };
        let first = hit(11, "Initial result", "semantic");
        let second = hit(12, "🦀 café beside …café", "fts");
        let pool = vec![first.clone(), second];
        let mut prepared = Prepared {
            query: "café".into(),
            hits: vec![first],
            pool,
            texts: vec![],
            limit: 1,
            diagnostics: Diagnostics::default(),
            matches: Some(HashMap::from([("memory:12".into(), MatchHow::Both)])),
            reordered: false,
        };
        prepared.reorder(&[0.1, 0.9]);
        let mut projected = None;
        let reply = search::render_observed(
            None,
            &search::Scope {
                harness: "mock",
                session: "session",
                project: None,
                workspace: None,
                agent: None,
                memory_reader: Default::default(),
                cutoff: i64::MAX,
                visible_messages: None,
                seen: &Default::default(),
                memory_enabled: true,
                git_commits_enabled: false,
                git_repository: None,
                semantic: None,
            },
            prepared,
            "",
            Some(&mut projected),
        );
        let (record, detail) = projected.unwrap().into_record(1);
        let record = serde_json::to_value(record).unwrap();
        let detail = serde_json::to_value(detail.unwrap()).unwrap();
        assert_eq!(record["shown"], 1);
        assert_eq!(detail["hits"][0]["locator"]["id"], "12");
        assert_eq!(detail["hits"][0]["score"], 0.8);
        let line = &detail["groups"][0]["lines"][0];
        assert!(reply
            .lines()
            .any(|text| text == line["text"].as_str().unwrap()));
        assert_eq!(line["how"], "both");
        assert_eq!(line["spans"], serde_json::json!([{"start":5, "end":10}]));
        assert!(!detail.to_string().contains("not served"));
    }

    #[test]
    fn detached_summary_keeps_its_excerpt_without_inventing_a_range() {
        let hit = Hit::Chunk(ChunkHit {
            compartment_id: 7,
            title: "Earlier summary".into(),
            start: 0,
            end: 0,
            window: (0, 0),
            score: 0.9,
            match_type: "semantic",
            snippet: Some("Previously indexed excerpt".into()),
            date: None,
        });
        let result = observe("indexed", &[hit], 1, &Diagnostics::default(), false, None);
        let detail = serde_json::to_value(result.detail.unwrap()).unwrap();
        let locator = &detail["hits"][0]["locator"];
        assert_eq!(locator, &serde_json::json!({"title":"Earlier summary"}));
        let line = &detail["groups"][0]["lines"][0];
        assert_eq!(line["text"], "Previously indexed excerpt");
        assert_eq!(line["how"], "meaning");
        assert!(line.get("spans").is_none());
    }

    fn dated_reply_preserves_hits(
        conn: &rusqlite::Connection,
        source: &str,
        write_fractional_date: impl FnOnce(),
    ) {
        let scope = search::Scope {
            harness: "mock",
            session: "session",
            project: Some("project"),
            workspace: None,
            agent: None,
            memory_reader: Default::default(),
            cutoff: i64::MAX,
            visible_messages: None,
            seen: &Default::default(),
            memory_enabled: true,
            git_commits_enabled: false,
            git_repository: None,
            semantic: None,
        };
        let input = serde_json::json!({
            "query": "timeproof", "sources": [source],
            "from": "2023-11-14", "to": "2023-11-15",
        });
        let render = || {
            let prepared = search::prepare(
                conn,
                &mut search::messages::Coverage::default(),
                &scope,
                &input,
                None,
            )
            .unwrap();
            let mut observed = None;
            let reply = search::render_observed(None, &scope, prepared, "", Some(&mut observed));
            (
                reply,
                serde_json::to_value(observed.unwrap().detail).unwrap(),
            )
        };
        let (expected_reply, mut expected_detail) = render();
        assert!(
            expected_reply.contains("Found 2 results"),
            "{expected_reply}"
        );
        assert_eq!(
            expected_detail["hits"][0]["date"],
            "2023-11-14T22:13:20+00:00"
        );
        assert_eq!(
            expected_detail["hits"][1]["date"],
            "2023-11-14T22:13:20.001+00:00"
        );
        expected_detail["hits"][1]
            .as_object_mut()
            .unwrap()
            .remove("date");
        write_fractional_date();
        let (reply, detail) = render();
        assert_eq!(
            reply, expected_reply,
            "{source} candidates must survive a fractional timestamp"
        );
        assert_eq!(detail, expected_detail);
    }

    #[test]
    fn fractional_display_date_keeps_the_ranked_primer_hits() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute_batch("INSERT INTO primers (id, project_path, question, answer, created_at, updated_at) VALUES
            (1, 'project', 'timeproof alpha', 'One', 1700000000000, 1700000000000),
            (2, 'project', 'timeproof bravo', 'Two', 1700000000001, 1700000000001);").unwrap();
        dated_reply_preserves_hits(&conn, "primer", || {
            conn.execute(
                "UPDATE primers SET created_at = 1700000000001.5 WHERE id = 2",
                [],
            )
            .unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT typeof(created_at) FROM primers WHERE id = 2",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
                "real"
            );
        });
    }

    #[test]
    fn fractional_display_date_keeps_the_ranked_message_hits() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute_batch("INSERT INTO message_history_fts (rowid, session_id, message_ordinal, message_id, role, content) VALUES
            (1, 'session', 1, 'first', 'assistant', 'timeproof alpha'),
            (2, 'session', 2, 'second', 'assistant', 'timeproof bravo');
            INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms) VALUES
            ('session', 1, 1, 1700000000000), ('session', 2, 2, 1700000000001);").unwrap();
        dated_reply_preserves_hits(&conn, "message", || {
            conn.execute("UPDATE message_fts_rowid_map SET message_time_ms = 1700000000001.5 WHERE fts_rowid = 2", []).unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT typeof(message_time_ms) FROM message_fts_rowid_map WHERE fts_rowid = 2",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
                "real"
            );
        });
    }
}
