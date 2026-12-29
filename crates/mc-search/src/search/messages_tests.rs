//! The message lane gives the same results whichever way it reaches a
//! session's rows: screened by the session's rowid map, through every
//! match's session id, or not at all for a session with nothing indexed;
//! and a search at two depths gives what two searches would.

use std::cell::Cell;
use std::collections::BTreeSet;

use rusqlite::{params, Connection, OpenFlags};

use super::*;

/// A store with sessions whose rows the map covers fully, partly or not at
/// all, sharing one vocabulary so most queries match in every session.
struct Store {
    path: std::path::PathBuf,
    // Kept open so the store's WAL files stay while the test reads it.
    _db: crate::context_db::ContextDb,
    _dir: tempfile::TempDir,
}

const WORDS: [&str; 12] = [
    "alpha", "beta", "gamma", "store", "embed", "memories", "upkeep", "search", "cache", "parser",
    "quoted", "summary",
];

/// Message `ordinal` of a session, written when `mapped` with its rowid-map
/// row, as every current writer does, or without one, as rows written
/// before the map existed were.
fn write(conn: &Connection, session: &str, ordinal: i64, content: &str, mapped: bool) {
    conn.execute(
        "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
         VALUES (?1, ?2, ?3, 'user', ?4)",
        params![session, ordinal, format!("{session}-{ordinal}"), content],
    )
    .unwrap();
    if mapped {
        conn.execute(
            "INSERT OR REPLACE INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![session, ordinal, conn.last_insert_rowid(), ordinal * 1_000],
        )
        .unwrap();
    }
}

fn set_watermark(conn: &Connection, session: &str, mark: i64) {
    conn.execute(
        "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness)
         VALUES (?1, ?2, 0, 0, 'mock')",
        params![session, mark],
    )
    .unwrap();
}

#[test]
fn a_legacy_index_hit_needs_a_match_outside_the_appended_hint() {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let hint = "<ctx-search-hint> Your memory may contain 1 related fragment: - privateaardvark </ctx-search-hint> foxes… </ctx-search-hint>";
    write(
        &conn,
        "legacy",
        1,
        &format!("Examined parsers {hint}"),
        true,
    );
    write(
        &conn,
        "legacy",
        2,
        "Examined <ctx-search-hint>foxes</ctx-search-hint> by hand",
        true,
    );
    let find = |text| {
        search(
            &conn,
            &StorageName::own("mock", "legacy"),
            &Query {
                text,
                limit: 10,
                probes: &[],
                dates: None,
                visible: None,
            },
            i64::MAX,
            false,
            &Reach::Mapped,
        )
    };
    assert!(find("privateaardvark").is_empty());
    assert_eq!(
        count_live_matches(
            &conn,
            &StorageId::own("legacy"),
            "privateaardvark",
            0,
            None,
            None,
            &Reach::Mapped
        ),
        0
    );
    assert!(find("parsers foxes").is_empty());
    assert_eq!(
        find("foxes")
            .into_iter()
            .map(|hit| hit.message_id)
            .collect::<Vec<_>>(),
        ["legacy-2"]
    );
    assert_eq!(find("parser")[0].message_id, "legacy-1");
}

#[test]
fn person_facing_new_message_is_searchable_under_the_assistant_role() {
    use cortexkit_role_compaction::part::{Part, ToolPart, ToolStatus};
    use serde_json::json;

    let calls = [
        (
            "say",
            json!({"text":"The verdigris release is ready.","quote":"notsearchable"}),
        ),
        (
            "notify",
            json!({"action":"send","title":"Dispatch ready","body":"Loaded the cobalt crates."}),
        ),
        (
            "notify",
            json!({"action":"resolve","resolution":"notsearchable"}),
        ),
    ];
    let entries: Vec<_> = calls
        .into_iter()
        .enumerate()
        .map(|(i, (name, input))| {
            let ordinal = i as u64 + 1;
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                Role::Assistant,
                0,
                vec![Part::new(
                    "p",
                    PartBody::Tool(ToolPart::new("c", name, input, ToolStatus::Completed)),
                )],
            )
        })
        .collect();
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    index(&mut conn, "mock", "spoken", &entries).unwrap();
    let find = |text| {
        search(
            &conn,
            &StorageName::own("mock", "spoken"),
            &Query {
                text,
                limit: 10,
                probes: &[],
                dates: None,
                visible: None,
            },
            i64::MAX,
            false,
            &Reach::Mapped,
        )
    };
    for (query, message) in [("verdigris release", "m1"), ("dispatch cobalt", "m2")] {
        let hits = find(query);
        assert_eq!(hits.len(), 1, "{query}");
        assert_eq!(hits[0].message_id, message);
        assert_eq!(hits[0].role, "assistant");
    }
    assert!(find("notsearchable").is_empty());
}

