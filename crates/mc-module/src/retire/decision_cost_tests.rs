//! What a round's look for holders and its decision transaction cost on a
//! large store. A measurement: run in release with `--ignored --nocapture`.

use std::time::{Duration, Instant};

use rusqlite::Connection;

use super::fixture_tests::{everything, seed_messages, store, AGENT, GONE, HARNESS};
use super::support_tests::{nothing_listed, opened, HostEvent, TestHost};
use crate::retire::deciding::{mark, Due, ToMark, DECISION_CHATS};
use crate::retire::holders::{harness_tables, table_harnesses, Holders};
use crate::retire::{delete, rows, Done, Retire};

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
    let marked = mark(conn, chats, &[], Some(0), 1).unwrap();
    let elapsed = started.elapsed();
    assert!(marked.iter().all(|(_, done)| *done == Done::Deleted));
    elapsed
}

/// A v114 fixture with searchable messages, their rowid map, memories and
/// stamps at the scale of a heavily used store. None of the search rows
/// belong to the chats being decided.
fn real_size(conn: &mut Connection) {
    let tx = conn.transaction().unwrap();
    tx.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 30000)
         INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         SELECT 'runner', 'pi', printf('ses-%05d', i), 'agent-1', 'head', 1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 52000)
         INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
              source_session_id, source_agent_id, first_seen_at, created_at, updated_at, last_seen_at)
         SELECT 'project', 'project', 'naming', 'naming', 'memory ' || i, 'hash-' || i,
              printf('ses-%05d', 5001 + (i % 25000)), 'agent-1', 1, 1, 1, 1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000000)
         INSERT INTO message_history_fts (rowid, session_id, message_ordinal, message_id, role, content)
         SELECT i, printf('ses-%05d', 5001 + (i-1)/80), (i-1)%80, 'msg-' || i, 'user',
              'A searchable message from another chat ' || i FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 2000000)
         INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
         SELECT printf('ses-%05d', 5001 + (i-1)/80), (i-1)%80, i FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000)
         INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         SELECT printf('ses-%05d', i), 'pi', 'msg-' || i, 'message', 1, 100 FROM n;",
    )
    .unwrap();
    tx.commit().unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
}

fn decision_statements(conn: &mut Connection) {
    let tx = conn.transaction().unwrap();
    let session = "ses-00001";
    let refs = vec!["runner/pi/ses-00001".to_owned()];
    let entries = [
        "stamps",
        "unfinished_plans",
        "begin_delete",
        "record_discards",
        "leave_stored",
        "create_fence (already standing)",
        "missing_fence (already standing)",
    ];
    let mut elapsed = [Duration::ZERO; 7];
    for i in 0..515 {
        let started = Instant::now();
        rows::stamps(&tx, session).unwrap();
        elapsed[0] += started.elapsed();
        let started = Instant::now();
        rows::unfinished_plans(&tx, session).unwrap();
        elapsed[1] += started.elapsed();
        let started = Instant::now();
        rows::begin_delete(&tx, session, AGENT, i).unwrap();
        elapsed[2] += started.elapsed();
        let started = Instant::now();
        rows::record_discards(&tx, session, &refs).unwrap();
        elapsed[3] += started.elapsed();
        let started = Instant::now();
        rows::leave_stored(&tx, "ses-05001", AGENT, "move_unfinished", i).unwrap();
        elapsed[4] += started.elapsed();
        let started = Instant::now();
        crate::context_migrations::retire_114::create_fence(&tx).unwrap();
        elapsed[5] += started.elapsed();
        let started = Instant::now();
        assert!(crate::context_migrations::retire_114::missing_fence(&tx)
            .unwrap()
            .is_empty());
        elapsed[6] += started.elapsed();
        tx.execute("DELETE FROM retire_chats", []).unwrap();
    }
    tx.rollback().unwrap();
    for (name, elapsed) in entries.into_iter().zip(elapsed) {
        eprintln!("DECISION-STATEMENT {name}: {:?} per chat", elapsed / 515);
    }
}

