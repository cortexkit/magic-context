//! What a round's look for holders and its decision transaction cost on a
//! large store. A measurement: run in release with `--ignored --nocapture`.

use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::fixture_tests::{seed_messages, store, GONE, HARNESS};
use crate::retire::deciding::{mark, ToMark};
use crate::retire::holders::{harness_tables, table_harnesses};

/// A head of 200,000 tags and 50,000 searchable messages among 30,000
/// recorded chats and 40 other chats with rows of their own; then the look
/// for its holders (plain reads, table by table) and the decision
/// transaction for it alone and for it with 19 other chats of the round.
#[test]
#[ignore = "large-store measurement: run by name with --ignored --nocapture"]
fn the_decision_transaction_on_a_large_store_holds_the_lock_briefly() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
         INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         SELECT ?1, ?2, 'msg-' || i, 'message', i, 100 FROM n",
        rusqlite::params![GONE, HARNESS],
    )
    .unwrap();
    seed_messages(&conn, GONE, HARNESS, 50_000);
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
         INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         SELECT 'thalamus', 'pi', 'ses-' || i, 'agent-' || (i % 40), 'head', 1 FROM n",
        [],
    )
    .unwrap();
    for n in 0..40 {
        super::fixture_tests::seed_session(&conn, &format!("ses-other-{n}"), HARNESS, 50);
    }
    // The look: every table that carries a harness, read without a write
    // transaction, a page at a time where the chat id has no index.
    let started = Instant::now();
    let mut longest = (Duration::ZERO, String::new());
    let tables = harness_tables(&conn).unwrap();
    for table in &tables {
        let at = Instant::now();
        table_harnesses(&conn, table, GONE).unwrap();
        if at.elapsed() > longest.0 {
            longest = (at.elapsed(), table.clone());
        }
    }
    let look = started.elapsed();
    let chats = |count: usize| -> Vec<ToMark> {
        (0..count)
            .map(|n| ToMark {
                session: if n == 0 {
                    GONE.to_owned()
                } else {
                    format!("ses-other-{n}")
                },
                agent: "agent-retired".into(),
                named: ["agent-retired".to_owned()].into(),
                holders: vec![("thalamus".into(), HARNESS.into())],
            })
            .collect()
    };
    let one = timed(&mut conn, chats(1));
    // Each decision leaves its chats `deleting`; start the second from a
    // store that has decided nothing.
    conn.execute("DELETE FROM retire_chats", []).unwrap();
    let twenty = timed(&mut conn, chats(20));
    eprintln!(
        "DECISION-COST look for holders: {look:?} over {} tables (longest {:?} in {}); decision transaction: {one:?} for one chat, {twenty:?} for twenty (mover's window {:?})",
        tables.len(),
        longest.0,
        longest.1,
        crate::move_batches::write_window()
    );
}

fn timed(conn: &mut Connection, chats: Vec<ToMark>) -> Duration {
    let started = Instant::now();
    mark(conn, chats, &[], Some(0), 1).unwrap();
    started.elapsed()
}