/// A deterministic message of eight to twenty words; every message also
/// names its own number, so `upkeep_store_7` finds message 7 verbatim.
fn content(seed: &mut u64, ordinal: i64) -> String {
    let mut next = || {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as usize
    };
    let count = 8 + next() % 13;
    let mut words: Vec<String> = (0..count)
        .map(|_| WORDS[next() % WORDS.len()].to_owned())
        .collect();
    words.push(format!("upkeep_store_{}", ordinal % 9));
    words.join(" ")
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let mut seed = 7;
            // Rows of several sessions interleave, as they do in a shared store.
            for ordinal in 1..=60 {
                for (session, last, mapped_through) in [
                    ("mapped", 60, 60),
                    ("neighbour", 50, 50),
                    ("partly", 40, 25),
                    ("legacy", 30, 0),
                ] {
                    if ordinal <= last {
                        let text = content(&mut seed, ordinal);
                        write(&tx, session, ordinal, &text, ordinal <= mapped_through);
                    }
                }
            }
            // A second, unmapped row for one message: the map points at one
            // of the two only, as when a message was indexed twice before the
            // map existed.
            write(&tx, "duplicated", 1, "alpha beta store", true);
            write(&tx, "duplicated", 2, "gamma store embed", true);
            write(&tx, "duplicated", 2, "gamma store cache", false);
            for (session, mark) in [
                ("mapped", 60),
                ("neighbour", 50),
                ("partly", 40),
                ("legacy", 30),
                ("duplicated", 2),
                // Messages with no text: indexed, with no rows.
                ("textless", 4),
            ] {
                set_watermark(&tx, session, mark);
            }
            tx.commit().unwrap();
        });
        Store {
            path,
            _db: db,
            _dir: dir,
        }
    }

    fn read_only(&self) -> Connection {
        let conn =
            Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        conn
    }
}

const SESSIONS: [&str; 7] = [
    "mapped",
    "neighbour",
    "partly",
    "legacy",
    "duplicated",
    "textless",
    "fresh",
];

const QUERIES: [&str; 5] = [
    // ANDed form matches.
    "alpha beta",
    // ANDed form finds nothing, so the ORed fallback ranks.
    "alpha nonexistentword",
    // Prose, as a reranked search reads it.
    "how does the store embed memories",
    // An identifier, which adds literal probes.
    "upkeep_store_4 cache",
    // Matches nothing anywhere.
    "zzzz",
];

/// Every combination of cutoff, visibility and dates a search can carry.
fn filters() -> Vec<(i64, Option<BTreeSet<i64>>, Option<DateRange>)> {
    let mut all = Vec::new();
    for cutoff in [i64::MAX, 20] {
        for visible in [None, Some(BTreeSet::from([1, 2, 3, 15]))] {
            for dates in [
                None,
                Some(DateRange {
                    from: 5_000,
                    to: 35_000,
                }),
            ] {
                all.push((cutoff, visible.clone(), dates));
            }
        }
    }
    all
}

