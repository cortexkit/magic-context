//! The indexer asks once per write transaction whether it may write for a
//! chat: a local move or a retire may hold it. These tests pin the retire's
//! half of that question.

use std::cell::RefCell;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::Connection;

use crate::search::messages::{index, test_support::read_hold};
use mc_db::local_moves::LocalMoveHold;

const GONE: &str = "ses_retired_index";
const LIVE: &str = "ses_live_index";

fn messages(count: u64) -> Vec<Entry> {
    (1..=count)
        .map(|i| {
            Entry::new(
                i,
                format!("m{i}"),
                Role::User,
                i,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("a secret answer {i}").into(),
                    },
                )],
            )
        })
        .collect()
}

thread_local! {
    /// The statements of each write transaction, in order.
    static TRANSACTIONS: RefCell<Vec<Vec<String>>> = const { RefCell::new(Vec::new()) };
}

fn trace(conn: &mut Connection) {
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            let TraceEvent::Stmt(stmt, _) = event else {
                return;
            };
            let sql = stmt.sql().split_whitespace().collect::<Vec<_>>().join(" ");
            TRANSACTIONS.with_borrow_mut(|transactions| {
                if sql == "BEGIN IMMEDIATE" {
                    transactions.push(Vec::new());
                } else if let Some(current) = transactions.last_mut() {
                    current.push(sql);
                }
            });
        }),
    )
    .unwrap();
}

fn count(conn: &Connection, sql: &str, session: &str) -> i64 {
    conn.query_row(sql, [session], |row| row.get(0)).unwrap()
}

fn fenced_writes(conn: &Connection) -> i64 {
    count(
        conn,
        "SELECT COALESCE(SUM(fenced_writes), 0) FROM retire_chats WHERE session = ?1",
        GONE,
    )
}

/// While a retire deletes a chat, the indexer's write transaction for it
/// asks once, before any write, writes none of the chat's rows, and keeps
/// only the count of the refused write; the look before the transaction
/// counts nothing. Another chat is indexed as before, with the retire's
/// question asked once per transaction, not once per message.
#[test]
fn the_indexer_asks_the_retire_once_per_write_transaction_and_writes_nothing_for_a_chat_being_deleted(
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let mut conn = Connection::open(&path).unwrap();
    assert!(crate::retire::rows::begin_delete(&conn, GONE, "agent-1", 5).unwrap());

    // The look before a transaction: the answer, and no write.
    let changes = conn.total_changes();
    assert_eq!(
        read_hold(&conn, "mock", GONE).unwrap(),
        Some(LocalMoveHold::Retired)
    );
    assert_eq!(read_hold(&conn, "mock", LIVE).unwrap(), None);
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(fenced_writes(&conn), 0);

    trace(&mut conn);
    index(&mut conn, "mock", GONE, &messages(201)).unwrap();
    let gone = TRANSACTIONS.with_borrow_mut(std::mem::take);
    for table in [
        "message_history_source",
        "message_history_index",
        "message_fts_rowid_map",
    ] {
        assert_eq!(
            count(
                &conn,
                &format!("SELECT count(*) FROM {table} WHERE session_id = ?1"),
                GONE
            ),
            0,
            "{table}"
        );
    }
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM message_history_fts WHERE session_id = ?1",
            GONE
        ),
        0
    );
    // One transaction, stopped at its first question, which counted it.
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert_eq!(gone[0].len(), 3, "{gone:?}");
    assert!(gone[0][0].contains("sqlite_schema"), "{gone:?}");
    assert!(gone[0][1].starts_with("UPDATE retire_chats"), "{gone:?}");
    assert_eq!(gone[0][2], "COMMIT", "{gone:?}");
    assert_eq!(fenced_writes(&conn), 1);

    index(&mut conn, "mock", LIVE, &messages(201)).unwrap();
    let live = TRANSACTIONS.with_borrow_mut(std::mem::take);
    assert_eq!(live.len(), 2, "two batches of at most 200 messages");
    for statements in &live {
        let retire = statements
            .iter()
            .filter(|sql| sql.contains("retire_chats") || sql.contains("sqlite_schema"))
            .count();
        assert_eq!(retire, 2, "{statements:?}");
        assert!(
            statements[0].contains("sqlite_schema") && statements[1].contains("retire_chats"),
            "the retire is asked before anything is written: {statements:?}"
        );
    }
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM message_history_fts WHERE session_id = ?1",
            LIVE
        ),
        201
    );
    assert_eq!(fenced_writes(&conn), 1);
}

