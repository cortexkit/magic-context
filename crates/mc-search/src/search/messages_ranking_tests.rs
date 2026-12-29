//! The message lane ranks matches by numbers alone and reads the text of the
//! messages it returns, and it counts the messages the model still sees
//! without visiting the rest of the chat. These tests compare its answers
//! with the statements it ran before, which are kept below, and count the
//! stored rows it reads.

use super::reach_tests::{reads_during, row_loads_during};
use super::*;

const LONG: &str = "long";
const MESSAGES: i64 = 1_800;
/// Map entries of the long chat that name a row with an entry of its own.
const STALE: i64 = 80;
const HINT: &str = "<ctx-search-hint> Your memory may contain 1 related fragment: - privateaardvark… </ctx-search-hint>";
const WORDS: [&str; 10] = [
    "alpha",
    "beta",
    "gamma",
    "store",
    "embed",
    "parser",
    "cache",
    "summary",
    "quoted",
    "汇总残差",
];
const QUERIES: [&str; 7] = [
    "alpha beta",
    // No message has both words, so the query is relaxed.
    "alpha nonexistentword",
    "how does the store embed the parser",
    // Adds literal probes.
    "upkeep_store_4 cache",
    // Old hints hold these words, and few messages hold them outside one.
    "privateaardvark",
    "privateaardvark fragment upkeep_store_7",
    "汇总残差",
];

struct Writer<'a> {
    conn: &'a Connection,
    seed: u64,
}

