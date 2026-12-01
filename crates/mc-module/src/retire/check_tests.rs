//! The check: which answers delete, which never do, and how a deletion is
//! carried out and resumed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{keep_state, Scripted, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::Resolution;
use crate::retire::{delete, Retire, REPEAT_AFTER};

const AGENT: &str = "agent-retired";
const OTHER_AGENT: &str = "agent-live";
/// A session nobody recorded an agent for.
const UNATTRIBUTED: &str = "ses_unattributed";

fn key(session: &str) -> SessionRef {
    SessionRef::new("thalamus-harness", HARNESS, session)
}

struct Fixture {
    retire: Arc<Retire<Arc<Scripted>, Arc<TestHost>>>,
    registry: Arc<Scripted>,
    host: Arc<TestHost>,
    clock: Arc<Mutex<i64>>,
    _dir: tempfile::TempDir,
}

/// A store with the retired agent's session, a live agent's session and an
/// unattributed one, each with rows in both stores.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for session in [GONE, OTHER, UNATTRIBUTED] {
        assert!(seed_session(&conn, session, HARNESS, 2).is_empty());
    }
    for (session, agent) in [(GONE, AGENT), (OTHER, OTHER_AGENT)] {
        rows::insert(
            &conn,
            &Row {
                session: key(session),
                agent_id: agent.into(),
                role: Role::Head,
            },
            1,
        )
        .unwrap();
    }
    let host = Arc::new(TestHost::new(conn, dir.path()));
    for session in [GONE, OTHER, UNATTRIBUTED] {
        keep_state(&host.store, &key(session));
    }
    let registry = Arc::new(Scripted::default());
    registry.answer(OTHER_AGENT, [Resolution::Live]);
    let clock = Arc::new(Mutex::new(1_000_000_i64));
    let now = Arc::clone(&clock);
    let retire = Retire::with_clock(
        Arc::clone(&registry),
        Arc::clone(&host),
        REPEAT_AFTER,
        Box::new(move || *now.lock().unwrap()),
    );
    Fixture {
        retire,
        registry,
        host,
        clock,
        _dir: dir,
    }
}

impl Fixture {
    /// Move both clocks: the one `gone_seen_at` is kept by and tokio's.
    async fn advance(&self, by: Duration) {
        *self.clock.lock().unwrap() += by.as_millis() as i64;
        tokio::time::advance(by).await;
        // Let a due repeat timer queue its question.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    fn rows_of(&self, session: &str) -> i64 {
        let conn = self.host.conn.lock().unwrap();
        count(
            &conn,
            "SELECT count(*) FROM compartments WHERE session_id = ?1",
            session,
        ) + count(
            &conn,
            "SELECT count(*) FROM tags WHERE session_id = ?1",
            session,
        )
    }

    fn recorded(&self, session: &str) -> Option<(String, Option<i64>)> {
        let conn = self.host.conn.lock().unwrap();
        conn.query_row(
            "SELECT agent_id, gone_seen_at FROM session_agent WHERE session = ?1 AND state <> 'deleted'",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    /// The chat's state in `session_agent`, if it has a row.
    fn state(&self, session: &str) -> Option<String> {
        crate::retire::rows::state(&self.host.conn.lock().unwrap(), &key(session)).unwrap()
    }

    fn state_kept(&self, session: &str) -> bool {
        self.host.store.memory_context(&key(session)).is_some()
    }

    /// Nothing of any session was deleted.
    fn untouched(&self) {
        for session in [GONE, OTHER, UNATTRIBUTED] {
            assert!(self.rows_of(session) > 0, "{session}");
            assert!(self.state_kept(session), "{session}");
        }
        assert!(self.host.dropped.lock().unwrap().is_empty());
    }
}

fn count(conn: &Connection, sql: &str, session: &str) -> i64 {
    conn.query_row(sql, [session], |row| row.get(0)).unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_unknown_agent_is_never_deleted() {
    let f = fixture();
    f.registry.answer(AGENT, [Resolution::Unknown]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER * 3).await;
    f.retire.bump();
    f.retire.step().await;
    f.untouched();
    assert_eq!(f.recorded(GONE), Some((AGENT.into(), None)));
}

#[tokio::test(start_paused = true)]
async fn an_error_a_timeout_or_an_unreadable_answer_never_deletes() {
    for reason in [
        "refused: store_unavailable",
        "no answer",
        "the answer does not decode",
    ] {
        let f = fixture();
        f.registry
            .answer(AGENT, [Resolution::Failed(reason.into())]);
        f.retire.check().await;
        f.advance(REPEAT_AFTER * 3).await;
        f.retire.bump();
        f.retire.step().await;
        f.untouched();
        assert_eq!(f.recorded(GONE), Some((AGENT.into(), None)), "{reason}");
    }
}

/// One `gone`/`deleted` answer only marks the agent: nothing is deleted
/// until a second answer a minute later says the same.
#[tokio::test(start_paused = true)]
async fn one_gone_answer_without_the_repeat_deletes_nothing() {
    let f = fixture();
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Live]);
    f.retire.check().await;
    assert_eq!(f.recorded(GONE), Some((AGENT.into(), Some(1_000_000))));
    f.advance(REPEAT_AFTER - Duration::from_secs(1)).await;
    f.retire.step().await;
    f.untouched();
    // A bump before the minute is up asks again but does not delete on a
    // sighting younger than a minute.
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.bump();
    f.retire.step().await;
    f.untouched();
}

#[tokio::test(start_paused = true)]
async fn a_repeat_that_answers_live_clears_the_sighting_and_deletes_nothing() {
    let f = fixture();
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Live]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER).await;
    f.retire.step().await;
    f.untouched();
    assert_eq!(f.recorded(GONE), Some((AGENT.into(), None)));
}

