//! The decision: a retired agent's chat is deleted whole only when
//! everything stored under its chat id is that agent's, and is otherwise left
//! stored with nothing changed. Which agents the check asks about, and when
//! an agent's retire is settled.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{
    dump, seed_session, store, without_retire, AGENT, GONE, HARNESS, OTHER,
};
use super::support_tests::{keep_state, listed, Scripted, TestHost};
use crate::context_migrations::retire_114::{missing_fence, triggers};
use crate::retire::decide;
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::{Resolution, SessionsPage};
use crate::retire::{Retire, REPEAT_AFTER};

const RUNNER: &str = "thalamus-harness";
const OTHER_AGENT: &str = "agent-live";

struct Fixture {
    retire: Arc<Retire<Arc<Scripted>, Arc<TestHost>>>,
    registry: Arc<Scripted>,
    host: Arc<TestHost>,
    dir: tempfile::TempDir,
}

/// The retired chat seeded under [`HARNESS`] in both stores, and another
/// chat; nothing stamped.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for session in [GONE, OTHER] {
        assert!(seed_session(&conn, session, HARNESS, 2).is_empty());
    }
    let host = Arc::new(TestHost::new(conn, dir.path()));
    for session in [GONE, OTHER] {
        keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, session));
    }
    let registry = Arc::new(Scripted::default());
    let retire = Retire::new(Arc::clone(&registry), Arc::clone(&host));
    Fixture {
        retire,
        registry,
        host,
        dir,
    }
}

impl Fixture {
    fn stamp(&self, runner: &str, harness: &str, session: &str, agent: &str) {
        rows::insert(
            &self.host.conn.lock().unwrap(),
            &Row {
                session: SessionRef::new(runner, harness, session),
                agent_id: agent.into(),
                role: Role::Head,
            },
            1,
        )
        .unwrap();
    }

    /// Entorhinal lists `rows` for the retired agent, on one page.
    fn list(&self, rows: Vec<crate::retire::wire::ListedSession>) {
        self.registry.page(
            AGENT,
            None,
            Ok(SessionsPage {
                sessions: rows,
                next_cursor: None,
            }),
        );
    }

    /// Both stores, without the retire's own records.
    fn both(&self) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, Vec<String>>) {
        let context = without_retire(&dump(&self.host.conn.lock().unwrap()));
        let sessions = dump(&Connection::open(self.dir.path().join("sessions.db")).unwrap());
        (context, sessions)
    }

    fn decided(&self, session: &str) -> Option<(String, Option<String>)> {
        self.host
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state, reason FROM retire_chats WHERE session = ?1",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    }

    fn summaries(&self, session: &str) -> i64 {
        self.host
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM compartments WHERE session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The chat was left stored for `reason`: no row of either store
    /// changed, no fence was raised, and the chat id is served again.
    async fn left_stored(&self, reason: &str) {
        let before = self.both();
        self.retire.delete_agent(AGENT).await;
        assert_eq!(self.both(), before, "{reason}: a row changed");
        assert_eq!(
            self.decided(GONE),
            Some(("left_stored".into(), Some(reason.into())))
        );
        assert_eq!(
            missing_fence(&self.host.conn.lock().unwrap()).unwrap(),
            triggers(),
            "{reason}: a fence was raised"
        );
        assert_eq!(self.host.gate.retired(GONE), None, "{reason}: still held");
        assert!(self
            .host
            .gate
            .check(&SessionRef::new(RUNNER, HARNESS, GONE))
            .is_ok());
    }

    async fn deleted(&self) {
        self.retire.delete_agent(AGENT).await;
        assert_eq!(self.decided(GONE), Some(("deleted".into(), None)));
        assert_eq!(self.summaries(GONE), 0);
        assert!(self
            .host
            .store
            .memory_context(&SessionRef::new(RUNNER, HARNESS, GONE))
            .is_none());
        assert!(self.summaries(OTHER) > 0);
    }
}

#[tokio::test]
async fn a_chat_another_agent_is_stamped_for_is_left_stored() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.stamp("broca", "opencode", GONE, OTHER_AGENT);
    f.left_stored(decide::STAMP_OTHER_AGENT).await;
}