impl Writer<'_> {
    fn below(&mut self, limit: u64) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed % limit
    }

    fn message(&mut self, chat: &str, number: i64) {
        let count = 4 + self.below(12);
        let mut words: Vec<String> = (0..count)
            .map(|_| WORDS[self.below(WORDS.len() as u64) as usize].to_owned())
            .collect();
        words.push(format!("upkeep_store_{}", number % 9));
        if self.below(90) == 0 {
            words.push("privateaardvark".into());
        }
        if self.below(15) == 0 {
            words.push(HINT.into());
        }
        let role = if self.below(3) == 0 {
            "assistant"
        } else {
            "user"
        };
        self.conn
            .prepare_cached(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .unwrap()
            .execute(params![
                chat,
                number,
                format!("{chat}-{number}"),
                role,
                crate::cjk::cjk_split(&words.join(" "))
            ])
            .unwrap();
        let rowid = self.conn.last_insert_rowid();
        let time = (self.below(20) > 0).then_some(number * 1_000);
        self.map(chat, number, rowid, time);
    }

    fn map(&self, chat: &str, number: i64, rowid: i64, time: Option<i64>) {
        self.conn
            .prepare_cached(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .unwrap()
            .execute(params![chat, number, rowid, time])
            .unwrap();
    }
}

/// One long chat among many short ones, every row mapped, with the statistics
/// a grown store has: they say that a chat has a few messages.
fn store() -> Connection {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch("BEGIN").unwrap();
    let mut writer = Writer {
        conn: &conn,
        seed: 0x9e37_79b9_7f4a_7c15,
    };
    for number in 1..=MESSAGES {
        writer.message(LONG, number);
        if number % 2 == 0 {
            writer.message("medium", number / 2);
        }
        writer.message(&format!("short-{}", number / 6), 1 + number % 6);
    }
    let rowid_of = |chat: &str, number: i64| -> i64 {
        conn.query_row(
            "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id = ?1 AND message_ordinal = ?2",
            params![chat, number],
            |row| row.get(0),
        )
        .unwrap()
    };
    // Entries left behind by an older build: they name rows that belong to
    // another chat, to another message of the same chat, or to none.
    for number in 1..=STALE / 2 {
        writer.map(
            LONG,
            MESSAGES + number,
            rowid_of("medium", number * 7),
            None,
        );
        writer.map(
            LONG,
            MESSAGES + STALE / 2 + number,
            rowid_of(LONG, number * 11),
            None,
        );
        writer.map(LONG, MESSAGES + STALE + number, 1_000_000 + number, None);
    }
    for (chat, mark) in [(LONG, MESSAGES), ("medium", MESSAGES / 2), ("short-1", 6)] {
        conn.execute(
            "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness)
             VALUES (?1, ?2, 0, 0, 'mock')",
            params![chat, mark],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, '1')",
        [row_map::CLEANUP_DONE],
    )
    .unwrap();
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();
    conn
}

/// The ranked read as it was: it sorts whole messages. `Row` for `Row` what
/// `query_raw` has to return.
fn wide_rows(
    conn: &Connection,
    within: Within,
    fts: &str,
    page: (usize, usize),
    after: Option<AppPosition>,
) -> Vec<Row> {
    let (join, date_filter) = match within.dates {
        Some(_) => (
            "JOIN message_fts_rowid_map AS map ON map.session_id = message_history_fts.session_id
                AND map.fts_rowid = message_history_fts.rowid",
            "AND map.message_time_ms BETWEEN ?4 AND ?5",
        ),
        None => ("", ""),
    };
    let after_filter = match after {
        Some(_) => {
            "AND (bm25(message_history_fts), CAST(message_history_fts.message_ordinal AS INTEGER),
            message_history_fts.rowid) > (?7, ?8, ?9)"
        }
        None => "",
    };
    let mut values: Vec<rusqlite::types::Value> = vec![
        within.id.as_str().to_owned().into(),
        format!("content : ({fts})").into(),
        within.cutoff.into(),
        within.dates.map(|dates| dates.from).into(),
        within.dates.map(|dates| dates.to).into(),
        serde_json::to_string(&within.visible.cloned().unwrap_or_default())
            .unwrap()
            .into(),
    ];
    if let Some(after) = after {
        values.extend([after.bm25.into(), after.ordinal.into(), after.rowid.into()]);
    }
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT CAST(message_history_fts.message_ordinal AS INTEGER), message_history_fts.message_id,
                    message_history_fts.role, message_history_fts.content,
                    bm25(message_history_fts), message_history_fts.rowid
               FROM message_history_fts {join}
              WHERE {SESSION_SCREEN} message_history_fts.session_id = ?1 AND message_history_fts MATCH ?2
                AND CAST(message_history_fts.message_ordinal AS INTEGER) <= ?3 {date_filter}
                AND CAST(message_history_fts.message_ordinal AS INTEGER) NOT IN (SELECT value FROM json_each(?6))
                {after_filter}
              ORDER BY bm25(message_history_fts), CAST(message_history_fts.message_ordinal AS INTEGER) ASC,
                       message_history_fts.rowid ASC"
        ))
        .unwrap();
    let mut recheck = None;
    statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok(Row {
                number: row.get(0)?,
                message_id: row.get(1)?,
                role: row.get(2)?,
                content: crate::cjk::restore(row.get(3)?),
                bm25: row.get(4)?,
                rowid: row.get(5)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .filter_map(|mut row| {
            if row.role == "user" {
                if let Cow::Owned(cleaned) =
                    mc_base::hint_text::without_normalized_hint(&row.content)
                {
                    if !matches_projected_text(&mut recheck, &cleaned, fts).unwrap() {
                        return None;
                    }
                    row.content = cleaned;
                }
            }
            Some(row)
        })
        .skip(page.1)
        .take(page.0)
        .collect()
}

/// The count as it was, over the texts of all matches. `outside_hints` leaves
/// out the messages only an old hint matches.
fn wide_count(conn: &Connection, within: Within, fts: &str, outside_hints: bool) -> u64 {
    let (join, date_filter) = match within.dates {
        Some(_) => (
            "JOIN message_fts_rowid_map AS map ON map.session_id = message_history_fts.session_id
                AND map.fts_rowid = message_history_fts.rowid",
            "AND map.message_time_ms BETWEEN ?3 AND ?4",
        ),
        None => ("", ""),
    };
    let mut recheck = None;
    conn.prepare_cached(&format!(
        "SELECT message_history_fts.role, message_history_fts.content FROM message_history_fts {join}
          WHERE {SESSION_SCREEN} message_history_fts.session_id = ?1 AND message_history_fts MATCH ?2
            {date_filter} AND CAST(message_history_fts.message_ordinal AS INTEGER) <= ?5
            AND CAST(message_history_fts.message_ordinal AS INTEGER) NOT IN (SELECT value FROM json_each(?6))"
    ))
    .unwrap()
    .query_map(
        params![
            within.id,
            format!("content : ({fts})"),
            within.dates.map(|dates| dates.from),
            within.dates.map(|dates| dates.to),
            within.cutoff,
            serde_json::to_string(&within.visible.cloned().unwrap_or_default()).unwrap()
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .unwrap()
    .map(Result::unwrap)
    .filter(|(role, content)| {
        if !outside_hints || role != "user" {
            return true;
        }
        match mc_base::hint_text::without_normalized_hint(&crate::cjk::original(content)) {
            Cow::Owned(cleaned) => matches_projected_text(&mut recheck, &cleaned, fts).unwrap(),
            Cow::Borrowed(_) => true,
        }
    })
    .count() as u64
}

fn within<'a>(id: &'a StorageId, reach: &'a Reach) -> Within<'a> {
    Within {
        id,
        cutoff: i64::MAX,
        dates: None,
        visible: None,
        view: None,
        reach,
        lab_role: None,
    }
}

#[test]
fn ranking_by_numbers_and_one_live_count_answer_as_the_reads_of_whole_messages_did() {
    let conn = store();
    let (mut found, mut live) = (0, 0);
    for (chat, last) in [
        (LONG, MESSAGES),
        ("medium", MESSAGES / 2),
        ("short-1", 6),
        ("short-7", 6),
    ] {
        let (id, name) = (StorageId::own(chat), StorageName::own("mock", chat));
        for query in QUERIES {
            let probes = super::super::text::literal_probes(query);
            for cutoff in [i64::MAX, last - last / 6, last / 3, 0] {
                for visible in [
                    None,
                    Some((last / 2..=last).step_by(3).collect::<BTreeSet<_>>()),
                ] {
                    for dates in [
                        None,
                        Some(DateRange {
                            from: last * 200,
                            to: last * 900,
                        }),
                    ] {
                        let reach = super::reach(&conn, &mut Coverage::default(), &name, dates);
                        assert_eq!(reach, Reach::Paired);
                        let wanted = Query {
                            text: query,
                            limit: 30,
                            probes: &probes,
                            dates,
                            visible: visible.as_ref(),
                        };
                        let before = Within {
                            cutoff,
                            dates,
                            visible: visible.as_ref(),
                            view: None,
                            ..within(&id, &Reach::Mapped)
                        };
                        let expected: Vec<Vec<MessageHit>> = rank_at(
                            &wanted,
                            &[30, 75],
                            cutoff,
                            true,
                            || watermark(&conn, chat).unwrap(),
                            |fts, _| {
                                if fts.is_empty() {
                                    return ChatMatches::default();
                                }
                                ChatMatches {
                                    count: wide_count(&conn, before, fts, false),
                                    rows: wide_rows(&conn, before, fts, (rows_read(75), 0), None),
                                }
                            },
                        )
                        .into_iter()
                        .map(|ranked| ranked.into_iter().map(|row| row.into_hit(query)).collect())
                        .collect();
                        let everything = Within {
                            cutoff: i64::MAX,
                            visible: None,
                            ..before
                        };
                        let fts = sanitize_fts_query(query);
                        let seen = wide_count(&conn, everything, &fts, true)
                            - wide_count(&conn, before, &fts, true);
                        found += expected[1].len();
                        live += seen;
                        for reach in [&reach, &Reach::Mapped, &Reach::Unmapped] {
                            let case = format!(
                                "{chat} {query:?} cutoff {cutoff} {} visible {dates:?} {reach:?}",
                                visible.as_ref().map_or(0, BTreeSet::len)
                            );
                            assert_eq!(
                                search_at(&conn, &name, &wanted, &[30, 75], cutoff, true, reach),
                                expected,
                                "{case}"
                            );
                            assert_eq!(
                                count_live_matches(
                                    &conn,
                                    &id,
                                    query,
                                    cutoff,
                                    dates,
                                    visible.as_ref(),
                                    reach
                                ),
                                seen,
                                "{case}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(found > 5_000 && live > 5_000, "{found} hits, {live} live");
}

#[test]
fn a_ranked_position_continues_where_the_sort_of_whole_messages_did() {
    let conn = store();
    let id = StorageId::own(LONG);
    for query in ["alpha", "privateaardvark", "汇总残差"] {
        let fts = sanitize_fts_query(query);
        let all = wide_rows(
            &conn,
            within(&id, &Reach::Mapped),
            &fts,
            (usize::MAX, 0),
            None,
        );
        assert!(all.len() > 20, "{query}: {}", all.len());
        let (mut after, mut read) = (None, 0);
        loop {
            let page = query_raw_after(
                &conn,
                within(&id, &Reach::Paired),
                &fts,
                (97, 0),
                after,
                false,
            )
            .unwrap()
            .rows;
            let expected = wide_rows(&conn, within(&id, &Reach::Mapped), &fts, (97, 0), after);
            let keys = |rows: &[Row]| -> Vec<_> {
                rows.iter()
                    .map(|row| {
                        (
                            row.bm25.to_bits(),
                            row.number,
                            row.rowid,
                            row.content.clone(),
                        )
                    })
                    .collect()
            };
            assert_eq!(keys(&page), keys(&expected), "{query} after {read}");
            read += page.len();
            let Some(last) = page.last() else { break };
            after = Some(AppPosition {
                bm25: last.bm25,
                ordinal: last.number,
                rowid: last.rowid,
            });
        }
        assert_eq!(read, all.len(), "{query}");
    }
}

#[test]
fn a_search_reads_the_messages_it_ranks_and_those_in_view_not_every_match() {
    let mut conn = store();
    let seen = std::collections::BTreeMap::new();
    let live = 100;
    for query in ["alpha beta", "upkeep_store_4 cache"] {
        let probes = super::super::text::literal_probes(query).len();
        let id = StorageId::own(LONG);
        let matches = wide_count(
            &conn,
            within(&id, &Reach::Mapped),
            &sanitize_fts_query(query.rsplit(' ').next().unwrap()),
            false,
        );
        assert!(matches > 1_000, "{matches}");
        for (cutoff, counted) in [(MESSAGES - live, 1), (i64::MAX, 0)] {
            let input = serde_json::json!({"query": query, "sources": ["message"]});
            let search = |conn: &Connection| {
                let scope = super::super::Scope {
                    cutoff,
                    ..super::reach_tests::scope(LONG, &seen)
                };
                let prepared =
                    super::super::prepare(conn, &mut Coverage::default(), &scope, &input, None)
                        .unwrap();
                assert_eq!(prepared.results(), 10);
            };
            let loads = row_loads_during(&mut conn, search);
            // The query and each probe read three rows for each of 30 hits, and
            // the rows that two entries of the map name.
            let stale = STALE as usize;
            let most = (90 + stale) * (1 + probes) + (live as usize + stale) * counted;
            assert!(most < matches as usize, "{most} of {matches}");
            assert!(
                (30..=most).contains(&loads),
                "{query:?} read {loads} stored rows, more than {most}; one word has {matches} matches"
            );
            let (ranked, all) = reads_during(&mut conn, search);
            assert_eq!(
                (ranked, all),
                (1 + probes, 1 + probes + counted),
                "{query:?} ran {all} full-text reads"
            );
        }
    }
}

fn plan(conn: &Connection, sql: &str, values: &[&dyn rusqlite::ToSql]) -> Vec<String> {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(values, |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// With statistics that say a chat has few messages, SQLite would start from
/// the chat's map entries and run the full-text query once for each.
#[test]
fn an_analysed_store_runs_the_full_text_query_once() {
    let conn = store();
    let id = StorageId::own(LONG);
    let dates = Some(DateRange {
        from: 1_000,
        to: 1_500_000,
    });
    let matching = "content : (\"alpha\")";
    let ranked: [&dyn rusqlite::ToSql; 6] =
        [&LONG, &matching, &i64::MAX, &1_000, &1_500_000, &"[]"];
    let position = |plan: &[String], text: &str| {
        plan.iter()
            .position(|step| step.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in {plan:#?}"))
    };
    const MATCHES: &str = "SCAN message_history_fts VIRTUAL TABLE";
    for (reach, dates) in [
        (Reach::Paired, None),
        (Reach::Paired, dates),
        (Reach::Mapped, dates),
    ] {
        let within = Within {
            dates,
            ..within(&id, &reach)
        };
        let plan = plan(&conn, &ranked_sql(&within, false), &ranked);
        assert!(
            position(&plan, MATCHES)
                < position(
                    &plan,
                    "SEARCH map USING INDEX idx_message_fts_rowid_map_session_rowid (session_id=? AND fts_rowid=?)"
                ),
            "{plan:#?}"
        );
        if reach == Reach::Paired {
            position(
                &plan,
                "SEARCH entry USING COVERING INDEX idx_message_fts_rowid_map_fts_rowid (fts_rowid=?)",
            );
        }
    }
    let live: [&dyn rusqlite::ToSql; 7] = [
        &LONG,
        &matching,
        &1_000,
        &1_500_000,
        &i64::MAX,
        &1_700,
        &"[1,2]",
    ];
    for dated in [false, true] {
        let plan = plan(&conn, &live_sql(&Reach::Paired, dated, false), &live);
        let matches = position(&plan, MATCHES);
        for step in [
            "(session_id=? AND message_ordinal>? AND message_ordinal<?)",
            "(session_id=? AND message_ordinal=?)",
        ] {
            position(&plan, step);
        }
        if dated {
            assert!(
                matches < position(&plan, "SEARCH map USING INDEX"),
                "{plan:#?}"
            );
        }
    }
}
