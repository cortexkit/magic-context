//! Coalesced transcript indexing on its own thread and SQLite connection.
//! A session only posts a cursor; no runner read or index write runs on its worker.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::{Cursor, Detail, Entry, ReadPage, ReadRequest, SessionRef};
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::Notify;

use crate::client::{ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::reads::EntryReader;
use crate::storage_name::storage_of;

const PAGE_ENTRIES: u64 = 200;
const PAGE_BYTES: u64 = 64 * 1024;
const PAGES_PER_BATCH: usize = 4;
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(60);

use super::messages::{end_stopped, read_hold, write_hold, write_name, WriteOutcome, LEFT_BEHIND};
use mc_db::local_moves::LocalMoveHold;
use mc_db::search_gaps::{self, Gap, Reason};

#[derive(Debug)]
enum Progress<T> {
    Indexed(T),
    Stopped(LocalMoveHold),
    AppPaused,
}

type Admit = dyn Fn() -> bool + Send + Sync;

struct BatchReader<'a, C> {
    client: &'a C,
    admit: Option<&'a Admit>,
}

enum ReadError {
    AppPaused,
    TimedOut,
}

#[derive(Debug)]
struct AppPaused;

impl<C: EntryReader> BatchReader<'_, C> {
    fn admitted(&self) -> bool {
        self.admit.is_none_or(|admit| admit())
    }

    async fn read(
        &self,
        key: &SessionRef,
        request: ReadRequest,
    ) -> Result<Result<ReadPage, ClientError>, ReadError> {
        if !self.admitted() {
            return Err(ReadError::AppPaused);
        }
        let page = tokio::time::timeout(
            Duration::from_secs(10),
            self.client.read_entries(key, request),
        )
        .await;
        // Discard the result if the app disconnected during the read.
        if !self.admitted() {
            return Err(ReadError::AppPaused);
        }
        page.map_err(|_| ReadError::TimedOut)
    }
}

#[derive(Debug)]
struct BatchError {
    message: String,
    write_code: Option<&'static str>,
}

impl From<String> for BatchError {
    fn from(message: String) -> Self {
        Self {
            message,
            write_code: None,
        }
    }
}

impl From<&str> for BatchError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl BatchError {
    fn write(message: String, code: &'static str) -> Self {
        Self {
            message,
            write_code: Some(code),
        }
    }

    fn sqlite_write(error: rusqlite::Error) -> Self {
        let code = match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                "sqlite_lock"
            }
            _ => "sqlite_write_error",
        };
        Self::write(error.to_string(), code)
    }
}

#[derive(Clone)]
pub struct Mark {
    pub limits: crate::reads::Limits,
    pub read_wait: crate::reads::ReadWaitHandle,
    pub newest: Option<Cursor>,
    pub from: Option<u64>,
    pub reconcile: Option<u64>,
    /// Updates read by name that may have left the held window at a cut.
    pub named_changes: Vec<Entry>,
    pub base: u64,
    pub entries: Arc<Vec<Entry>>,
    pub is_subagent: bool,
}

#[derive(Default)]
struct Pending {
    instance: u64,
    mark: Option<Mark>,
    admit: Option<Arc<Admit>>,
    generation: u64,
    queued: bool,
    running: bool,
    error: Option<String>,
    warned_non_wal: bool,
    logged_move_hold: bool,
    activity: Activity,
    /// The Setup's wall-clock second selects which gaps to probe.
    after_setup: Option<u64>,
    repair: Option<Gap>,
}

impl Pending {
    fn admitted(&self) -> bool {
        self.admit.as_ref().is_none_or(|admit| admit())
    }
}

#[derive(Default)]
struct Activity {
    newest: Option<i64>,
    last_write: Option<Instant>,
}

impl Activity {
    fn indexed(&mut self, entry: &Entry) {
        let at = entry.written_at.min(i64::MAX as u64) as i64;
        self.newest = Some(self.newest.map_or(at, |previous| previous.max(at)));
    }

    fn publish(
        &mut self,
        conn: &mut Connection,
        key: &SessionRef,
        is_subagent: bool,
        now: Instant,
    ) -> rusqlite::Result<Progress<()>> {
        let Some(at) = self.newest else {
            return Ok(Progress::Indexed(()));
        };
        if self
            .last_write
            .is_some_and(|last| now.saturating_duration_since(last) < ACTIVITY_INTERVAL)
        {
            return Ok(Progress::Indexed(()));
        }
        let stored: Option<Option<i64>> = conn
            .query_row(
                "SELECT last_response_time FROM session_meta WHERE harness=?1 AND session_id=?2",
                params![key.harness, key.session],
                |row| row.get(0),
            )
            .optional()?;
        if stored.flatten().is_some_and(|stored| stored >= at) {
            self.newest = None;
            return Ok(Progress::Indexed(()));
        }
        // Presets without a summarizer classify new rows as subagents. Existing
        // classification and plugin cache/scheduler state remain untouched.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(hold) = write_hold(&tx, &key.harness, &key.session)? {
            end_stopped(tx, hold)?;
            return Ok(Progress::Stopped(hold));
        }
        use crate::preset::HistorySource;
        let source = if is_subagent {
            HistorySource::Subagent
        } else {
            HistorySource::Primary
        };
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO session_meta (harness, session_id, last_response_time, is_subagent) VALUES (?1, ?2, ?3, ?4)",
            params![key.harness, key.session, at, source.column_value()],
        )?;
        let updated = tx.execute(
            "UPDATE session_meta SET last_response_time=?3 WHERE harness=?1 AND session_id=?2 AND (last_response_time IS NULL OR last_response_time<?3)",
            params![key.harness, key.session, at],
        )?;
        tx.commit()?;
        if inserted + updated > 0 {
            self.last_write = Some(Instant::now());
        }
        self.newest = None;
        Ok(Progress::Indexed(()))
    }
}

