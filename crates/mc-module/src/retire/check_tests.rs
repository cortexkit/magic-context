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
    let asked = f
        .registry
        .resolves
        .load(std::sync::atomic::Ordering::SeqCst);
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
        f.registry
            .resolves
            .load(std::sync::atomic::Ordering::SeqCst),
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

// The two-answer proof (rules after the independent review). Each test is
// the reviewer's probe with the desired result.

/// Moves tokio's clock only, leaving the wall clock where it is.
async fn advance_monotonic(by: Duration) {
    tokio::time::advance(by).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// `retired`, `live`, `retired` 49 s later: the first sighting's timer fires
/// one second after the new sighting and must not delete; only a second
/// answer a minute after the new sighting does.
#[tokio::test(start_paused = true)]
async fn a_timer_of_a_forgotten_sighting_deletes_nothing() {
    let f = fixture();
    f.registry.answer(
        AGENT,
        [
            Resolution::Deleted,
            Resolution::Live,
            Resolution::Deleted,
            Resolution::Deleted,
        ],
    );
    f.retire.check().await; // t = 0: first sighting.
    f.advance(Duration::from_secs(10)).await;
    f.retire.bump();
    f.retire.step().await; // t = 10: live forgets it.
    f.advance(Duration::from_secs(49)).await;
    f.retire.bump();
    f.retire.step().await; // t = 59: a new first sighting.
    f.advance(Duration::from_secs(1)).await;
    f.retire.step().await; // t = 60: the old timer fires.
    f.untouched();
    f.advance(Duration::from_secs(59)).await;
    f.retire.step().await; // t = 119: the new sighting's own repeat.
    assert_eq!(f.rows_of(GONE), 0);
}

/// Any answer other than `retired`, on a full check as on a repeat,
/// forgets the sighting: a single later `retired` answer is only a new
/// first sighting.
#[tokio::test(start_paused = true)]
async fn an_unknown_or_failed_answer_on_a_full_check_forgets_the_sighting() {
    for between in [
        Resolution::Unknown,
        Resolution::Failed("no answer".into()),
        Resolution::Merged(OTHER_AGENT.into()),
    ] {
        let f = fixture();
        let merged = matches!(between, Resolution::Merged(_));
        f.registry.answer(
            AGENT,
            [Resolution::Deleted, between.clone(), Resolution::Deleted],
        );
        f.retire.check().await;
        // The marker changes while the repeat is due: the full check runs
        // first and answers `between`.
        f.advance(REPEAT_AFTER).await;
        f.retire.bump();
        f.retire.step().await;
        f.advance(Duration::from_secs(1)).await;
        f.retire.bump();
        f.retire.step().await;
        if merged {
            // The chats moved to the live agent; nothing of them goes.
            f.untouched();
            continue;
        }
        f.untouched();
        assert_eq!(
            f.recorded(GONE),
            Some((AGENT.into(), Some(1_061_000))),
            "{between:?}"
        );
    }
}

/// The wall clock moving a minute forward while a millisecond passes on
/// the monotonic clock does not complete the proof.
#[tokio::test(start_paused = true)]
async fn a_forward_wall_clock_jump_does_not_shorten_the_minute() {
    let f = fixture();
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.check().await;
    *f.clock.lock().unwrap() += 60_001;
    advance_monotonic(Duration::from_millis(1)).await;
    f.retire.bump();
    f.retire.step().await;
    f.untouched();
    advance_monotonic(REPEAT_AFTER).await;
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
}

/// A wall clock set back across a restart does not stretch the minute: the
/// stored sighting counts as a first sighting at the restart.
#[tokio::test(start_paused = true)]
async fn a_backward_wall_clock_jump_across_a_restart_does_not_lengthen_the_minute() {
    let f = fixture();
    rows::mark_gone(&f.host.conn.lock().unwrap(), AGENT, 1_000_000).unwrap();
    *f.clock.lock().unwrap() = 500_000;
    f.registry.answer(AGENT, [Resolution::Deleted]);
    f.retire.check().await;
    f.untouched();
    advance_monotonic(REPEAT_AFTER).await;
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
}

/// A chat merged into an agent that is already retired is asked about in
/// the same pass, so its proof starts at once rather than at an unrelated
/// later check.
#[tokio::test(start_paused = true)]
async fn a_merge_target_is_asked_about_in_the_same_pass() {
    let f = fixture();
    const TARGET: &str = "agent-merged-into";
    f.registry
        .answer(AGENT, [Resolution::Merged(TARGET.into())]);
    f.registry.answer(TARGET, [Resolution::Deleted]);
    f.retire.check().await;
    assert_eq!(f.recorded(GONE), Some((TARGET.into(), Some(1_000_000))));
    f.advance(REPEAT_AFTER).await;
    f.retire.step().await;
    assert_eq!(f.rows_of(GONE), 0);
    assert_eq!(f.state(GONE).as_deref(), Some("deleted"));
}

/// An empty or blank agent id is never recorded, attributed, asked about or
/// deleted for, whatever Entorhinal answers.
#[tokio::test(start_paused = true)]
async fn an_empty_or_blank_agent_id_is_refused_at_every_entry() {
    use crate::retire::wire::{classify, decode_fleet};
    for blank in ["", "  "] {
        // The row insert refuses it, and so does the table.
        let f = fixture();
        {
            let conn = f.host.conn.lock().unwrap();
            let row = Row {
                session: key(UNATTRIBUTED),
                agent_id: blank.into(),
                role: Role::Head,
            };
            assert!(!rows::insert(&conn, &row, 1).unwrap());
            assert!(conn
                .execute(
                    "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
                     VALUES ('r', 'h', 's', ?1, 'head', 1)",
                    [blank],
                )
                .is_err());
        }
        // The wire never treats it as retired.
        let retired = serde_json::to_vec(&serde_json::json!({"result": {
            "agent_id": blank, "status": "retired", "gone": {"reason": "deleted", "at": 1},
            "merged_into": null, "generation": 1, "incarnation": "i"}}))
        .unwrap();
        assert!(matches!(
            classify(blank, Some(Ok(retired))),
            Resolution::Failed(_)
        ));
        // A merge into it re-points nothing.
        f.registry.answer(AGENT, [Resolution::Merged(blank.into())]);
        f.retire.check().await;
        assert_eq!(f.recorded(GONE), Some((AGENT.into(), None)));
    }
    // The fleet list drops it.
    let mut fleet: serde_json::Value = serde_json::from_str::<Vec<serde_json::Value>>(
        include_str!("../../testdata/entorhinal-retire-v1/fleet-identity.json"),
    )
    .unwrap()[0]["reply"]
        .clone();
    fleet["result"]["agents"][0]["agentId"] = "".into();
    let agents = decode_fleet(&serde_json::to_vec(&fleet).unwrap()).unwrap();
    assert!(agents.iter().all(|agent| !agent.is_empty()), "{agents:?}");
    assert_eq!(agents.len(), 2);
}

/// The reviewer's cross-harness case: the retired chat runs under one
/// harness and a live agent's chat with the same id under another, holding
/// only an observation, a classification excerpt, its `session_agent` row
/// and its state. Rows keyed by the chat id alone can't be told apart, so
/// they are kept; only the retired agent's own observations and the rows
/// keyed by the retired harness go.
#[tokio::test(start_paused = true)]
async fn a_chat_id_shared_with_another_harness_keeps_the_live_agents_rows() {
    let f = fixture();
    let live = SessionRef::new("broca", "opencode", GONE);
    {
        let conn = f.host.conn.lock().unwrap();
        rows::insert(
            &conn,
            &Row {
                session: live.clone(),
                agent_id: OTHER_AGENT.into(),
                role: Role::Head,
            },
            1,
        )
        .unwrap();
        for agent in [OTHER_AGENT, AGENT] {
            conn.execute(
                "INSERT INTO memory_observations (content, session_id, agent_id, created_at)
                 VALUES (?1, ?2, ?3, 1)",
                params![format!("observed for {agent}"), GONE, agent],
            )
            .unwrap();
        }
    }
    keep_state(&f.host.store, &live);
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Deleted]);
    f.retire.check().await;
    f.advance(REPEAT_AFTER).await;
    f.retire.step().await;
    let conn = f.host.conn.lock().unwrap();
    let observed = |agent: &str| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM memory_observations WHERE session_id = ?1 AND agent_id = ?2",
            params![GONE, agent],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(observed(OTHER_AGENT), 1);
    assert_eq!(observed(AGENT), 0);
    let excerpt: Option<String> = conn
        .query_row(
            "SELECT excerpt FROM memory_classification_items WHERE source_session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert!(excerpt.is_some(), "a kept chat's excerpt was cleared");
    // The retired harness's rows went.
    let summaries: i64 = conn
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id = ?1 AND harness = ?2",
            params![GONE, HARNESS],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(summaries, 0);
    let reach: i64 = conn
        .query_row(
            "SELECT reach FROM session_agent WHERE session = ?1 AND harness = ?2",
            params![GONE, HARNESS],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reach, 1);
    drop(conn);
    assert!(f.host.store.memory_context(&live).is_some());
}