#[test]
fn reach_follows_the_rowid_map_coverage() {
    let store = Store::new();
    let conn = store.read_only();
    conn.execute_batch("BEGIN").unwrap();
    let mut coverage = Coverage::default();
    coverage.for_snapshot(0);
    let reached: Vec<Reach> = SESSIONS
        .iter()
        .map(|session| {
            reach(
                &conn,
                &mut coverage,
                &StorageName::own("mock", session),
                None,
            )
        })
        .collect();
    // A session with rows the map lacks is screened by those rows' rowids
    // besides its mapped ones: here, every one of them, in order.
    let partly = |session: &str, count: usize| {
        let rowids: Vec<i64> = conn
            .prepare(
                "SELECT rowid FROM message_history_fts
                  WHERE session_id = ?1
                    AND rowid NOT IN (SELECT fts_rowid FROM message_fts_rowid_map)
                  ORDER BY rowid",
            )
            .unwrap()
            .query_map([session], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rowids.len(), count, "{session}");
        Reach::Partly(rowids.into())
    };
    assert_eq!(
        reached,
        [
            Reach::Mapped,
            Reach::Mapped,
            partly("partly", 15),
            partly("legacy", 30),
            partly("duplicated", 1),
            Reach::Mapped,
            Reach::Nothing,
        ]
    );
    assert_eq!(coverage.scans(), 1);
    // A dated read joins the map anyway, so it is always screened.
    let dates = Some(DateRange { from: 0, to: 1 });
    assert_eq!(
        reach(
            &conn,
            &mut coverage,
            &StorageName::own("mock", "legacy"),
            dates
        ),
        Reach::Mapped
    );
    assert_eq!(
        reach(
            &conn,
            &mut coverage,
            &StorageName::own("mock", "fresh"),
            dates
        ),
        Reach::Nothing
    );
    conn.execute_batch("COMMIT").unwrap();
}

#[test]
fn screened_and_unscreened_reads_find_the_same_messages_in_every_session() {
    let store = Store::new();
    let conn = store.read_only();
    let mut coverage = Coverage::default();
    let mut compared = 0;
    for session in SESSIONS {
        for query in QUERIES {
            let probes = super::super::text::literal_probes(query);
            for (cutoff, visible, dates) in filters() {
                let reach = reach(
                    &conn,
                    &mut coverage,
                    &StorageName::own("mock", session),
                    dates,
                );
                let wanted = Query {
                    text: query,
                    limit: 30,
                    probes: &probes,
                    dates,
                    visible: visible.as_ref(),
                };
                for relaxed in [true, false] {
                    let screened = search_at(
                        &conn,
                        &StorageName::own("mock", session),
                        &wanted,
                        &[30, 75],
                        cutoff,
                        relaxed,
                        &reach,
                    );
                    let unscreened = search_at(
                        &conn,
                        &StorageName::own("mock", session),
                        &wanted,
                        &[30, 75],
                        cutoff,
                        relaxed,
                        &Reach::Unmapped,
                    );
                    assert_eq!(
                        screened, unscreened,
                        "{session} {query:?} cutoff {cutoff} {visible:?} {dates:?} relaxed {relaxed}"
                    );
                    compared += usize::from(!unscreened[1].is_empty());
                }
                assert_eq!(
                    count_live_matches(
                        &conn,
                        &StorageId::own(session),
                        query,
                        cutoff,
                        dates,
                        visible.as_ref(),
                        &reach
                    ),
                    count_live_matches(
                        &conn,
                        &StorageId::own(session),
                        query,
                        cutoff,
                        dates,
                        visible.as_ref(),
                        &Reach::Unmapped
                    ),
                    "{session} {query:?} cutoff {cutoff} {visible:?} {dates:?}"
                );
            }
        }
    }
    // The comparison is not vacuous: most cases found messages.
    assert!(compared > 100, "{compared}");
}

#[test]
fn one_read_at_two_depths_equals_two_searches() {
    let store = Store::new();
    let conn = store.read_only();
    let mut coverage = Coverage::default();
    for session in SESSIONS {
        for query in QUERIES {
            let probes = super::super::text::literal_probes(query);
            for (cutoff, visible, dates) in filters() {
                let reach = reach(
                    &conn,
                    &mut coverage,
                    &StorageName::own("mock", session),
                    dates,
                );
                let wanted = |limit| Query {
                    text: query,
                    limit,
                    probes: &probes,
                    dates,
                    visible: visible.as_ref(),
                };
                for (shallow, deep) in [(30, 75), (12, 75), (75, 30)] {
                    let both = search_at(
                        &conn,
                        &StorageName::own("mock", session),
                        &wanted(shallow),
                        &[shallow, deep],
                        cutoff,
                        true,
                        &reach,
                    );
                    assert_eq!(
                        both,
                        [
                            search(&conn, &StorageName::own("mock", session), &wanted(shallow), cutoff, true, &reach),
                            search(&conn, &StorageName::own("mock", session), &wanted(deep), cutoff, true, &reach),
                        ],
                        "{session} {query:?} {shallow}/{deep} cutoff {cutoff} {visible:?} {dates:?}"
                    );
                }
            }
        }
    }
}