#[tokio::test]
async fn a_chat_with_a_row_of_another_agent_is_left_stored() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.host
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO memory_observations (content, session_id, agent_id, created_at)
             VALUES ('observed for another agent', ?1, ?2, 1)",
            params![GONE, OTHER_AGENT],
        )
        .unwrap();
    f.left_stored(decide::ROW_OTHER_AGENT).await;
}

/// An observation with an empty agent id arrived from another computer
/// without the member: it is a row of this chat, not another agent's.
#[tokio::test]
async fn an_observation_with_an_empty_agent_id_does_not_keep_the_chat() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.host
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO memory_observations (content, session_id, agent_id, created_at)
             VALUES ('observed', ?1, '', 1)",
            [GONE],
        )
        .unwrap();
    f.deleted().await;
}

/// The listing names the chat without a runner under one harness, while
/// the module also holds it under another harness nothing attributes.
#[tokio::test]
async fn a_chat_held_under_a_harness_nothing_attributes_is_left_stored() {
    let f = fixture();
    f.list(vec![listed(None, HARNESS, GONE)]);
    keep_state(&f.host.store, &SessionRef::new("broca", "opencode", GONE));
    f.left_stored(decide::HARNESS_NOT_ATTRIBUTED).await;
}

/// A table that names chats the delete does not know would keep the chat's
/// rows after a delete: the chat is left stored instead. The second
/// review's two shapes: a table keyed by `session`, and one with
/// `session_id` the delete would have discovered at run time.
#[tokio::test]
async fn a_table_the_delete_does_not_know_leaves_the_chat_stored() {
    for sql in [
        "CREATE TABLE chat_transcript_cache (session TEXT, body TEXT);
         INSERT INTO chat_transcript_cache VALUES ('ses_retired', 'secret');",
        "CREATE TABLE future_chat_rows (session_id TEXT, body TEXT);
         INSERT INTO future_chat_rows VALUES ('ses_retired', 'secret');",
    ] {
        let f = fixture();
        f.stamp(RUNNER, HARNESS, GONE, AGENT);
        f.host.conn.lock().unwrap().execute_batch(sql).unwrap();
        f.left_stored(decide::UNKNOWN_TABLE).await;
    }
}

#[tokio::test]
async fn a_chat_stamped_only_is_deleted() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.deleted().await;
}

/// A chat that arrived by a move and was never opened here has no stamp;
/// Entorhinal's listing on this computer names it.
#[tokio::test]
async fn a_chat_listed_only_is_deleted() {
    let f = fixture();
    f.list(vec![listed(Some(RUNNER), HARNESS, GONE)]);
    f.deleted().await;
}

#[tokio::test]
async fn a_chat_stamped_and_listed_is_deleted() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.list(vec![listed(None, HARNESS, GONE)]);
    f.deleted().await;
}

/// Nothing is deleted when the listing can't be read to its end; the agent
/// is not settled, so the next check tries again.
#[tokio::test]
async fn a_listing_cut_short_deletes_nothing_and_settles_nobody() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.registry.page(
        AGENT,
        None,
        Ok(SessionsPage {
            sessions: vec![listed(Some(RUNNER), HARNESS, GONE)],
            next_cursor: Some("next".into()),
        }),
    );
    f.registry
        .page(AGENT, Some("next"), Err("no answer".into()));
    let before = f.both();
    f.retire.delete_agent(AGENT).await;
    assert_eq!(f.both(), before);
    assert_eq!(f.decided(GONE), None);
    let conn = f.host.conn.lock().unwrap();
    assert!(!rows::settled(&conn, AGENT).unwrap());
}

/// An agent is settled once every candidate chat is deleted or left
/// stored and the fleet's list of gone agents was read in full, and not
/// while a chat is still being deleted.
#[tokio::test]
async fn an_agent_is_settled_only_once_every_chat_is_decided() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    // The fleet's list of gone agents is read in full in each round.
    f.registry.list_retired(&[AGENT]);
    crate::retire::delete::interrupt::after(2);
    f.retire.delete_agent(AGENT).await;
    crate::retire::delete::interrupt::clear();
    assert_eq!(f.decided(GONE), Some(("deleting".into(), None)));
    assert!(!rows::settled(&f.host.conn.lock().unwrap(), AGENT).unwrap());
    f.retire.delete_agent(AGENT).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
    assert!(rows::settled(&f.host.conn.lock().unwrap(), AGENT).unwrap());
}