#[derive(Default)]
struct State {
    serial: u64,
    sessions: HashMap<SessionRef, Pending>,
    paused: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    resumed: Condvar,
    changed: Notify,
}

pub struct Background {
    tx: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

enum Command {
    Work(SessionRef, u64),
    Historian(HistorianJob),
    /// A write another part of the module hands to this thread so that
    /// neither a session's worker nor an executor thread waits for it.
    Run(ContextJob),
    #[cfg(any(test, feature = "test-support"))]
    HistorianFence(tokio::sync::oneshot::Sender<Option<Result<(), String>>>),
    Stop,
}

/// A job [`ContextWriter`] runs on the background thread's own connection
/// to `mc.db`; `None` when the store can't be opened there.
pub type ContextJob = Box<dyn FnOnce(Option<&mut rusqlite::Connection>) + Send>;

type HistorianJob = Box<dyn FnOnce(&mut Connection) -> rusqlite::Result<()> + Send>;

/// Hands writes to the background thread's connection to `mc.db`.
#[derive(Clone, Debug)]
pub struct ContextWriter(mpsc::Sender<Command>);

impl ContextWriter {
    /// Queue `job`; `false` when the thread has stopped and the job was
    /// dropped without running.
    pub fn run(&self, job: ContextJob) -> bool {
        self.0.send(Command::Run(job)).is_ok()
    }

    /// Archive readers need the marker even though this chat never goes
    /// through the indexer's normal activity writes.
    pub fn record_clean_slate(&self, key: SessionRef) {
        self.run(Box::new(move |conn| {
            let Some(conn) = conn else { return };
            if let Err(error) = record_clean_slate(conn, &key) {
                tracing::warn!(target: "mc_module::search::background", session = %key.session, %error, "ck-mc: session: could not record the clean-slate history marker");
            }
        }));
    }
}

fn record_clean_slate(conn: &mut Connection, key: &SessionRef) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(hold) = write_hold(&tx, &key.harness, &key.session)? {
        return end_stopped(tx, hold);
    }
    // The old table keys by bare id. Never relabel a row another chat could own.
    tx.execute(
        "INSERT INTO session_meta (harness, session_id, is_subagent) VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO NOTHING",
        params![
            key.harness,
            key.session,
            crate::preset::HistorySource::CleanSlate.column_value()
        ],
    )?;
    tx.commit()
}

#[derive(Clone, Debug)]
pub struct HistorianWriter(mpsc::Sender<Command>);

impl HistorianWriter {
    /// A writer whose records go nowhere, for tests that read a run's
    /// record before it is written.
    #[cfg(any(test, feature = "test-support"))]
    pub fn detached() -> Self {
        Self(mpsc::channel().0)
    }