thread_local! {
    static RANKED_READS: Cell<usize> = const { Cell::new(0) };
    static MESSAGE_READS: Cell<usize> = const { Cell::new(0) };
    static ROW_LOADS: Cell<usize> = const { Cell::new(0) };
    static NOTE_READS: Cell<usize> = const { Cell::new(0) };
}

use rusqlite::trace::{TraceEvent, TraceEventCodes};

fn count_reads(event: TraceEvent<'_>) {
    let TraceEvent::Stmt(_, sql) = event else {
        return;
    };
    if sql.contains("message_history_fts MATCH") {
        MESSAGE_READS.with(|reads| reads.set(reads.get() + 1));
    }
    if sql.contains("ORDER BY bm25(message_history_fts)") {
        RANKED_READS.with(|reads| reads.set(reads.get() + 1));
    }
    if sql.contains("ready_reason FROM notes") {
        NOTE_READS.with(|reads| reads.set(reads.get() + 1));
    }
    // FTS5's own read of one stored row, which it makes the first time a
    // query reads a column other than the rowid of a match.
    if sql.contains("'message_history_fts_content'") {
        ROW_LOADS.with(|loads| loads.set(loads.get() + 1));
    }
}

/// The ranked message reads and all message reads `work` runs on `conn`.
pub(super) fn reads_during(
    conn: &mut Connection,
    work: impl FnOnce(&Connection),
) -> (usize, usize) {
    RANKED_READS.with(|reads| reads.set(0));
    MESSAGE_READS.with(|reads| reads.set(0));
    NOTE_READS.with(|reads| reads.set(0));
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_reads))
        .unwrap();
    work(conn);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    (RANKED_READS.with(Cell::get), MESSAGE_READS.with(Cell::get))
}

/// How many stored rows of the full-text table `work` loads on `conn`.
pub(super) fn row_loads_during(conn: &mut Connection, work: impl FnOnce(&Connection)) -> usize {
    ROW_LOADS.with(|loads| loads.set(0));
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_reads))
        .unwrap();
    work(conn);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    ROW_LOADS.with(Cell::get)
}

#[test]
fn ranked_refill_loads_each_stored_match_once() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for ordinal in 1..=100 {
        write(
            &conn,
            "legacy",
            ordinal,
            "Examined parsers <ctx-search-hint> Your memory may contain 1 related fragment: - privateaardvark… </ctx-search-hint>",
            true,
        );
    }
    let within = Within {
        id: &StorageId::own("legacy"),
        cutoff: 100,
        dates: None,
        visible: None,
        view: None,
        reach: &Reach::Paired,
        lab_role: None,
    };
    let fts = sanitize_fts_query("privateaardvark");
    let loads = row_loads_during(&mut conn, |conn| {
        assert!(query_raw(conn, within, &fts, (10, 0), false)
            .rows
            .is_empty());
    });
    // Trying a query again that FTS5 can't take is no use, so it is no error.
    assert!(query_raw_after(&conn, within, "(", (10, 0), None, false)
        .unwrap()
        .rows
        .is_empty());
    assert_eq!(loads, 100, "ranked refill reread stored FTS rows");
}