/// Statements and lock hold per indexer write transaction, three ways: no
/// retire since start, a retire's fence standing for another chat, and the
/// chat itself being deleted. Run alone (it sets the process-wide flag that
/// says whether a fence may stand):
/// `cargo test -p mc-module --lib --release -- --ignored --nocapture --test-threads=1 indexer_write_transaction_cost_with_and_without_a_retire`
#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture --test-threads=1"]
fn indexer_write_transaction_cost_with_and_without_a_retire() {
    use std::time::{Duration, Instant};
    thread_local! {
        static HOLDS: RefCell<(Option<Instant>, Vec<Duration>)> = const { RefCell::new((None, Vec::new())) };
    }
    const BATCHES: u64 = 200;
    for mode in [
        "no retire since start",
        "fence standing, other chat",
        "chat being deleted",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let mut conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        let session = match mode {
            "no retire since start" => {
                crate::retire::fence::retire_seen(false);
                LIVE
            }
            "fence standing, other chat" => {
                assert!(crate::retire::rows::begin_delete(&conn, GONE, "agent-1", 5).unwrap());
                LIVE
            }
            _ => {
                assert!(crate::retire::rows::begin_delete(&conn, GONE, "agent-1", 5).unwrap());
                GONE
            }
        };
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(|event: TraceEvent<'_>| match event {
                TraceEvent::Stmt(stmt, _) => {
                    let sql = stmt.sql().split_whitespace().collect::<Vec<_>>().join(" ");
                    TRANSACTIONS.with_borrow_mut(|transactions| {
                        if sql == "BEGIN IMMEDIATE" {
                            transactions.push(Vec::new());
                        } else if let Some(current) = transactions.last_mut() {
                            current.push(sql);
                        }
                    });
                }
                TraceEvent::Profile(stmt, _) => {
                    let sql = stmt.sql().trim().to_owned();
                    HOLDS.with_borrow_mut(|(begun, holds)| {
                        if sql == "BEGIN IMMEDIATE" {
                            *begun = Some(Instant::now());
                        } else if sql == "COMMIT" || sql == "ROLLBACK" {
                            if let Some(begun) = begun.take() {
                                holds.push(begun.elapsed());
                            }
                        }
                    });
                }
                _ => (),
            }),
        )
        .unwrap();
        let entries = messages(200 * BATCHES);
        let wal_before = std::fs::metadata(dir.path().join("context.db-wal"))
            .map(|meta| meta.len())
            .unwrap_or(0);
        let recorder = crate::search_write_timing::record();
        index(&mut conn, "mock", session, &entries).unwrap();
        let mut timed: Vec<_> = recorder
            .take()
            .into_iter()
            .map(|sample| sample.held)
            .collect();
        drop(recorder);
        timed.sort();
        let wal_after = std::fs::metadata(dir.path().join("context.db-wal"))
            .map(|meta| meta.len())
            .unwrap_or(0);
        let transactions = TRANSACTIONS.with_borrow_mut(std::mem::take);
        let (_, mut holds) = HOLDS.with_borrow_mut(std::mem::take);
        holds.sort();
        let statements = transactions.first().map_or(0, Vec::len);
        let retire = transactions.first().map_or(0, |first| {
            first
                .iter()
                .filter(|sql| sql.contains("retire_chats") || sql.contains("sqlite_schema"))
                .count()
        });
        let moves = transactions.first().map_or(0, |first| {
            first
                .iter()
                .filter(|sql| sql.starts_with("SELECT value FROM schema_migrations_meta"))
                .count()
        });
        let median = holds.get(holds.len() / 2).copied().unwrap_or_default();
        let longest = holds.last().copied().unwrap_or_default();
        let clock_median = timed.get(timed.len() / 2).copied().unwrap_or_default();
        let clock_max = timed.last().copied().unwrap_or_default();
        eprintln!(
            "INDEXER-RETIRE-COST mode={mode:?} transactions={} statements_first_tx={statements} retire_statements_per_tx={retire} move_reads_per_tx={moves} begin_to_commit_median={median:?} begin_to_commit_max={longest:?} indexer_clock_median={clock_median:?} indexer_clock_max={clock_max:?} wal_bytes_written={}",
            transactions.len(),
            wal_after.saturating_sub(wal_before),
        );
    }
}