#[test]
#[ignore = "real-size fixture measurement: run in release by name with --ignored --nocapture"]
fn real_size_decision_and_delete_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL")
        .unwrap();
    real_size(&mut conn);
    decision_statements(&mut conn);
    let limit = std::env::var("MC_RETIRE_DECISION_MEASURE_LIMIT")
        .ok()
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(DECISION_CHATS);
    for count in [515, 5_000] {
        let mut chats = (1..=count).map(|i| ToMark {
            session: format!("ses-{i:05}"),
            agent: AGENT.into(),
            named: [AGENT.to_owned()].into(),
            holders: vec![("runner".into(), HARNESS.into())],
        });
        let started = Instant::now();
        let (mut longest, mut writes) = (Duration::ZERO, 0);
        loop {
            let batch: Vec<_> = chats.by_ref().take(limit).collect();
            if batch.is_empty() {
                break;
            }
            longest = longest.max(timed(&mut conn, batch));
            writes += 1;
        }
        eprintln!("DECISION-ROUND {count} chats in {writes} transactions: longest {longest:?}, total {:?}", started.elapsed());

        // Roll the fixture back to its starting state between round sizes.
        // The separate delete timings use the same targets on both code versions.
        let started = Instant::now();
        for i in 1..=count {
            let session = format!("ses-{i:05}");
            delete::delete_session(&mut conn, everything(HARNESS, &session)).unwrap();
            rows::finish_delete(&conn, &session, 1).unwrap();
            assert_eq!(
                rows::decided(&conn, &session).unwrap().unwrap().0,
                "deleted"
            );
        }
        let remaining: i64 = conn
            .query_row("SELECT count(*) FROM tags", [], |row| row.get(0))
            .unwrap();
        let search: i64 = conn
            .query_row("SELECT count(*) FROM message_fts_rowid_map", [], |row| {
                row.get(0)
            })
            .unwrap();
        eprintln!(
            "DECISION-DELETE {count} chats: {:?}, {} tags deleted, {search} search mappings kept",
            started.elapsed(),
            5000 - remaining
        );
        assert_eq!(remaining, 5000 - count);
        assert_eq!(search, 2_000_000);
        conn.execute("DELETE FROM retire_chats", []).unwrap();
        crate::context_migrations::retire_114::drop_fence(&conn).unwrap();
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             SELECT printf('ses-%05d', i), 'pi', 'msg-' || i, 'message', 1, 100 FROM n",
            [count],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
    }
}

/// Time the production decision phase, including its second look at the
/// session store, but not the initial context scan or the actual deletes.
#[tokio::test]
#[ignore = "real-size fixture measurement: run in release by name with --ignored --nocapture"]
async fn real_size_decisions_including_second_holder_look() {
    for count in [515, 5_000] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL")
            .unwrap();
        real_size(&mut conn);
        let host = std::sync::Arc::new(TestHost::new(conn, dir.path()));
        Connection::open(dir.path().join("sessions.db"))
            .unwrap()
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 30000)
             INSERT INTO memory_contexts(runner, harness, session, context)
             SELECT 'runner', 'pi', printf('ses-%05d', i), '{}' FROM n;",
            )
            .unwrap();
        let checked = (1..=count)
            .map(|id| {
                let session = format!("ses-{id:05}");
                assert!(host.gate.try_hold_deciding(&session));
                let entry = opened(AGENT, AGENT, HARNESS, &session);
                (
                    Due {
                        session,
                        agent: AGENT.into(),
                        first: vec![entry.clone()],
                        second: vec![entry],
                    },
                    Holders {
                        context: [HARNESS.to_owned()].into(),
                        ..Holders::default()
                    },
                )
            })
            .collect();
        *host.events.lock().unwrap() = Some(Vec::new());
        let retire = Retire::new(nothing_listed(), std::sync::Arc::clone(&host));
        let started = Instant::now();
        let records = retire.move_record_snapshot().await.unwrap();
        let (marked, waiting) = retire.mark_batches(checked, 0, records).await;
        let phase = started.elapsed();
        assert!(!waiting);
        assert_eq!(marked.len(), count);
        let events = host.events.lock().unwrap().take().unwrap();
        let writes: Vec<Duration> = events
            .iter()
            .filter_map(|event| match event {
                HostEvent::Writer(elapsed) => Some(*elapsed),
                _ => None,
            })
            .collect();
        assert_eq!(writes.len(), count.div_ceil(DECISION_CHATS));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, HostEvent::Holders(_)))
                .count(),
            count
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, HostEvent::Imports))
                .count(),
            writes.len()
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, HostEvent::UnknownSessionTables))
                .count(),
            writes.len()
        );
        assert_eq!(
            rows::deleting(&host.conn.lock().unwrap()).unwrap().len(),
            count
        );
        eprintln!(
            "DECISION-WITH-READS {count} chats in {} transactions: longest {:?}, writes {:?}, whole decision phase {phase:?}",
            writes.len(), writes.iter().max().unwrap(), writes.iter().sum::<Duration>(),
        );
    }
}