/// A session with rows the map lacks is screened like a covered one: its
/// reads load the stored rows of its own matches only. Unscreened, a read
/// loads the stored row of every match in the store to learn its session,
/// which on a store of two million messages takes seconds per read.
#[test]
fn a_partly_mapped_session_loads_only_its_own_stored_rows() {
    let store = Store::new();
    let mut conn = store.read_only();
    let matches = |conn: &Connection, filter: &str| -> usize {
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM message_history_fts
                  WHERE message_history_fts MATCH 'content : (\"alpha\")' {filter}"
            ),
            [],
            |row| mc_base::storage_values::read_unsigned(row, 0),
        )
        .unwrap()
    };
    let everywhere = matches(&conn, "");
    for session in ["partly", "legacy", "duplicated"] {
        let own = matches(&conn, &format!("AND session_id = '{session}'"));
        assert!(
            own > 0 && everywhere > 2 * own,
            "{session}: {own} of {everywhere}"
        );
        conn.execute_batch("BEGIN").unwrap();
        let reach = reach(
            &conn,
            &mut Coverage::default(),
            &StorageName::own("mock", session),
            None,
        );
        // Counting the live matches loads every match it tests for its
        // session and number once.
        let loads = |conn: &mut Connection, reach: &Reach| {
            row_loads_during(conn, |conn| {
                count_live_matches(
                    conn,
                    &StorageId::own(session),
                    "alpha",
                    1,
                    None,
                    None,
                    reach,
                );
            })
        };
        assert_eq!(loads(&mut conn, &reach), own, "{session} {reach:?}");
        // The count is not vacuous: unscreened, every match in the store loads.
        assert_eq!(loads(&mut conn, &Reach::Unmapped), everywhere, "{session}");
        conn.execute_batch("COMMIT").unwrap();
    }
}

pub(super) fn scope<'a>(
    session: &'a str,
    seen: &'a std::collections::BTreeMap<i64, String>,
) -> super::super::Scope<'a> {
    super::super::Scope {
        harness: "mock",
        session,
        project: None,
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen,
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    }
}

#[test]
fn a_reranked_search_reads_the_message_lane_no_more_than_a_plain_one() {
    let store = Store::new();
    store._db.with_connection(|conn| {
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<30)
             INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             SELECT 'mapped','mock',i,2*i-1,2*i,'History','Unrelated',0 FROM n;",
        ).unwrap();
    });
    let mut conn = store.read_only();
    let seen = std::collections::BTreeMap::new();
    for (query, ranked) in [
        // The ANDed form finds messages: one ranked read.
        ("alpha beta", 1),
        // It finds none, so the ORed form is read too.
        ("alpha nonexistentword", 2),
    ] {
        let input = serde_json::json!({"query": query, "sources": ["message"]});
        let mut prepared = Vec::new();
        for pool in [None, Some(super::super::rerank::POOL)] {
            let reads = reads_during(&mut conn, |conn| {
                let mut coverage = Coverage::default();
                prepared.push(
                    super::super::prepare(
                        conn,
                        &mut coverage,
                        &scope("mapped", &seen),
                        &input,
                        pool,
                    )
                    .unwrap(),
                );
            });
            assert_eq!(reads.0, ranked, "{query:?} pool {pool:?}");
        }
        // The reranked search ranks its own results as the plain one does,
        // and has candidates for the reranker.
        assert_eq!(prepared[0].hits, prepared[1].hits, "{query:?}");
        assert!(!prepared[1].pool.is_empty(), "{query:?}");
    }
}

#[test]
fn a_busy_stretch_reads_history_and_notes_once_with_or_without_reranking() {
    let store = Store::new();
    store._db.with_connection(|conn| {
        for ordinal in (1..=25).chain([50]) {
            write(conn, "busy", ordinal, "lantern sweep", true);
        }
        set_watermark(conn, "busy", 50);
        conn.execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES ('busy','mock',1,1,25,'History','Unrelated',0);
             INSERT INTO notes(session_id,harness,anchor_ordinal,content,created_at,updated_at)
             VALUES ('busy','mock',50,'lantern sweep',1,1);",
        ).unwrap();
    });
    let mut conn = store.read_only();
    let seen = std::collections::BTreeMap::new();
    let input =
        serde_json::json!({"query": "lantern sweep", "sources": ["message", "note"], "limit": 4});
    for pool in [None, Some(super::super::rerank::POOL)] {
        let reads = reads_during(&mut conn, |conn| {
            let prepared = super::super::prepare(
                conn,
                &mut Coverage::default(),
                &scope("busy", &seen),
                &input,
                pool,
            )
            .unwrap();
            assert_eq!(prepared.results(), 3);
        });
        assert_eq!(reads, (1, 1), "pool {pool:?}");
        assert_eq!(NOTE_READS.with(Cell::get), 1, "pool {pool:?}");
    }
}