async fn advance(by: Duration) {
    tokio::time::advance(by).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// An agent known here only from Entorhinal's list of retired agents (no
/// stamp, as for a chat a move brought and nobody opened) is asked about,
/// proven retired, and its listed chat deleted.
#[tokio::test(start_paused = true)]
async fn an_agent_known_only_from_the_list_of_retired_agents_is_checked_and_deleted() {
    let f = fixture();
    f.registry.list_retired(&[AGENT]);
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Deleted]);
    f.list(vec![listed(Some(RUNNER), HARNESS, GONE)]);
    f.retire.check().await;
    advance(REPEAT_AFTER).await;
    f.retire.step().await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
    assert_eq!(f.summaries(GONE), 0);
}

/// The list only names who to ask: an agent it names that `agent.resolve`
/// answers merged, live or unknown is not retired, and nothing is deleted.
#[tokio::test(start_paused = true)]
async fn a_listed_agent_that_resolve_does_not_answer_retired_deletes_nothing() {
    for answer in [
        Resolution::Merged(OTHER_AGENT.into()),
        Resolution::Live,
        Resolution::Unknown,
    ] {
        let f = fixture();
        f.registry.list_retired(&[AGENT]);
        f.registry.answer(AGENT, [answer.clone()]);
        f.list(vec![listed(Some(RUNNER), HARNESS, GONE)]);
        let before = f.both();
        f.retire.check().await;
        advance(REPEAT_AFTER * 2).await;
        f.retire.bump();
        f.retire.step().await;
        assert_eq!(f.both(), before, "{answer:?}");
        assert_eq!(f.decided(GONE), None, "{answer:?}");
    }
}

/// When the list of retired agents can't be read, the stamped agents alone
/// are asked about, and the next check reads the list again.
#[tokio::test(start_paused = true)]
async fn an_unreadable_list_of_retired_agents_falls_back_to_the_stamps() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, OTHER, OTHER_AGENT);
    f.registry.answer(OTHER_AGENT, [Resolution::Live]);
    f.retire.check().await;
    assert_eq!(f.registry.resolves.load(Ordering::SeqCst), 1);
    assert_eq!(f.registry.list_calls.load(Ordering::SeqCst), 1);
    f.retire.bump();
    f.retire.step().await;
    assert_eq!(f.registry.list_calls.load(Ordering::SeqCst), 2);
}

/// An agent whose retire is settled here is asked about no more, whether it
/// is stamped or named by the list of retired agents.
#[tokio::test(start_paused = true)]
async fn a_settled_agent_gets_no_further_call() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.registry.list_retired(&[AGENT]);
    f.registry
        .answer(AGENT, [Resolution::Deleted, Resolution::Deleted]);
    f.retire.check().await;
    advance(REPEAT_AFTER).await;
    f.retire.step().await;
    assert!(rows::settled(&f.host.conn.lock().unwrap(), AGENT).unwrap());
    let (resolves, pages) = (
        f.registry.resolves.load(Ordering::SeqCst),
        f.registry.sessions_calls.load(Ordering::SeqCst),
    );
    f.retire.bump();
    f.retire.step().await;
    assert_eq!(f.registry.resolves.load(Ordering::SeqCst), resolves);
    assert_eq!(f.registry.sessions_calls.load(Ordering::SeqCst), pages);
}

// Merges. The fixture's observations of the chat name [`AGENT`]; here that
// agent was merged into [`HEIR`], and the heir is the one retired.

/// The agent the chat's agent was merged into.
const HEIR: &str = "agent-heir";

impl Fixture {
    /// Retire the heir; `listed_for` names whose `agent.sessions` lists the
    /// chat.
    async fn retire_heir(&self, listed_for: &str) {
        self.registry.page(
            listed_for,
            None,
            Ok(SessionsPage {
                sessions: vec![listed(Some(RUNNER), HARNESS, GONE)],
                next_cursor: None,
            }),
        );
        self.retire.delete_agent(HEIR).await;
    }

