//! Stand-ins for Entorhinal's list and the module that the retire runs
//! against in tests.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use crate::agent_data::journal::Imports;
use crate::retire::listing::{HeldBy, Listing, RetiredChat, RetiredChats};
use crate::retire::Host;
use crate::store::Store;

/// Entorhinal's list, scripted: each read takes the next listing, and the
/// last one repeats once the script is used up. With no script every read
/// is complete, caught up and empty.
#[derive(Default)]
pub(crate) struct Listed {
    pub script: Mutex<VecDeque<Listing>>,
    pub reads: std::sync::atomic::AtomicUsize,
}

impl Listed {
    pub(crate) fn with(listings: impl IntoIterator<Item = Listing>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(listings.into_iter().collect()),
            reads: Default::default(),
        })
    }

    pub(crate) fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl RetiredChats for Arc<Listed> {
    async fn read(&self) -> Listing {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut script = self.script.lock().unwrap();
        if script.len() > 1 {
            script.pop_front().unwrap()
        } else {
            script.front().cloned().unwrap_or(Listing::Complete {
                chats: Vec::new(),
                caught_up: true,
            })
        }
    }
}

/// A list that names nothing.
pub(crate) fn nothing_listed() -> Arc<Listed> {
    Arc::new(Listed::default())
}

/// A chat opened here, started under `agent` and retired as `retired`.
pub(crate) fn opened(retired: &str, agent: &str, harness: &str, session: &str) -> RetiredChat {
    RetiredChat {
        retired_agent_id: retired.into(),
        agent_id: agent.into(),
        opened_here: true,
        harness: Some(harness.into()),
        session: Some(session.into()),
        ref_kind: "opencode2-session".into(),
        reference: format!("ref-{harness}-{session}"),
        role: None,
        also_held_by: Vec::new(),
    }
}

/// A chat moved here under `(ref_kind, reference)` and never opened here.
pub(crate) fn unopened(retired: &str, ref_kind: &str, reference: &str) -> RetiredChat {
    RetiredChat {
        retired_agent_id: retired.into(),
        agent_id: retired.into(),
        opened_here: false,
        harness: None,
        session: None,
        ref_kind: ref_kind.into(),
        reference: reference.into(),
        role: None,
        also_held_by: Vec::new(),
    }
}

/// `chat` with another agent holding its id under `harness`.
pub(crate) fn held_by(mut chat: RetiredChat, agent: &str, harness: &str) -> RetiredChat {
    chat.also_held_by.push(HeldBy {
        agent_id: agent.into(),
        harness: harness.into(),
    });
    chat
}

/// A complete read listing `chats`.
pub(crate) fn complete(chats: Vec<RetiredChat>, caught_up: bool) -> Listing {
    Listing::Complete { chats, caught_up }
}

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
    /// The sessions a move put into a stream on Engram's door.
    pub streamed: Mutex<Vec<SessionRef>>,
    /// What the move journal's activated imports answer.
    pub imports: Mutex<Imports>,
    /// Run once, after the first read of a chat's `sessions.db` holders has
    /// been answered: a test adds a holder or a plan write here, between a
    /// round's look for holders and its decision.
    pub after_holders: Mutex<Option<AfterHolders>>,
    /// Run after a writer job has returned and released its connection.
    pub after_write: Mutex<Option<AfterWrite>>,
    /// Record the order and cost of store jobs when a test asks for it.
    pub events: Mutex<Option<Vec<HostEvent>>>,
}

/// What [`TestHost::after_holders`] runs.
pub(crate) type AfterHolders = Box<dyn FnOnce(&TestHost) + Send>;

type AfterWrite = Box<dyn Fn(&TestHost) + Send>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostEvent {
    Writer(Duration),
    Imports,
    Holders(String),
    UnknownSessionTables,
}

/// Rows a test writes as an in-flight job of a chat being stopped would.
pub(crate) type LateWrite = Box<dyn FnMut(&Connection) + Send>;

impl TestHost {
    pub(crate) fn new(conn: Connection, dir: &std::path::Path) -> Self {
        crate::retire::metadata::test_guard::install_after_lazy_open(&conn);
        Self {
            conn: Arc::new(Mutex::new(conn)),
            store: Arc::new(Store::open(&dir.join("sessions.db")).unwrap()),
            frozen: Mutex::default(),
            dropped: Mutex::default(),
            gate: crate::agent_data::gate::Gate::default(),
            on_stop: Mutex::default(),
            discard_answers: Mutex::default(),
            discarded: Mutex::default(),
            streamed: Mutex::default(),
            imports: Mutex::new(Imports::Read(Vec::new())),
            after_holders: Mutex::default(),
            after_write: Mutex::default(),
            events: Mutex::default(),
        }
    }

    fn observe(&self, event: impl FnOnce() -> HostEvent) {
        if let Some(events) = self.events.lock().unwrap().as_mut() {
            events.push(event());
        }
    }
}

impl Host for Arc<TestHost> {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        {
            let mut conn = self.conn.lock().unwrap();
            let started = Instant::now();
            job(Some(&mut conn));
            let held = started.elapsed();
            self.observe(|| HostEvent::Writer(held));
        }
        if let Some(after) = self.after_write.lock().unwrap().as_ref() {
            after(self);
        }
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
            .clear_session_overwriting(&SessionRef::new(runner, harness, session))
    }

    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        self.observe(|| HostEvent::Holders(session.to_owned()));
        let holders = self.store.session_holders(session);
        let hook = self.after_holders.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(self);
        }
        holders
    }

    fn unknown_session_tables(&self) -> Result<Vec<String>, String> {
        self.observe(|| HostEvent::UnknownSessionTables);
        self.store.unknown_tables()
    }

    fn reset_sessions_log(&self) -> Result<crate::retire::wal::Reset, String> {
        self.store.reset_log()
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

    fn imports(&self) -> Imports {
        self.observe(|| HostEvent::Imports);
        self.imports.lock().unwrap().clone()
    }

    fn streamed(&self, names: &[(String, String)]) -> Vec<SessionRef> {
        let mut streamed = self.streamed.lock().unwrap().clone();
        streamed.retain(|one| names.contains(&(one.harness.clone(), one.session.clone())));
        streamed
    }
}

/// Delete, as a decided retire would, every chat id recorded at Setup for
/// `agent`: the delete itself, without the decision that leads to it. Each
/// chat's outcome, or the error that cut its delete off.
pub(crate) async fn delete_recorded<L: RetiredChats, H: Host>(
    retire: &Arc<crate::retire::Retire<L, H>>,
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
        let named = std::collections::BTreeSet::from([agent.to_owned()]);
        done.push(retire.delete_chat(agent, &session, &named).await);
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
