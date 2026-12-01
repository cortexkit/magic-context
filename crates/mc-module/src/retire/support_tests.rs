//! Stand-ins for Entorhinal and the module that the retire's check and
//! attribution pass run against in tests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use crate::retire::rows::Role;
use crate::retire::wire::{ListedSession, Registry, Resolution, SessionsPage};
use crate::retire::Host;
use crate::store::Store;

/// An agent and the cursor of one of its pages.
type PageKey = (String, Option<String>);

/// Entorhinal's answers, scripted per agent. A resolve answer list repeats
/// its last answer once used up.
#[derive(Default)]
pub(crate) struct Scripted {
    pub resolve: Mutex<HashMap<String, VecDeque<Resolution>>>,
    /// Pages by agent and cursor (`None` for the first page).
    pub pages: Mutex<HashMap<PageKey, Result<SessionsPage, String>>>,
    pub fleet: Mutex<Option<Result<Vec<String>, String>>>,
    pub resolves: AtomicUsize,
    /// Resolve calls that started, before waiting on `gate`.
    pub entered: AtomicUsize,
    pub calls: AtomicUsize,
    /// Held while a resolve should wait, so a test can bump during a check.
    pub gate: tokio::sync::Mutex<()>,
}

impl Scripted {
    pub(crate) fn answer(&self, agent: &str, answers: impl IntoIterator<Item = Resolution>) {
        self.resolve
            .lock()
            .unwrap()
            .insert(agent.into(), answers.into_iter().collect());
    }

    pub(crate) fn page(
        &self,
        agent: &str,
        cursor: Option<&str>,
        page: Result<SessionsPage, String>,
    ) {
        self.pages
            .lock()
            .unwrap()
            .insert((agent.into(), cursor.map(str::to_owned)), page);
    }
}

impl Registry for Arc<Scripted> {
    async fn resolve(&self, agent: &str) -> Resolution {
        self.entered.fetch_add(1, Ordering::SeqCst);
        drop(self.gate.lock().await);
        self.resolves.fetch_add(1, Ordering::SeqCst);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut answers = self.resolve.lock().unwrap();
        let Some(queue) = answers.get_mut(agent) else {
            return Resolution::Unknown;
        };
        if queue.len() > 1 {
            queue.pop_front().unwrap()
        } else {
            queue.front().cloned().unwrap_or(Resolution::Unknown)
        }
    }

    async fn sessions(&self, agent: &str, cursor: Option<&str>) -> Result<SessionsPage, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.pages
            .lock()
            .unwrap()
            .get(&(agent.to_owned(), cursor.map(str::to_owned)))
            .cloned()
            .unwrap_or(Ok(SessionsPage {
                sessions: Vec::new(),
                next_cursor: None,
            }))
    }

    async fn fleet(&self) -> Result<Vec<String>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.fleet.lock().unwrap().clone().unwrap_or(Ok(Vec::new()))
    }
}

/// The module's side: a `context.db` connection the writer jobs run on,
/// a real `sessions.db`, the sessions a move holds, the move Gate the
/// chats being deleted are held in, and the chats the check stopped.
pub(crate) struct TestHost {
    pub conn: Arc<Mutex<Connection>>,
    pub store: Arc<Store>,
    pub frozen: Mutex<HashSet<SessionRef>>,
    pub dropped: Mutex<Vec<SessionRef>>,
    pub gate: crate::agent_data::gate::Gate,
    /// Run when a chat is stopped, before the wait ends: a test writes the
    /// late rows of an in-flight job here.
    pub on_stop: Mutex<Option<LateWrite>>,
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
        }
    }
}

impl Host for Arc<TestHost> {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        let mut conn = self.conn.lock().unwrap();
        job(Some(&mut conn));
        true
    }

    fn frozen(&self, session: &SessionRef) -> bool {
        self.frozen.lock().unwrap().contains(session)
    }

    fn hold(&self, session: &SessionRef, shared_rows: bool) {
        self.gate.hold_deleting(session, shared_rows);
    }

    fn release(&self, session: &SessionRef) {
        self.gate.release_deleting(session);
    }

    fn stop(&self, session: &SessionRef) -> crate::retire::Stopped {
        self.dropped.lock().unwrap().push(session.clone());
        if let Some(late) = self.on_stop.lock().unwrap().as_mut() {
            late(&self.conn.lock().unwrap());
        }
        Box::pin(async {})
    }

    fn clear_sessions_db(&self, session: &SessionRef) -> Result<u64, String> {
        self.store.clear_session_counted(session)
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        self.store.session_holders(session)
    }

    fn all_runners(&self) -> Result<crate::retire::SessionRunners, String> {
        self.store.all_session_runners()
    }
}

/// A row Entorhinal lists.
pub(crate) fn listed(runner: Option<&str>, harness: &str, session: &str) -> ListedSession {
    ListedSession {
        runner: runner.map(str::to_owned),
        harness: Some(harness.into()),
        session: Some(session.into()),
        role: Role::Head,
    }
}

/// Give `sessions.db` a row of the session, as a loaded session has.
pub(crate) fn keep_state(store: &Store, session: &SessionRef) {
    let context: crate::memory_profile::MemoryContext = serde_json::from_value(
        serde_json::json!({"profile": {"state": "resolved"}, "stamp": null}),
    )
    .unwrap();
    store.keep_memory_context(session, context);
}