    fn list_merged(&self, merges: &[(&str, &str)]) {
        *self.registry.gone.lock().unwrap() = Some(Ok(merges
            .iter()
            .map(|(from, into)| {
                (
                    (*from).to_owned(),
                    crate::retire::wire::ListedGone::Merged((*into).to_owned()),
                )
            })
            .collect()));
    }
}

/// The stamp was re-pointed when the merge was seen; the observations
/// still name the merged agent, which Entorhinal answers merged into the
/// heir.
#[tokio::test]
async fn a_merged_agents_chat_with_a_repointed_stamp_is_deleted_with_its_heir() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, HEIR);
    f.registry.answer(AGENT, [Resolution::Merged(HEIR.into())]);
    f.retire_heir(HEIR).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
}

/// The module never saw the merge: the stamp still names the merged agent,
/// and the chat is listed under it. The fleet's list names the merge, so the
/// chat is a candidate, and Entorhinal answers the stamp's agent merged.
#[tokio::test]
async fn a_merged_agents_chat_with_its_old_stamp_is_deleted_with_its_heir() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, AGENT);
    f.list_merged(&[(AGENT, HEIR)]);
    f.registry.answer(AGENT, [Resolution::Merged(HEIR.into())]);
    f.retire_heir(AGENT).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
}

/// A chat a move brought and nobody opened, of an agent merged into the
/// heir: no stamp, listed only under the merged agent.
#[tokio::test]
async fn a_moved_unopened_chat_of_a_merged_agent_is_found_and_deleted_with_its_heir() {
    let f = fixture();
    f.list_merged(&[(AGENT, HEIR)]);
    f.registry.answer(AGENT, [Resolution::Merged(HEIR.into())]);
    f.retire_heir(AGENT).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
}

#[tokio::test]
async fn a_two_step_chain_of_merges_to_the_heir_is_followed() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, HEIR);
    f.registry
        .answer(AGENT, [Resolution::Merged("agent-middle".into())]);
    f.registry
        .answer("agent-middle", [Resolution::Merged(HEIR.into())]);
    f.retire_heir(HEIR).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
}

/// An agent merged into another than the heir, a live one, or a loop of
/// merges is not the heir: the chat is left stored.
#[tokio::test]
async fn an_agent_that_is_not_the_heir_leaves_the_chat_stored() {
    for answers in [
        vec![
            (AGENT, Resolution::Merged("agent-other-heir".into())),
            ("agent-other-heir", Resolution::Live),
        ],
        vec![(AGENT, Resolution::Live)],
        vec![
            (AGENT, Resolution::Merged("agent-loop".into())),
            ("agent-loop", Resolution::Merged(AGENT.into())),
        ],
    ] {
        let f = fixture();
        f.stamp(RUNNER, HARNESS, GONE, HEIR);
        for (agent, answer) in answers {
            f.registry.answer(agent, [answer]);
        }
        f.registry.page(
            HEIR,
            None,
            Ok(SessionsPage {
                sessions: vec![listed(Some(RUNNER), HARNESS, GONE)],
                next_cursor: None,
            }),
        );
        let before = f.both();
        f.retire.delete_agent(HEIR).await;
        assert_eq!(f.both(), before);
        assert_eq!(
            f.decided(GONE),
            Some(("left_stored".into(), Some(decide::ROW_OTHER_AGENT.into())))
        );
    }
}

/// No usable answer about the other agent today: nothing is decided, and a
/// later round that gets the answer deletes the chat.
#[tokio::test]
async fn a_failed_answer_about_another_agent_decides_nothing_until_a_later_round() {
    let f = fixture();
    f.stamp(RUNNER, HARNESS, GONE, HEIR);
    f.registry
        .answer(AGENT, [Resolution::Failed("no answer".into())]);
    let before = f.both();
    f.retire_heir(HEIR).await;
    assert_eq!(f.both(), before);
    assert_eq!(f.decided(GONE), None);
    assert_eq!(f.host.gate.retired(GONE), None);
    f.registry.answer(AGENT, [Resolution::Merged(HEIR.into())]);
    f.retire_heir(HEIR).await;
    assert_eq!(f.decided(GONE), Some(("deleted".into(), None)));
}