#[tokio::test(start_paused = true)]
async fn two_gone_answers_a_minute_apart_delete_only_that_agents_sessions() {
    let f = fixture();
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Deleted]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER).await;
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
    assert!(!f.state_kept(GONE));
    assert_eq!(f.recorded(GONE), None);
    // The row stays as a record of ids, so the chat is never recorded again.
    assert_eq!(f.state(GONE).as_deref(), Some("deleted"));
    assert_eq!(*f.host.dropped.lock().unwrap(), [key(GONE)]);
    // The live agent's session and the unattributed one are untouched.
    for session in [OTHER, UNATTRIBUTED] {
        assert!(f.rows_of(session) > 0, "{session}");
        assert!(f.state_kept(session), "{session}");
    }
    assert_eq!(f.recorded(OTHER), Some((OTHER_AGENT.into(), None)));
    assert_eq!(
        f.registry
            .resolves
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}

#[tokio::test(start_paused = true)]
async fn a_merge_repoints_the_sessions_and_deletes_nothing() {
    let f = fixture();
    f.registry
        .answer(AGENT, [Resolution::Merged(OTHER_AGENT.into())]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER * 2).await;
    f.retire.bump();
    f.retire.step().await;
    f.untouched();
    assert_eq!(f.recorded(GONE), Some((OTHER_AGENT.into(), None)));
}

#[tokio::test(start_paused = true)]
async fn a_frozen_session_is_skipped_and_deleted_at_a_later_check() {
    let f = fixture();
    f.host.frozen.lock().unwrap().insert(key(GONE));
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER).await;
    f.retire.step().await;
    f.untouched();
    assert!(f.recorded(GONE).is_some_and(|(_, gone)| gone.is_some()));
    // The move ends; the next check deletes it on the next gone answer.
    f.host.frozen.lock().unwrap().clear();
    f.retire.bump();
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
    assert_eq!(f.recorded(GONE), None);
}

/// A restart starts the proof over: a stored sighting, however old by the
/// wall clock, counts as a first sighting made at the restart, and the chat
/// is deleted only after a second `retired` answer a minute later.
#[tokio::test(start_paused = true)]
async fn a_restart_counts_a_stored_sighting_as_a_new_first_sighting() {
    let f = fixture();
    {
        let conn = f.host.conn.lock().unwrap();
        conn.execute(
            "UPDATE session_agent SET gone_seen_at = ?1 WHERE agent_id = ?2",
            params![1_000_000 - 3_600_000, AGENT],
        )
        .unwrap();
    }
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.check().await;
    f.untouched();
    f.advance(REPEAT_AFTER - Duration::from_secs(1)).await;
    f.retire.step().await;
    f.untouched();
    f.advance(Duration::from_secs(1)).await;
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
    assert_eq!(
        f.registry
            .resolves
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}

/// A chat is marked `deleting` first and `deleted` last: a delete cut off
/// after any batch leaves it `deleting`, fenced, and the next check finishes
/// it without asking again.
#[tokio::test(start_paused = true)]
async fn an_interrupted_deletion_is_finished_by_the_next_check() {
    let f = fixture();
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER).await;
    delete::interrupt::after(3);
    f.retire.step().await;
    // Cut off: some rows went, the chat is still being deleted and held.
    assert_eq!(f.state(GONE).as_deref(), Some("deleting"));
    assert!(f.state_kept(GONE));
    assert!(f.host.gate.check(&key(GONE)).is_err());
    let asked = f.registry.resolves.load(std::sync::atomic::Ordering::SeqCst);
    f.registry.answer(AGENT, [Resolution::Live]);
    f.retire.bump();
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
    assert!(!f.state_kept(GONE));
    assert_eq!(f.state(GONE).as_deref(), Some("deleted"));
    assert!(f.host.gate.check(&key(GONE)).is_ok());
    // Finishing asked nothing about the chat's agent, which is now only
    // recorded as deleted.
    assert_eq!(
        f.registry.resolves.load(std::sync::atomic::Ordering::SeqCst),
        asked + 1
    );
}

/// Marker changes while a check runs are folded into exactly one more.
#[tokio::test(start_paused = true)]
async fn changes_during_a_check_cause_exactly_one_more() {
    let f = fixture();
    f.registry.answer(AGENT, [Resolution::Live]);
    let held = f.registry.gate.lock().await;
    let task = tokio::spawn(Arc::clone(&f.retire).run());
    // Wait until the start check is waiting on its first answer.
    while f.registry.entered.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    for _ in 0..5 {
        f.retire.bump();
    }
    drop(held);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // Two agents per check: the start check and one more.
    assert_eq!(
        f.registry
            .resolves
            .load(std::sync::atomic::Ordering::SeqCst),
        4
    );
    task.abort();
}