    pub fn record(&self, write: HistorianJob) {
        if self.0.send(Command::Historian(write)).is_err() {
            tracing::warn!(target: "mc_module::search::background", "ck-mc: historian telemetry not written: background writer stopped");
        }
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().paused = false;
        self.shared.resumed.notify_all();
        let _ = self.tx.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Background {
    #[cfg(any(test, feature = "test-support"))]
    pub fn new<C: RunnerClient>(
        client: Arc<C>,
        path: PathBuf,
        index: Arc<super::messages::IndexGeneration>,
    ) -> Self {
        Self::new_observed(client, path, index, Arc::default())
    }

    pub fn new_observed<C: RunnerClient>(
        client: Arc<C>,
        path: PathBuf,
        index: Arc<super::messages::IndexGeneration>,
        diagnostics: Arc<mc_base::log_findings::events::Events>,
    ) -> Self {
        // Client reconnects spawn reader/writer tasks on the current runtime.
        // They must belong to the module's continuously driven runtime, not
        // a private runtime parked whenever this thread waits for more work.
        let runtime = tokio::runtime::Handle::current();
        let (tx, rx) = mpsc::channel::<Command>();
        let shared = Arc::new(Shared::default());
        let own = shared.clone();
        let next = tx.clone();
        #[cfg(any(test, feature = "test-support"))]
        let observer = tests::take_work_observer();
        let thread = std::thread::Builder::new()
            .name("mc-message-index".into())
            .spawn(move || {
                #[cfg(any(test, feature = "test-support"))]
                let _log = observer.as_ref().map(|observer| observer.log.enter());
                // No caller waits on this thread's start, so it has no way to
                // report a failure.
                crate::thread_protection::protect_or_abort("message index");
                let mut db = None;
                #[cfg(any(test, feature = "test-support"))]
                let mut last_historian_write = None;
                while let Ok(command) = rx.recv() {
                    let (key, instance) = match command {
                        Command::Work(key, instance) => (key, instance),
                        Command::Stop => break,
                        #[cfg(any(test, feature = "test-support"))]
                        Command::HistorianFence(done) => {
                            let _ = done.send(last_historian_write.take());
                            continue;
                        }
                        Command::Run(job) => {
                            let opened = db.is_some() || {
                                match ContextDb::open_background(&path) {
                                    Ok(opened) => {
                                        db = Some(opened);
                                        true
                                    }
                                    Err(error) => {
                                        tracing::warn!(target: "mc_module::search::background", %error, "ck-mc: a background write could not open mc.db");
                                        false
                                    }
                                }
                            };
                            if !opened {
                                job(None);
                                continue;
                            }
                            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                db.as_ref().unwrap().with_connection(|conn| job(Some(conn)))
                            }));
                            if result.is_err() {
                                // A panic poisons the private connection lock;
                                // the next job opens a fresh connection.
                                db = None;
                                tracing::warn!(target: "mc_module::search::background", "ck-mc: a background write panicked");
                            }
                            continue;
                        }
                        Command::Historian(write) => {
                            let result = (|| {
                                if db.is_none() {
                                    db = Some(ContextDb::open_background(&path)?);
                                }
                                db.as_ref()
                                    .unwrap()
                                    .with_connection(write)
                                    .map_err(|error| error.to_string())
                            })();
                            if let Err(error) = &result {
                                tracing::warn!(target: "mc_module::search::background", %error, "ck-mc: historian telemetry not written");
                            }
                            #[cfg(any(test, feature = "test-support"))]
                            {
                                last_historian_write = Some(result);
                            }
                            continue;
                        }
                    };
                    let (mut mark, generation, mut activity, after_setup, mut repair, admit) = {
                        let mut state = own.state.lock().unwrap();
                        while state.paused {
                            state = own.resumed.wait(state).unwrap();
                        }
                        let Some(pending) = state
                            .sessions
                            .get_mut(&key)
                            .filter(|p| p.instance == instance)
                        else {
                            continue;
                        };
                        pending.queued = false;
                        if !pending.admitted() {
                            // Keep the dirty range for the next mark at Setup,
                            // but do not spin or make an idle waiter wait for it.
                            own.changed.notify_waiters();
                            continue;
                        }
                        pending.running = true;
                        (
                            pending.mark.take().expect("dirty search session"),
                            pending.generation,
                            std::mem::take(&mut pending.activity),
                            std::mem::take(&mut pending.after_setup),
                            pending.repair.take(),
                            pending.admit.clone(),
                        )
                    };
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(observer) = &observer {
                        observer.started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    // Open independently: a slow reader or SQLite commit must not
                    // own the foreground ContextDb mutex or a Tokio executor thread.
                    let reader = mark.read_wait.reader(client.as_ref());
                    let batch_reader = BatchReader { client: &reader, admit: admit.as_deref() };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if db.is_none() {
                            db = Some(ContextDb::open_background(&path)
                                .map_err(|error| BatchError::write(error, "store_open_error"))?);
                        }
                        db.as_ref().unwrap().with_connection(|conn| {
                            runtime.block_on(async {
                                let progress = batch(&batch_reader, conn, &index, &key, &mut mark, &mut activity).await?;
                                let Progress::Indexed(more) = progress else { return Ok(progress) };
                                let gaps = repair_gaps(
                                    &batch_reader, conn, &index, &key, &mark, after_setup, &mut repair,
                                ).await?;
                                Ok(match gaps {
                                    Progress::Indexed(repair_more) => Progress::Indexed(more || repair_more),
                                    stopped => stopped,
                                })
                            })
                        })
                    }));
                    let result = match result {
                        Ok(result) => result,
                        Err(panic) => {
                            // A panic poisons the private connection lock. A
                            // fresh connection lets the next dirty retry run.
                            db = None;
                            let message = panic
                                .downcast_ref::<&str>()
                                .copied()
                                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("unknown panic");
                            Err(BatchError::write(format!("search batch panicked: {message}"), "batch_panicked"))
                        }
                    };
                    let mut state = own.state.lock().unwrap();
                    let Some(pending) = state
                        .sessions
                        .get_mut(&key)
                        .filter(|p| p.instance == instance)
                    else {
                        own.changed.notify_waiters();
                        continue;
                    };
                    pending.running = false;
                    pending.activity = activity;
                    pending.repair = repair;
                    match result {
                        Ok(Progress::Indexed(more)) => {
                            pending.error = None;
                            pending.warned_non_wal = false;
                            if more && pending.mark.is_none() {
                                pending.mark = Some(mark);
                            } else if more {
                                let newer = pending.mark.take().unwrap();
                                pending.mark = Some(mark);
                                merge(&mut pending.mark, newer);
                            }
                        }
                        Ok(Progress::Stopped(hold)) => {
                            if !pending.logged_move_hold {
                                if hold == LocalMoveHold::Retired {
                                    tracing::info!(target: "mc_module::search::background", runner=%key.runner, harness=%key.harness, session=%key.session, "ck-mc: session: background search indexing stopped for a chat a retire is deleting");
                                } else if hold == LocalMoveHold::IndexOwned {
                                    tracing::warn!(target: "mc_module::search::background", runner=%key.runner, harness=%key.harness, session=%key.session, "ck-mc: session: search indexing stopped because another harness owns the chat's message index");
                                } else {
                                    tracing::info!(target: "mc_module::search::background", runner=%key.runner, harness=%key.harness, session=%key.session, reason=hold.code(), "ck-mc: session: background search indexing stopped for a local move");
                                }
                                pending.logged_move_hold = true;
                            }
                            // A notice can arrive while a batch owns the
                            // indexer. Its work belongs to the held name too.
                            pending.mark = None;
                            pending.after_setup = None;
                            pending.repair = None;
                            pending.error = None;
                            pending.activity = Activity::default();
                        }
                        Ok(Progress::AppPaused) => {
                            let newer = pending.mark.take();
                            pending.mark = Some(mark);
                            if let Some(newer) = newer {
                                merge(&mut pending.mark, newer);
                            }
                            pending.after_setup = pending.after_setup.or(after_setup);
                            pending.error = None;
                        }
                        Err(BatchError { message: error, write_code }) => {
                            if pending.generation == generation {
                                if let Some(code) = write_code {
                                    diagnostics.index_write_failed(&key, code);
                                }
                            }
                            let non_wal = error.contains("context_wal_required:");
                            if !reader.wait_logged() && (!non_wal || !pending.warned_non_wal) {
                                tracing::warn!(target: "mc_module::search::background",
                                    session = %key.session,
                                    %error,
                                    "ck-mc: session: updating the background search index failed"
                                );
                            }
                            pending.warned_non_wal |= non_wal;
                            pending.error = Some(error);
                            let newer = pending.mark.take();
                            pending.mark = Some(mark);
                            if let Some(newer) = newer {
                                merge(&mut pending.mark, newer);
                            }
                        }
                    }
                    // A failed batch stays dirty but does not spin on a locked DB.
                    // A newer notice retries it; successful bounded catch-up yields
                    // to the other sessions already in the queue between batches.
                    if pending.mark.is_some()
                        && pending.admitted()
                        && (pending.error.is_none() || pending.generation != generation)
                    {
                        pending.queued = true;
                        if next.send(Command::Work(key, instance)).is_err() {
                            break;
                        }
                    }
                    own.changed.notify_waiters();
                }
            })
            .expect("background search worker");
        Self {
            tx,
            shared,
            thread: Some(thread),
        }
    }

    pub fn mark(&self, key: &SessionRef, mark: Mark) {
        self.enqueue(key, mark, None);
    }

    pub fn mark_setup(&self, key: &SessionRef, mark: Mark) {
        self.enqueue(key, mark, Some(setup_second()));
    }

    pub fn mark_when(&self, key: &SessionRef, mark: Mark, setup: bool, admit: Arc<Admit>) {
        self.enqueue_when(key, mark, setup.then(setup_second), Some(admit));
    }

    fn enqueue(&self, key: &SessionRef, mark: Mark, setup: Option<u64>) {
        self.enqueue_when(key, mark, setup, None);
    }

    fn enqueue_when(
        &self,
        key: &SessionRef,
        mark: Mark,
        setup: Option<u64>,
        admit: Option<Arc<Admit>>,
    ) {
        let mut state = self.shared.state.lock().unwrap();
        if !state.sessions.contains_key(key) {
            state.serial = state.serial.wrapping_add(1);
            let instance = state.serial;
            state.sessions.insert(
                key.clone(),
                Pending {
                    instance,
                    ..Pending::default()
                },
            );
        }
        let p = state.sessions.get_mut(key).unwrap();
        if setup.is_some() {
            p.after_setup = setup;
        }
        p.admit = admit;
        merge(&mut p.mark, mark);
        p.generation += 1;
        p.error = None;
        if !p.queued && !p.running && p.admitted() {
            p.queued = true;
            if self
                .tx
                .send(Command::Work(key.clone(), p.instance))
                .is_err()
            {
                p.queued = false;
                p.error = Some("search worker stopped".into());
            }
        }
    }

    pub fn historian_writer(&self) -> HistorianWriter {
        HistorianWriter(self.tx.clone())
    }

    /// A handle that queues writes on this thread's connection.
    pub fn context_writer(&self) -> ContextWriter {
        ContextWriter(self.tx.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn historian_idle(&self) -> Option<Result<(), String>> {
        let (done, answer) = tokio::sync::oneshot::channel();
        assert!(self.tx.send(Command::HistorianFence(done)).is_ok());
        answer.await.expect("historian writer fence")
    }

    pub fn forget(&self, key: &SessionRef) {
        self.shared.state.lock().unwrap().sessions.remove(key);
        self.shared.changed.notify_waiters();
    }

    pub fn session_guard(&self, key: SessionRef) -> SessionGuard<'_> {
        SessionGuard {
            background: self,
            key,
        }
    }

    /// A test/maintenance fence, never used by a notice, compaction.ride request
    /// for an immediately needed view, or pre-user hook.
    pub async fn idle(&self, key: &SessionRef) -> Result<(), String> {
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.shared.state.lock().unwrap();
                let Some(p) = state.sessions.get(key) else {
                    return Ok(());
                };
                if !p.queued && !p.running {
                    return p.error.clone().map_or(Ok(()), Err);
                }
            }
            changed.await;
        }
    }

    #[cfg(feature = "notice-cost-timing")]
    pub fn pause(&self, paused: bool) {
        let mut state = self.shared.state.lock().unwrap();
        assert!(
            !paused || state.sessions.values().all(|p| !p.running),
            "drain search before pausing its CPU measurement"
        );
        state.paused = paused;
        self.shared.resumed.notify_all();
    }
}

