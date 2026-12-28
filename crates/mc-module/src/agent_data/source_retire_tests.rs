//! A move and a retire of the same chat id never both start: a move's
//! prepare claims the chat id before it reads anything, a retire holds it
//! before it decides, and each refuses the other. The second review's probe
//! (a prepare paused between its gate check and its freeze while a retire
//! deleted the chat, then exported the pre-delete rows without an owner) is
//! the first test, with the result the design requires.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use super::*;
use crate::agent_data::gate::Retired;

const AGENT: &str = "agent-retired-move";

struct PausePark {
    module: Module<Mover>,
    parked: Arc<Notify>,
    go_on: Arc<Notify>,
}

impl crate::agent_data::Host for PausePark {
    fn journal(&self) -> &Journal {
        crate::agent_data::Host::journal(&self.module)
    }
    fn historian_running(&self, session: &SessionRef) -> bool {
        crate::agent_data::Host::historian_running(&self.module, session)
    }
    async fn probe(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Probe {
        crate::agent_data::Host::probe(&self.module, session, budget).await
    }
    fn context_db(&self) -> Option<std::path::PathBuf> {
        crate::agent_data::Host::context_db(&self.module)
    }
    async fn ready_participants(&self, capability: &str) -> Result<Vec<String>, String> {
        crate::agent_data::Host::ready_participants(&self.module, capability).await
    }
    async fn entorhinal(&self, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        crate::agent_data::Host::entorhinal(&self.module, body).await
    }
    async fn park(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Park {
        // The worker really is parked, but the journal is not frozen yet.
        let answer = crate::agent_data::Host::park(&self.module, session, budget).await;
        self.parked.notify_one();
        self.go_on.notified().await;
        answer
    }
    fn resume(&self, session: &SessionRef) {
        crate::agent_data::Host::resume(&self.module, session)
    }
    fn forget(&self, session: &SessionRef, cut: &str) {
        crate::agent_data::Host::forget(&self.module, session, cut)
    }
    fn reset(&self, session: &SessionRef, cut: &str) {
        crate::agent_data::Host::reset(&self.module, session, cut)
    }
    fn active(&self, session: &SessionRef) -> bool {
        crate::agent_data::Host::active(&self.module, session)
    }
    fn state_rows(&self, session: &SessionRef) -> Result<Value, String> {
        crate::agent_data::Host::state_rows(&self.module, session)
    }
    fn clear_state(&self, session: &SessionRef) -> Result<(), String> {
        crate::agent_data::Host::clear_state(&self.module, session)
    }
    async fn door(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, crate::client::DoorRefusal> {
        crate::agent_data::Host::door(&self.module, method, params, deadline).await
    }
    fn stream(&self) -> String {
        crate::agent_data::Host::stream(&self.module)
    }
}

fn stamp(f: &Fixture) {
    f.conn()
        .execute_batch(
            "INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES ('s1','pi',1,1,2,'retired title','retired body',1);
             INSERT INTO session_agent (runner,harness,session,agent_id,role,first_seen_at)
             VALUES ('thalamus-harness','pi','s1','agent-retired-move','head',1);",
        )
        .unwrap();
}

fn decided(f: &Fixture) -> Option<String> {
    crate::retire::rows::decided(&f.conn(), "s1")
        .unwrap()
        .map(|(state, _)| state)
}

fn summaries(f: &Fixture) -> i64 {
    f.conn()
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id = 's1'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// A move that started first keeps the chat: the retire finds the chat id
/// claimed, decides nothing and deletes nothing this round, and the move's
/// snapshot carries the whole chat.
#[tokio::test]
async fn a_move_that_started_first_keeps_the_chat_from_a_retire() {
    let f = Fixture::new();
    f.bind("s1");
    f.settle("s1").await;
    stamp(&f);
    let paused = Arc::new(Notify::new());
    let go_on = Arc::new(Notify::new());
    let host = PausePark {
        module: f.module.clone(),
        parked: Arc::clone(&paused),
        go_on: Arc::clone(&go_on),
    };
    let names: cortexkit_role_agent_data::refs::Refs =
        serde_json::from_value(refs(&["s1"])).unwrap();
    let moving = tokio::spawn(async move { source::prepare(&host, CUT, &names).await });
    paused.notified().await;

    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        f.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, "s1", &named).await.unwrap();
    assert_eq!(
        decided(&f),
        None,
        "the retire decided about a chat a move holds"
    );
    assert_eq!(summaries(&f), 1);
    assert_eq!(f.module.inner.journal.gate().retired("s1"), None);

    go_on.notify_one();
    moving.await.unwrap().unwrap();
    let file = source::snapshot_file(&f.db, CUT, &source::session_ref(&key("s1")));
    let snapshot = snapshot::decode(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(snapshot.rows.table("compartments").len(), 1);
    assert_eq!(snapshot.header.format, snapshot::FORMAT);
}

/// A retire that holds the chat id first refuses a move's prepare: while it
/// decides, as `unavailable` (prepare again later); once the chat is being
/// deleted or deleted, as `not_exportable`. Nothing is frozen.
#[tokio::test]
async fn a_retire_that_holds_the_chat_first_refuses_a_moves_prepare() {
    let f = Fixture::new();
    f.bind("s1");
    f.settle("s1").await;
    stamp(&f);
    let gate = f.module.inner.journal.gate();
    for (state, code) in [
        (Retired::Deciding, RefusalCode::Unavailable),
        (Retired::Deleting, RefusalCode::NotExportable),
        (Retired::Deleted, RefusalCode::NotExportable),
    ] {
        gate.hold_retired("s1", state);
        let refused = f.prepare(CUT, &["s1"]).await.unwrap_err();
        assert_eq!(refused.code, code, "{state:?}");
        assert_eq!(f.moving("s1"), None, "{state:?}");
    }
}

/// A snapshot of a chat id a retire closed is never read, even by a caller
/// that skipped the gate.
#[tokio::test]
async fn a_snapshot_of_a_closed_chat_id_is_refused() {
    let f = Fixture::new();
    seed(&f.conn(), "s1", "content");
    assert!(snapshot::read(&mut f.conn(), &key("s1")).is_ok());
    crate::retire::rows::begin_delete(&f.conn(), "s1", AGENT, 5).unwrap();
    let refused = snapshot::read(&mut f.conn(), &key("s1")).unwrap_err();
    assert!(refused.contains("retired agent"), "{refused}");
}

/// A name that a harness switch left is refused before anything of the cut
/// is frozen: its history belongs to the chat that went on. The chat that
/// went on is prepared like any other, although its message index is still
/// stored under the name it had before.
#[tokio::test]
async fn only_the_name_a_switch_left_is_not_archived_or_moved() {
    use crate::storage_name::{set, StorageName};
    let f = Fixture::new();
    for session in ["s1", "s2"] {
        f.bind(session);
        f.settle(session).await;
    }
    set(
        &f.conn(),
        ("broca", "went-on"),
        &StorageName::own(HARNESS, "s2"),
    )
    .unwrap();
    let refused = f.prepare(CUT, &["s1", "s2"]).await.unwrap_err();
    assert_eq!(refused.code, RefusalCode::ParticipantFailed);
    assert_eq!(
        refused.detail,
        Some(json!({"reason": "sealed_history_not_carried"}))
    );
    assert!(!refused.code.retryable());
    assert!(!refused.message.contains("went-on"), "{}", refused.message);
    assert_eq!((f.moving("s1"), f.moving("s2")), (None, None));
    // The writer asks again: the switch can land after the first look.
    let refused = snapshot::read(&mut f.conn(), &key("s2")).unwrap_err();
    assert!(refused.contains("under another name"), "{refused}");

    f.conn()
        .execute("DELETE FROM chat_storage_names", [])
        .unwrap();
    set(
        &f.conn(),
        (HARNESS, "s2"),
        &StorageName::own("broca", "before"),
    )
    .unwrap();
    f.prepare(CUT, &["s1", "s2"]).await.unwrap();
}
