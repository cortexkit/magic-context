//! Stand-ins for the module that the retire runs against in tests.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use crate::retire::Host;
use crate::store::Store;

/// The module's side: a `context.db` connection the writer jobs run on,
/// a real `sessions.db`, the chat ids a move holds, the move Gate the chats
/// a retire holds are held in, and the chat ids the check stopped.
pub(crate) struct TestHost {
    pub conn: Arc<Mutex<Connection>>,
    pub store: Arc<Store>,
    pub frozen: Mutex<HashSet<String>>,
    pub dropped: Mutex<Vec<String>>,
    pub gate: crate::agent_data::gate::Gate,
    /// Run when a chat is stopped, before the wait ends: a test writes the
    /// late rows of an in-flight job here.
    pub on_stop: Mutex<Option<LateWrite>>,
    /// Engram's answers to `session.discard`, in order; `{floor: 0}` once
    /// used up.
    pub discard_answers: Mutex<VecDeque<Result<serde_json::Value, crate::client::DoorRefusal>>>,
    /// Every session ref a discard was asked for.
    pub discarded: Mutex<Vec<String>>,
}

/// Rows a test writes as an in-flight job of a chat being stopped would.
pub(crate) type LateWrite = Box<dyn FnMut(&Connection) + Send>;

impl TestHost {
    pub(crate) fn new(conn: Connection, dir: &std::path::Path) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            store: Arc::new(Store::open(&dir.join("sessions.db")).unwrap()),
            frozen: Mutex::default(),
            dropped: Mutex::default(),
            gate: crate::agent_data::gate::Gate::default(),
            on_stop: Mutex::default(),
            discard_answers: Mutex::default(),
            discarded: Mutex::default(),
        }
    }
}

impl Host for Arc<TestHost> {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        let mut conn = self.conn.lock().unwrap();
        job(Some(&mut conn));
        true
    }

    fn frozen(&self, session: &str) -> bool {
        self.frozen.lock().unwrap().contains(session)
    }

    fn hold_deciding(&self, session: &str) -> bool {
        self.gate.try_hold_deciding(session)
    }

    fn hold(&self, session: &str, state: crate::agent_data::gate::Retired) {
        self.gate.hold_retired(session, state);
    }

    fn release(&self, session: &str) {
        self.gate.release_retired(session);
    }

    fn stop(&self, session: &str) -> crate::retire::Stopped {
        self.dropped.lock().unwrap().push(session.to_owned());
        if let Some(late) = self.on_stop.lock().unwrap().as_mut() {
            late(&self.conn.lock().unwrap());
        }
        Box::pin(async {})
    }

    fn clear_sessions_db(&self, runner: &str, harness: &str, session: &str) -> Result<u64, String> {
        self.store
            .clear_session_counted(&SessionRef::new(runner, harness, session))
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        self.store.session_holders(session)
    }

    fn unknown_session_tables(&self) -> Result<Vec<String>, String> {
        self.store.unknown_tables()
    }

    fn discard(&self, session_ref: String) -> crate::retire::Discarding {
        self.discarded.lock().unwrap().push(session_ref);
        let answer = self
            .discard_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(serde_json::json!({"floor": 0})));
        Box::pin(async move { answer })
    }
}

/// Delete, as a decided retire would, every chat id recorded at Setup for
/// `agent`: the delete itself, without the decision that leads to it. Each
/// chat's outcome, or the error that cut its delete off.
pub(crate) async fn delete_recorded<H: Host>(
    retire: &Arc<crate::retire::Retire<H>>,
    agent: &str,
) -> Vec<Result<crate::retire::Done, String>> {
    let owned = agent.to_owned();
    let sessions: Vec<String> = crate::retire::on_writer(&retire.host, move |conn| {
        conn.prepare(
            "SELECT DISTINCT session FROM session_agent WHERE agent_id = ?1 ORDER BY session",
        )
        .and_then(|mut statement| {
            statement
                .query_map([owned], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())
    })
    .await
    .unwrap();
    let mut done = Vec::new();
    for session in sessions {
        done.push(retire.delete_chat(agent, &session).await);
    }
    done
}

/// Give `sessions.db` a row of the session, as a loaded session has.
pub(crate) fn keep_state(store: &Store, session: &SessionRef) {
    let context: crate::memory_profile::MemoryContext = serde_json::from_value(
        serde_json::json!({"profile": {"state": "resolved"}, "stamp": null}),
    )
    .unwrap();
    store.keep_memory_context(session, context);
}