fn setup_second() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn merge(held: &mut Option<Mark>, mut next: Mark) {
    if let Some(old) = held.as_mut().filter(|old| !old.named_changes.is_empty()) {
        next.named_changes = std::mem::take(&mut old.named_changes)
            .into_iter()
            .chain(next.named_changes)
            .map(|entry| (entry.mid.clone(), entry))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_values()
            .collect();
    }
    let from = held
        .as_ref()
        .and_then(|old| old.from)
        .into_iter()
        .chain(next.from)
        .min();
    let reconcile = held
        .as_ref()
        .and_then(|old| old.reconcile)
        .into_iter()
        .chain(next.reconcile)
        .min();
    next.named_changes.retain_mut(|entry| {
        if from.is_some_and(|from| entry.ordinal >= from) {
            return false;
        }
        // Even a snapshot that holds the row can be replaced before the
        // worker wakes, so keep the pending update until the write runs.
        if let Ok(at) = next
            .entries
            .binary_search_by_key(&entry.ordinal, |entry| entry.ordinal)
        {
            if next.entries[at].mid == entry.mid {
                *entry = next.entries[at].clone();
            }
        }
        true
    });
    if let Some(old) = held {
        old.from = from;
        old.reconcile = reconcile;
        old.named_changes = next.named_changes;
        old.newest = next.newest;
        old.base = next.base;
        old.entries = next.entries;
        old.is_subagent = next.is_subagent;
        old.read_wait = next.read_wait;
    } else {
        *held = Some(next);
    }
}