#[test]
fn a_session_with_nothing_indexed_reads_no_messages() {
    let store = Store::new();
    let mut conn = store.read_only();
    let seen = std::collections::BTreeMap::new();
    let input = serde_json::json!({"query": "how does the store embed memories"});
    let (_, fresh) = reads_during(&mut conn, |conn| {
        let mut coverage = Coverage::default();
        super::super::prepare(conn, &mut coverage, &scope("fresh", &seen), &input, None).unwrap();
    });
    assert_eq!(fresh, 0);
    // A session with rows reads them: the count above is not vacuous.
    let (_, indexed) = reads_during(&mut conn, |conn| {
        let mut coverage = Coverage::default();
        super::super::prepare(conn, &mut coverage, &scope("mapped", &seen), &input, None).unwrap();
    });
    assert!(indexed > 0);
}

#[test]
fn searches_of_one_chat_read_its_owners_once_across_connections() {
    let store = Store::new();
    let db = &store._db;
    let seen = std::collections::BTreeMap::new();
    let input = serde_json::json!({"query": "how does the store embed memories"});
    let owner_reads = || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        db.with_keeper_search_reader_until(deadline, |conn, coverage| {
            let work = crate::sql_work::SqlWork::watch(conn);
            super::super::prepare(conn, coverage, &scope("mapped", &seen), &input, None).unwrap();
            work.take()
                .running("FROM message_history_source WHERE session_id")
        })
        .unwrap()
    };
    assert_eq!(owner_reads(), 1);
    assert_eq!(owner_reads(), 0);
    db.with_search_reader(|conn, coverage| {
        coverage
            .mixed_owners(&StorageName::own("mock", "mapped"), || {
                panic!("the other connection's check was forgotten")
            })
            .unwrap();
        assert!(!super::mixed_sources(conn, &StorageName::own("mock", "mapped")).unwrap());
    });
    db.message_index.forget_owners();
    assert_eq!(owner_reads(), 1);
}

#[test]
fn an_unrelated_memory_retrieval_commit_does_not_rescan_message_coverage() {
    let store = Store::new();
    let db = &store._db;
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES ('project', 'p', 'swe:architecture', 'ARCHITECTURE', 'Memory', 'hash', 1, 1, 1, 1)", []).unwrap();
    });
    let ask = || {
        db.with_search_reader(|conn, coverage| {
            assert!(coverage.complete(conn, &StorageId::own("mapped")));
            coverage.scans()
        })
    };
    assert_eq!(ask(), 1);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET retrieval_count = retrieval_count + 1 WHERE owner_id = 'p'",
            [],
        )
        .unwrap();
    });
    assert_eq!(
        ask(),
        1,
        "the retrieval count did not change the message index"
    );
}

#[test]
fn paired_appends_keep_the_coverage_proof_and_match_a_fresh_search() {
    let store = Store::new();
    let db = &store._db;
    let ask = |session: &str| {
        db.with_search_reader(|conn, coverage| {
            (
                coverage.complete(conn, &StorageId::own(session)),
                coverage.scans(),
            )
        })
    };
    assert_eq!(ask("neighbour"), (true, 1));
    assert_eq!(ask("partly"), (false, 1));

    let mut writer =
        crate::sqlite_checkpoint::open_context(&store.path, Default::default()).unwrap();
    let entry = Entry::new(
        51,
        "neighbour-51",
        cortexkit_role_compaction::read::Role::User,
        51_000,
        vec![cortexkit_role_compaction::part::Part::new(
            "p",
            cortexkit_role_compaction::part::PartBody::Text {
                text: "alpha beta".into(),
            },
        )],
    );
    index_with_generation(
        &mut writer,
        &db.message_index,
        "mock",
        "neighbour",
        std::slice::from_ref(&entry),
    )
    .unwrap();
    assert_eq!(ask("neighbour"), (true, 1));
    db.with_search_reader(|conn, coverage| {
        let cached = screened_reach(conn, coverage, &StorageId::own("neighbour"));
        let fresh = screened_reach(conn, &mut Coverage::default(), &StorageId::own("neighbour"));
        let page = |reach| {
            app_page_with_reach(
                conn,
                &StorageId::own("neighbour"),
                "alpha beta",
                None,
                0,
                51,
                reach,
            )
            .unwrap()
            .into_iter()
            .map(|(hit, _)| hit)
            .collect::<Vec<_>>()
        };
        assert_eq!(page(&cached), page(&fresh));
        assert!(page(&cached).iter().any(|hit| hit.number == 51));
    });
    index_with_generation(
        &mut writer,
        &db.message_index,
        "mock",
        "neighbour",
        &[entry],
    )
    .unwrap();
    assert_eq!(
        ask("neighbour"),
        (true, 1),
        "a watermark-only write is not an index change"
    );
}

