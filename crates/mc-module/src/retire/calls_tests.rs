//! How many Entorhinal calls the check makes on a large store: 30,000 chats
//! of 40 agents, 10 of them retired, at the first check and at a later start,
//! with the fleet's list of gone agents unavailable (as until the typed
//! read ships) and available. A measurement: run in release with
//! `--ignored --nocapture`.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use cortexkit_role_compaction::read::SessionRef;

use super::fixture_tests::{store, HARNESS};
use super::support_tests::{listed, Scripted, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::{Resolution, SessionsPage, SESSIONS_PAGE};
use crate::retire::{Retire, REPEAT_AFTER};

const CHATS: usize = 30_000;
const AGENTS: usize = 40;
const RETIRED: usize = 10;

fn agent(n: usize) -> String {
    format!("agent-{n:02}")
}

fn registry(list: bool) -> Arc<Scripted> {
    let registry = Arc::new(Scripted::default());
    let mut retired = Vec::new();
    for n in 0..AGENTS {
        if n < RETIRED {
            registry.answer(&agent(n), [Resolution::Deleted]);
            retired.push(agent(n));
            let chats: Vec<_> = (0..CHATS)
                .filter(|chat| chat % AGENTS == n)
                .map(|chat| listed(Some("thalamus-harness"), HARNESS, &format!("chat-{chat}")))
                .collect();
            let pages: Vec<_> = chats.chunks(SESSIONS_PAGE as usize).collect();
            for (index, page) in pages.iter().enumerate() {
                let cursor = (index > 0).then(|| format!("page-{index}"));
                let next = (index + 1 < pages.len()).then(|| format!("page-{}", index + 1));
                registry.page(
                    &agent(n),
                    cursor.as_deref(),
                    Ok(SessionsPage {
                        sessions: page.to_vec(),
                        next_cursor: next,
                    }),
                );
            }
        } else {
            registry.answer(&agent(n), [Resolution::Live]);
        }
    }
    if list {
        let names: Vec<&str> = retired.iter().map(String::as_str).collect();
        registry.list_retired(&names);
    }
    registry
}

async fn round(retire: &Arc<Retire<Arc<Scripted>, Arc<TestHost>>>) {
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    retire.step().await;
}

fn counts(registry: &Scripted) -> (usize, usize, usize) {
    (
        registry.resolves.load(Ordering::SeqCst),
        registry.sessions_calls.load(Ordering::SeqCst),
        registry.list_calls.load(Ordering::SeqCst),
    )
}

#[tokio::test(start_paused = true)]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
async fn the_checks_calls_on_thirty_thousand_chats_of_forty_agents() {
    for list in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        conn.execute_batch("BEGIN").unwrap();
        for chat in 0..CHATS {
            rows::insert(
                &conn,
                &Row {
                    session: SessionRef::new("thalamus-harness", HARNESS, format!("chat-{chat}")),
                    agent_id: agent(chat % AGENTS),
                    role: Role::Head,
                },
                1,
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        let host = Arc::new(TestHost::new(conn, dir.path()));
        let first = registry(list);
        let retire = Retire::new(Arc::clone(&first), Arc::clone(&host));
        let started = Instant::now();
        round(&retire).await;
        let took = started.elapsed();
        let deleted: i64 = host
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM retire_chats WHERE state = 'deleted'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(deleted as usize, CHATS / AGENTS * RETIRED);
        let (resolves, pages, lists) = counts(&first);
        eprintln!(
            "CALLS list={list} first check: {resolves} agent.resolve, {pages} agent.sessions pages, {lists} agent.list reads, {deleted} chats deleted in {took:?}"
        );
        // A later start: a new check over the same stores.
        let later = registry(list);
        let retire = Retire::new(Arc::clone(&later), Arc::clone(&host));
        let started = Instant::now();
        round(&retire).await;
        let (resolves, pages, lists) = counts(&later);
        eprintln!(
            "CALLS list={list} later start: {resolves} agent.resolve, {pages} agent.sessions pages, {lists} agent.list reads in {:?}",
            started.elapsed()
        );
    }
}