pub struct SessionGuard<'a> {
    background: &'a Background,
    key: SessionRef,
}
impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.background.forget(&self.key);
    }
}

async fn batch<C: EntryReader>(
    reader: &BatchReader<'_, C>,
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    mark: &mut Mark,
    activity: &mut Activity,
) -> Result<Progress<bool>, BatchError> {
    if !reader.admitted() {
        return Ok(Progress::AppPaused);
    }
    // A chat that is being moved to another name, or has moved away, has a
    // move record in the store, and nothing may be indexed for it. Check
    // that first, so such a chat costs no runner read and no write lock. If
    // the mover writes its record after this read, the check inside the
    // write transaction sees it.
    if let Some(hold) = read_hold(conn, &key.harness, &key.session).map_err(|e| e.to_string())? {
        return Ok(Progress::Stopped(hold));
    }
    let progress = index_batch(reader, conn, index, key, mark, activity).await?;
    if !matches!(progress, Progress::Indexed(_)) {
        return Ok(progress);
    }
    if !reader.admitted() {
        return Ok(Progress::AppPaused);
    }
    if let Progress::Stopped(hold) = activity
        .publish(conn, key, mark.is_subagent, Instant::now())
        .map_err(BatchError::sqlite_write)?
    {
        return Ok(Progress::Stopped(hold));
    }
    Ok(progress)
}

