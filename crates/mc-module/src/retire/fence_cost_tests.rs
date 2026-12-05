//! What the store's fence costs the busiest writes of a live chat: a
//! worker pass (tags, session state, kept originals), a summary publish and
//! a bulk message index, each with the fence standing (from a retire until
//! the next start) and in the steady state (no fence). A measurement: run
//! in release with `--ignored --nocapture`.

use std::time::{Duration, Instant};

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role as Speaker, SessionRef};
use rusqlite::{params, Connection};

use super::fixture_tests::{store, HARNESS};
use crate::retire::rows::{self, Role, Row};

const LIVE: &str = "ses_live";
const PASSES: usize = 400;

/// A store whose `session_agent` holds 30,000 recorded chats and the live
/// one, as a busy computer's would.
fn busy_store(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
         INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         SELECT 'thalamus-harness', 'pi', 'ses-' || i, 'agent-' || (i % 40), 'head', 1 FROM n",
        [],
    )
    .unwrap();
    rows::insert(
        &conn,
        &Row {
            session: SessionRef::new("thalamus-harness", HARNESS, LIVE),
            agent_id: "agent-live".into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    conn
}

/// The fence as it stands from a retire until the next start.
fn raise_fence(conn: &Connection) {
    crate::context_migrations::retire_114::create_fence(conn).unwrap();
}

/// One worker pass: 40 new tags with their kept originals and the chat's
/// state row rewritten, in one transaction.
fn pass(conn: &mut Connection, n: usize) {
    let tx = conn.transaction().unwrap();
    for i in 0..40 {
        let tag = (n * 40 + i) as i64;
        tx.execute(
            "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             VALUES (?1, ?2, ?3, 'message', ?4, 100)",
            params![LIVE, HARNESS, format!("m{tag}"), tag],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO source_contents (tag_id, session_id, content, created_at, harness)
             VALUES (?1, ?2, 'an original part of the chat', 1, ?3)",
            params![tag, LIVE, HARNESS],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO session_meta (session_id, harness, counter) VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO UPDATE SET counter = excluded.counter",
        params![LIVE, HARNESS, n as i64],
    )
    .unwrap();
    tx.commit().unwrap();
}

/// One summary publish: five summaries and an event each.
fn publish(conn: &mut Connection, n: usize) {
    let tx = conn.transaction().unwrap();
    for i in 0..5 {
        let sequence = (n * 5 + i) as i64;
        tx.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                 title, content, p1, p2, p3, p4, importance, created_at)
             VALUES (?1, ?2, ?3, ?3, ?3, 'a title', 'a summary', 'a', 'b', 'c', 'd', 60, 1)",
            params![LIVE, HARNESS, sequence],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO compartment_events (session_id, harness, compartment_id, kind, fields_json, created_at)
             VALUES (?1, ?2, last_insert_rowid(), 'created', '{}', 1)",
            params![LIVE, HARNESS],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn entries(from: u64, count: u64) -> Vec<Entry> {
    (from..from + count)
        .map(|n| {
            Entry::new(
                n,
                format!("m-{n}"),
                Speaker::User,
                n,
                vec![Part::new(
                    format!("p{n}"),
                    PartBody::Text {
                        text: format!("a searchable line of the chat number {n}").into(),
                    },
                )],
            )
        })
        .collect()
}

fn timed(mut run: impl FnMut(usize), times: usize) -> Duration {
    let started = Instant::now();
    for n in 0..times {
        run(n);
    }
    started.elapsed()
}

#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
fn fence_cost_on_a_live_chats_busiest_writes() {
    let mut results = Vec::new();
    for fenced in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = busy_store(dir.path());
        if fenced {
            raise_fence(&conn);
        }
        // Warm the statement caches and pages.
        pass(&mut conn, 1_000_000);
        let passes = timed(|n| pass(&mut conn, n), PASSES);
        let publishes = timed(|n| publish(&mut conn, n), PASSES);
        // The message index: 100,000 messages in pages of 1,000, as the
        // background indexer writes them.
        let index = timed(
            |n| {
                crate::search::messages::index(
                    &mut conn,
                    HARNESS,
                    LIVE,
                    &entries(n as u64 * 1000 + 1, 1000),
                )
                .unwrap();
            },
            100,
        );
        results.push((fenced, passes, publishes, index));
    }
    let (_, pf, uf, xf) = results[0];
    let (_, pn, un, xn) = results[1];
    let per = |d: Duration, n: usize| d.as_secs_f64() * 1e3 / n as f64;
    eprintln!(
        "FENCE-COST worker pass (40 tags + 40 originals + state): {:.4} ms with the fence, {:.4} ms steady state, added {:.4} ms per pass; rows/s {:.0} vs {:.0}",
        per(pf, PASSES),
        per(pn, PASSES),
        per(pf, PASSES) - per(pn, PASSES),
        81.0 * PASSES as f64 / pf.as_secs_f64(),
        81.0 * PASSES as f64 / pn.as_secs_f64(),
    );
    eprintln!(
        "FENCE-COST summary publish (5 summaries + events): {:.4} ms with the fence, {:.4} ms steady state, added {:.4} ms per publish",
        per(uf, PASSES),
        per(un, PASSES),
        per(uf, PASSES) - per(un, PASSES),
    );
    eprintln!(
        "FENCE-COST bulk message index (100,000 messages): {:?} with the fence, {:?} steady state, {:+.2}%; messages/s {:.0} vs {:.0}",
        xf,
        xn,
        (xf.as_secs_f64() / xn.as_secs_f64() - 1.0) * 100.0,
        100_000.0 / xf.as_secs_f64(),
        100_000.0 / xn.as_secs_f64(),
    );
    // Where the standing cost of the bulk index lies: the fence with the
    // triggers on the three tables the indexer writes dropped, then each of
    // them alone.
    for kept in [
        None,
        Some("message_fts_rowid_map"),
        Some("message_history_source"),
        Some("message_history_index"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = busy_store(dir.path());
        raise_fence(&conn);
        for table in [
            "message_fts_rowid_map",
            "message_history_source",
            "message_history_index",
        ] {
            if Some(table) != kept {
                conn.execute_batch(&format!("DROP TRIGGER retire_fence_{table}"))
                    .unwrap();
            }
        }
        let index = timed(
            |n| {
                crate::search::messages::index(
                    &mut conn,
                    HARNESS,
                    LIVE,
                    &entries(n as u64 * 1000 + 1, 1000),
                )
                .unwrap();
            },
            100,
        );
        eprintln!("FENCE-COST bulk message index with only the {kept:?} trigger of the indexer's tables: {index:?}");
    }
    // For the record of the cause: the fence standing with statement
    // journals kept in memory (benchmark only; the product does not set it).
    {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = busy_store(dir.path());
        conn.pragma_update(None, "temp_store", "MEMORY").unwrap();
        raise_fence(&conn);
        let index = timed(
            |n| {
                crate::search::messages::index(
                    &mut conn,
                    HARNESS,
                    LIVE,
                    &entries(n as u64 * 1000 + 1, 1000),
                )
                .unwrap();
            },
            100,
        );
        eprintln!("FENCE-COST bulk message index, fence standing, temp_store=MEMORY: {index:?}");
    }
    // The indexer's own check, alone, per message.
    let dir = tempfile::tempdir().unwrap();
    let conn = busy_store(dir.path());
    let started = Instant::now();
    for _ in 0..100_000 {
        crate::retire::fence::message_text_fenced(&conn, LIVE).unwrap();
    }
    let check = started.elapsed();
    eprintln!(
        "FENCE-COST the indexer's check alone: {check:?} for 100,000 messages ({:.2}% of the fenced index)",
        check.as_secs_f64() / xf.as_secs_f64() * 100.0
    );
}