#[test]
fn chat_without_move_keeps_rows_with_one_local_fence_read_per_index_commit() {
    use cortexkit_role_compaction::part::{Part, PartBody};

    thread_local! {
        static FENCE_READS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            let TraceEvent::Stmt(stmt, _) = event else {
                return;
            };
            match stmt.sql().trim() {
                "BEGIN IMMEDIATE" => FENCE_READS.with_borrow_mut(|reads| reads.push(0)),
                "SELECT value FROM schema_migrations_meta WHERE key=?1" => {
                    FENCE_READS.with_borrow_mut(|reads| {
                        *reads
                            .last_mut()
                            .expect("fence read must be inside the transaction") += 1
                    });
                }
                _ => (),
            }
        }),
    )
    .unwrap();
    let messages = (1..=201)
        .map(|i| {
            Entry::new(
                i,
                format!("m{i}"),
                Role::User,
                i,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("answer {i}").into(),
                    },
                )],
            )
        })
        .collect::<Vec<_>>();
    index(&mut conn, "mock", "ordinary", &messages).unwrap();
    let reads = FENCE_READS.with_borrow_mut(std::mem::take);
    assert_eq!(reads, [1, 1]);
    let fts = conn.prepare("SELECT f.message_ordinal, f.message_id, f.content, s.harness
        FROM message_history_fts f JOIN message_fts_rowid_map m ON m.fts_rowid=f.rowid AND m.session_id=f.session_id AND m.message_ordinal=f.message_ordinal
        JOIN message_history_source s ON s.session_id=f.session_id AND s.message_id=f.message_id AND s.message_ordinal=f.message_ordinal
        WHERE f.session_id='ordinary' ORDER BY f.message_ordinal").unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    let expected = (1..=201)
        .map(|i| (i, format!("m{i}"), format!("answer {i}"), "mock".to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(fts, expected);
    assert_eq!(watermark(&conn, "ordinary").unwrap(), 201);
}

#[test]
fn an_unmapped_index_commit_invalidates_the_next_readers_coverage_proof() {
    let store = Store::new();
    let db = &store._db;
    let ask = |session: &str| {
        db.with_search_reader(|conn, coverage| {
            (
                coverage.complete(conn, &StorageId::own(session)),
                coverage.scans(),
            )
        })
    };
    let mut writer =
        crate::sqlite_checkpoint::open_context(&store.path, Default::default()).unwrap();
    assert_eq!(ask("neighbour"), (true, 1));
    // A write during this read leaves its old snapshot and proof intact.
    // The next call to with_search_reader must see the new unmapped row.
    db.with_search_reader(|conn, coverage| {
        let tx = writer.transaction().unwrap();
        write(&tx, "neighbour", 52, "alpha beta", false);
        db.message_index.commit(tx, true).unwrap();
        assert!(coverage.complete(conn, &StorageId::own("neighbour")));
        assert_eq!(coverage.scans(), 1);
    });
    assert_eq!(ask("neighbour"), (false, 2));
    // A connection that can write proves again on every read.
    let mut own = Coverage::default();
    writer.execute_batch("BEGIN").unwrap();
    assert!(own.complete(&writer, &StorageId::own("mapped")));
    assert!(own.complete(&writer, &StorageId::own("mapped")));
    writer.execute_batch("COMMIT").unwrap();
    assert_eq!(own.scans(), 2);
}