async fn index_batch<C: EntryReader>(
    reader: &BatchReader<'_, C>,
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    mark: &mut Mark,
    activity: &mut Activity,
) -> Result<Progress<bool>, BatchError> {
    let _timing = crate::notice_cost_timing::span("search.background_batch");
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(BatchError::write(
            format!("context_wal_required: indexer found {mode}"),
            "wal_required",
        ));
    }
    let session = &key.session;
    let dirty: u64 = conn
        .query_row(
            "SELECT dirty_floor_ordinal FROM message_history_index WHERE session_id=?1",
            [session],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(0)
        .max(0) as u64;
    if let Some(from) = mark
        .from
        .into_iter()
        .chain((dirty > 0).then_some(dirty))
        .min()
    {
        mark.named_changes.retain(|entry| entry.ordinal < from);
        for _ in 0..PAGES_PER_BATCH {
            if !reader.admitted() {
                return Ok(Progress::AppPaused);
            }
            match truncate_chunk(conn, index, key, from).map_err(BatchError::sqlite_write)? {
                Progress::Indexed(true) => break,
                Progress::Indexed(false) => (),
                Progress::Stopped(hold) => return Ok(Progress::Stopped(hold)),
                Progress::AppPaused => return Ok(Progress::AppPaused),
            }
        }
        let remaining: i64 = conn
            .query_row(
                "SELECT dirty_floor_ordinal FROM message_history_index WHERE session_id=?1",
                [session],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if remaining > 0 {
            return Ok(Progress::Indexed(true));
        }
        mark.from = None;
    }
    let newest = mark.newest.as_ref().map_or(0, |cursor| cursor.ordinal);
    let mut watermark = super::messages::watermark(conn, session)
        .map_err(|e| e.to_string())?
        .max(0) as u64;
    if watermark > newest {
        mark.from = Some(mark.base.min(newest + 1));
        return Ok(Progress::Indexed(true));
    }
    // Setup and notices already supplied these compact entries. Compare only
    // their changed range; no runner read is needed to reconcile this window.
    if let Some(from) = mark.reconcile.take() {
        let start = mark.entries.partition_point(|entry| entry.ordinal < from);
        match super::messages::reconcile(conn, index, &key.harness, session, &mark.entries[start..])
        {
            Ok(WriteOutcome::Written) => (),
            Ok(WriteOutcome::Stopped(hold)) => return Ok(Progress::Stopped(hold)),
            Err(error) => {
                mark.reconcile = Some(from);
                return Err(BatchError::sqlite_write(error));
            }
        }
    }
    if !mark.named_changes.is_empty() {
        match super::messages::reconcile_named(
            conn,
            index,
            &key.harness,
            session,
            &mark.named_changes,
        ) {
            Ok(WriteOutcome::Written) => mark.named_changes.clear(),
            Ok(WriteOutcome::Stopped(hold)) => return Ok(Progress::Stopped(hold)),
            Err(error) => return Err(BatchError::sqlite_write(error)),
        }
    }
    // The supplied tip may already be indexed, including a streamed reply
    // reconciled above or activity held by the write-rate limit.
    if let Some(entry) = mark.entries.iter().rev().find(|e| e.ordinal <= watermark) {
        activity.indexed(entry);
    }
    for _ in 0..PAGES_PER_BATCH {
        if !reader.admitted() {
            return Ok(Progress::AppPaused);
        }
        if watermark >= newest {
            return Ok(Progress::Indexed(false));
        }
        let next = watermark + 1;
        let start = mark.entries.partition_point(|entry| entry.ordinal < next);
        let cached = &mark.entries[start..];
        let updated = if cached.first().is_some_and(|entry| entry.ordinal == next) {
            let end = cached
                .partition_point(|entry| entry.ordinal <= newest)
                .min(PAGE_ENTRIES as usize);
            index_page(conn, index, key, &cached[..end], activity)?
        } else {
            // Only a missing durable range can require older transcript I/O.
            // Limit the read to that gap, stopping before the cached window.
            let before_cached = cached.first().map_or(newest + 1, |entry| entry.ordinal);
            let limit = PAGE_ENTRIES.min(before_cached.saturating_sub(next));
            if limit == 0 {
                return Err("search snapshot contains an ordinal gap".into());
            }
            let mut request = mark.limits.after(
                (watermark > 0).then_some(watermark),
                Some(limit),
                Detail::Compact,
            );
            request.max_bytes = Some(request.max_bytes.unwrap_or(PAGE_BYTES).min(PAGE_BYTES));
            let page = match reader.read(key, request).await {
                Err(ReadError::AppPaused) => return Ok(Progress::AppPaused),
                Err(ReadError::TimedOut) => return Err("search gap read timed out".into()),
                Ok(Ok(page)) => page,
                Ok(Err(error)) => {
                    let Some(mut gap) = lasting_gap(&error, next, newest) else {
                        return Err(error.to_string().into());
                    };
                    // The entries held here can be indexed without a read.
                    gap.through = gap.through.min(before_cached - 1);
                    match skip_gap(conn, key, gap)? {
                        Progress::Indexed(()) => watermark = gap.through,
                        Progress::Stopped(hold) => return Ok(Progress::Stopped(hold)),
                        Progress::AppPaused => return Ok(Progress::AppPaused),
                    }
                    continue;
                }
            };
            crate::reads::check_page(key, (watermark > 0).then_some(watermark), &page)
                .map_err(|e| e.to_string())?;
            let actual_newest = page.head.newest.as_ref().map_or(0, |cursor| cursor.ordinal);
            if actual_newest < newest {
                mark.newest = page.head.newest;
                mark.from = Some(mark.base.min(actual_newest + 1));
                return Ok(Progress::Indexed(true));
            }
            let entries: Vec<_> = page
                .entries
                .into_iter()
                .take_while(|entry| entry.ordinal < before_cached && entry.ordinal <= newest)
                .collect();
            if entries.is_empty() {
                return Err("search gap read made no progress".into());
            }
            for (offset, entry) in entries.iter().enumerate() {
                if entry.ordinal != next + offset as u64 {
                    return Err("search gap read contains an ordinal gap".into());
                }
            }
            index_page(conn, index, key, &entries, activity)?
        };
        let updated = match updated {
            Progress::Indexed(updated) => updated,
            Progress::Stopped(hold) => return Ok(Progress::Stopped(hold)),
            Progress::AppPaused => return Ok(Progress::AppPaused),
        };
        if updated <= watermark {
            return Err("search index made no progress".into());
        }
        watermark = updated;
    }
    Ok(Progress::Indexed(watermark < newest))
}

async fn repair_gaps<C: EntryReader>(
    reader: &BatchReader<'_, C>,
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    mark: &Mark,
    after_setup: Option<u64>,
    repair: &mut Option<Gap>,
) -> Result<Progress<bool>, BatchError> {
    if mark.from.is_some() {
        *repair = None;
        return Ok(Progress::Indexed(false));
    }
    if let Some(seconds) = after_setup.filter(|_| repair.is_none()) {
        let gaps = search_gaps::read(conn, &key.session).map_err(BatchError::sqlite_write)?;
        if gaps.is_empty() {
            return Ok(Progress::Indexed(false));
        }
        // Two neighboring ranges per Setup. Reopening at a different second
        // can find a later recovered range even if the oldest never returns.
        let start = (seconds % gaps.len() as u64) as usize;
        for gap in gaps
            .iter()
            .copied()
            .cycle()
            .skip(start)
            .take(gaps.len().min(2))
        {
            let page = match read_gap_page(reader, key, mark.limits, gap, 1).await {
                Ok(page) => page,
                Err(AppPaused) => return Ok(Progress::AppPaused),
            };
            if let Some(page) = page {
                *repair = Some(gap);
                match repair_page(conn, index, key, gap, &page)? {
                    Progress::Indexed(rest) => *repair = rest,
                    Progress::Stopped(hold) => return Ok(Progress::Stopped(hold)),
                    Progress::AppPaused => return Ok(Progress::AppPaused),
                }
                break;
            }
        }
    }
    for _ in 0..PAGES_PER_BATCH {
        let Some(gap) = *repair else { break };
        let count = PAGE_ENTRIES.min(gap.through - gap.first + 1);
        let page = match read_gap_page(reader, key, mark.limits, gap, count).await {
            // Adjacent parts with the same refusal can share one range. A
            // failed wider read need not mean its first message is still lost.
            Ok(None) if count > 1 => read_gap_page(reader, key, mark.limits, gap, 1).await,
            other => other,
        };
        let Ok(page) = page else {
            return Ok(Progress::AppPaused);
        };
        let Some(page) = page else {
            *repair = None;
            break;
        };
        match repair_page(conn, index, key, gap, &page)? {
            Progress::Indexed(rest) => *repair = rest,
            Progress::Stopped(hold) => return Ok(Progress::Stopped(hold)),
            Progress::AppPaused => return Ok(Progress::AppPaused),
        }
    }
    Ok(Progress::Indexed(repair.is_some()))
}

async fn read_gap_page<C: EntryReader>(
    reader: &BatchReader<'_, C>,
    key: &SessionRef,
    limits: crate::reads::Limits,
    gap: Gap,
    limit: u64,
) -> Result<Option<Vec<Entry>>, AppPaused> {
    let after = gap.first.checked_sub(1).filter(|after| *after > 0);
    let mut request = limits.after(after, Some(limit), Detail::Compact);
    request.max_bytes = Some(request.max_bytes.unwrap_or(PAGE_BYTES).min(PAGE_BYTES));
    let page = match reader.read(key, request).await {
        Ok(Ok(page)) => page,
        Err(ReadError::AppPaused) => return Err(AppPaused),
        Ok(Err(_)) | Err(ReadError::TimedOut) => return Ok(None),
    };
    if crate::reads::check_page(key, after, &page).is_err() {
        return Ok(None);
    }
    Ok((!page.entries.is_empty()
        && page.entries.len() as u64 <= limit
        && page.entries.iter().enumerate().all(|(offset, entry)| {
            entry.ordinal == gap.first + offset as u64 && entry.ordinal <= gap.through
        }))
    .then_some(page.entries))
}

fn repair_page(
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    gap: Gap,
    page: &[Entry],
) -> Result<Progress<Option<Gap>>, BatchError> {
    match super::messages::restore_gap_page(conn, index, key, gap, page)
        .map_err(BatchError::sqlite_write)?
    {
        Some(WriteOutcome::Stopped(hold)) => Ok(Progress::Stopped(hold)),
        Some(WriteOutcome::Written) => {
            let first = page.last().unwrap().ordinal + 1;
            Ok(Progress::Indexed(
                (first <= gap.through).then_some(Gap { first, ..gap }),
            ))
        }
        None => Ok(Progress::Indexed(None)),
    }
}

fn lasting_gap(error: &ClientError, next: u64, newest: u64) -> Option<Gap> {
    if error.code.as_deref() != Some("sealed_part_unreadable") {
        return None;
    }
    let detail = error.detail.as_ref()?;
    let through = detail.get("through")?.as_u64()?;
    if !(next..=newest).contains(&through) {
        return None;
    }
    Some(Gap {
        first: next,
        through,
        reason: Reason::lasting(detail.get("reason")?.as_str()?)?,
    })
}

fn skip_gap(conn: &mut Connection, key: &SessionRef, gap: Gap) -> Result<Progress<()>, BatchError> {
    use super::messages::{set_watermark, watermark};

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(BatchError::sqlite_write)?;
    if let Err(hold) =
        write_name(&tx, &key.harness, &key.session).map_err(BatchError::sqlite_write)?
    {
        end_stopped(tx, hold).map_err(BatchError::sqlite_write)?;
        return Ok(Progress::Stopped(hold));
    }
    let last = watermark(&tx, &key.session).map_err(|e| e.to_string())?;
    if last.max(0) as u64 != gap.first - 1 {
        return Err("search index changed while reading a sealed part".into());
    }
    search_gaps::append(&tx, &key.session, gap).map_err(BatchError::sqlite_write)?;
    let through =
        mc_base::storage_values::bind_unsigned(gap.through).map_err(BatchError::sqlite_write)?;
    set_watermark(&tx, &key.harness, &key.session, through).map_err(BatchError::sqlite_write)?;
    tx.commit().map_err(BatchError::sqlite_write)?;
    tracing::warn!(target: "mc_module::search::background", session = %key.session,
        first = gap.first, through = gap.through, reason = gap.reason.code(),
        "ck-mc: session: search indexing skipped an unreadable sealed part");
    Ok(Progress::Indexed(()))
}

fn index_page(
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    entries: &[Entry],
    activity: &mut Activity,
) -> Result<Progress<u64>, BatchError> {
    if let WriteOutcome::Stopped(hold) =
        super::messages::index_with_generation(conn, index, &key.harness, &key.session, entries)
            .map_err(BatchError::sqlite_write)?
    {
        return Ok(Progress::Stopped(hold));
    }
    let watermark = super::messages::watermark(conn, &key.session)
        .map_err(|e| e.to_string())?
        .max(0) as u64;
    if let Some(entry) = entries.iter().rev().find(|e| e.ordinal <= watermark) {
        activity.indexed(entry);
    }
    Ok(Progress::Indexed(watermark))
}

/// Invalidation itself is bounded, not just subsequent inserts. The durable
/// dirty floor survives a process stopping between deletion chunks.
fn truncate_chunk(
    conn: &mut Connection,
    index: &super::messages::IndexGeneration,
    key: &SessionRef,
    from: u64,
) -> rusqlite::Result<Progress<bool>> {
    use super::messages::row_map::delete_mapped;

    let from = from.max(1);
    let (name, legacy, tx) = loop {
        let Some(name) = storage_of(conn, &key.harness, &key.session)? else {
            return Ok(Progress::Stopped(LEFT_BEHIND));
        };
        let legacy = index.legacy_rows(conn, name.id())?.truncation_page(
            conn,
            name.id(),
            from as i64,
            PAGE_ENTRIES as usize,
        )?;
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        match write_name(&tx, &key.harness, &key.session)? {
            Err(hold) => {
                end_stopped(tx, hold)?;
                return Ok(Progress::Stopped(hold));
            }
            // A move changed where the chat's rows are: read them again.
            Ok(now) if now != name => continue,
            Ok(_) => break (name, legacy, tx),
        }
    };
    tx.execute("INSERT INTO message_history_index (session_id,last_indexed_ordinal,dirty_floor_ordinal,updated_at,harness) VALUES (?1,0,?2,0,?3) ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal=MIN(last_indexed_ordinal,excluded.dirty_floor_ordinal-1), dirty_floor_ordinal=excluded.dirty_floor_ordinal", params![key.session, from as i64, key.harness])?;
    search_gaps::truncate(&tx, &key.session, from)?;
    let mut through = i64::MAX;
    // Imported text can have a map entry without a source record. Bound both
    // tables so that either kind of suffix takes multiple small commits.
    for table in ["message_history_source", "message_fts_rowid_map"] {
        let bound: Option<i64> = tx
            .prepare_cached(&format!(
                "SELECT MAX(message_ordinal) FROM (SELECT message_ordinal FROM {table}
             WHERE session_id=?1 AND message_ordinal>=?2 ORDER BY message_ordinal LIMIT ?3)"
            ))?
            .query_row(
                params![
                    name.id(),
                    from as i64,
                    mc_base::storage_values::bind_unsigned(PAGE_ENTRIES)?
                ],
                |r| r.get(0),
            )?;
        through = through.min(bound.unwrap_or(i64::MAX));
    }
    let index_changed = delete_mapped(&tx, name.id(), from as i64, through)?;
    let (legacy_remains, legacy_changed) =
        legacy.delete(&tx, name.id(), from as i64, through, PAGE_ENTRIES as usize)?;
    let legacy_remains = legacy_remains || legacy.has_after(through);
    tx.execute("DELETE FROM message_history_source WHERE session_id=?1 AND message_ordinal BETWEEN ?2 AND ?3", params![name.id(),from as i64,through])?;
    let remains: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM message_history_source WHERE session_id=?1 AND message_ordinal>=?2)
        OR EXISTS(SELECT 1 FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal>=?2)", params![name.id(),from as i64], |r|r.get(0))?;
    if !remains && !legacy_remains {
        tx.execute(
            "UPDATE message_history_index SET dirty_floor_ordinal=0 WHERE session_id=?1",
            [&key.session],
        )?;
    }
    index.commit(tx, index_changed || legacy_changed)?;
    index.note_rebuild(name.id());
    Ok(Progress::Indexed(!remains && !legacy_remains))
}

#[cfg(any(test, feature = "test-support"))]
#[path = "background_tests.rs"]
mod tests;

#[cfg(any(test, feature = "test-support"))]
pub use tests::{
    exercise_move_marks, index_moved_window, replace_move_test_suffix, run_indexer, truncate,
};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use super::tests::{entries, last_active, Fake, Fixture};
}
