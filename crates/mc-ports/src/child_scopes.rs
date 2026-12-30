//! ck-mc's own project scopes, under which its child sessions run.
//!
//! A summarizer run happens in a child session of ck-mc's own on the
//! session's runner. The runner creates that child on its first send, in the
//! folder of the scope the route was opened under, and refuses a scope with
//! no folder (THALAMUS's runner: `invalid_params {field: scope, problem:
//! workdir_required}`). ck-mc scopes carry the project folder as `workdir`
//! and list the runners allowed to use them. Lab sessions offering
//! `sidekick` use a separate Worker scope for the same folder.
//!
//! The daemon's `scope.sync` replaces an owner's whole set of scopes, so
//! every sync carries the ordinary folders and projects seen so far, plus
//! active lab scopes. A side-chat binding remembers which record is its own.
//! Ordinary records survive a restart: a child accepts later sends only under
//! the scope it was created with, and a sync that omits that scope ends it.

mod durable;
mod linked;
mod serial;
#[cfg(test)]
use durable::KEY_PREFIX as STORE_KEY_PREFIX;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subc_client_rs::{async_trait, ModuleHandle, ScopeCallError};
use subc_protocol::scope::{
    ParentState, ScopeCarrier, ScopeKind, ScopeParent, ScopeRecord, ScopeRecordOutcome,
    ScopeRecordResult, ScopeSelector, ScopeStamp, ScopeStatus, SCOPE_BILLED_TO_PARENT_CAPABILITY,
};
use subc_protocol::Principal;

use crate::client::{Child, Payer};
use cortexkit_role_compaction::read::SessionRef;

const SIDE_CHAT_IDLE_MS: u64 = 60 * 60 * 1000;
const SWEEP_INTERVAL_MS: u64 = 60 * 1000;
/// How old a side chat's stored last use may get. Every call of the side chat
/// counts as a use, and each write waits for the disk, so most only compare.
const LAST_USE_MS: u64 = SIDE_CHAT_IDLE_MS / 6;
const MAX_EPOCH_RAISES: usize = 3;

tokio::task_local! {
    /// An opted-in lab uses a Worker scope for the runner session, including
    /// its catalog preflight and cancellation. Reader discovery runs first
    /// under the ordinary scope.
    /// A separately spawned task does not inherit this task-local value.
    pub static LAB_WORKER_SCOPE: Arc<WorkerScope>;
}

pub struct WorkerScopeGuard(pub Arc<WorkerScope>);

impl Drop for WorkerScopeGuard {
    fn drop(&mut self) {
        // If the run unwinds before it can sync, leave removal to the next sync.
        self.0.mark_ended();
    }
}

/// Identity and lifetime of one Worker scope. An ended scope cannot be reopened.
pub struct WorkerScope {
    key: ScopeKey,
    attempted: Arc<AtomicBool>,
    ended: Mutex<Option<ScopeError>>,
    pub capabilities: Arc<crate::runner_capabilities::RunnerCapabilities>,
}

impl WorkerScope {
    pub fn check_project_id(project: &str) -> Result<(), ScopeError> {
        if !(1..=128).contains(&project.len()) || !project.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ScopeError {
                code: "invalid_worker_project_id".into(),
                message:
                    "the sidekick project id must be 1 to 128 printable non-space ASCII characters"
                        .into(),
            });
        }
        Ok(())
    }

    pub fn new(root: &str, project: &str, run: &str) -> Result<Arc<Self>, ScopeError> {
        Self::check_project_id(project)?;
        Ok(Arc::new(Self {
            key: (root.into(), Kind::Worker(project.into(), run.into())),
            attempted: Arc::default(),
            ended: Mutex::new(None),
            capabilities: Arc::default(),
        }))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn project(&self) -> &str {
        let Kind::Worker(project, _) = &self.key.1 else {
            unreachable!("Worker scope identity");
        };
        project
    }

    fn end(&self, error: ScopeError) {
        self.ended
            .lock()
            .expect("Worker scope lifetime")
            .get_or_insert(error);
    }

    fn mark_ended(&self) {
        self.end(ScopeError {
            code: "worker_scope_ended".into(),
            message: "the lab Worker scope has ended".into(),
        });
    }

    pub fn check_live(&self) -> Result<(), ScopeError> {
        match self.ended.lock().expect("Worker scope lifetime").as_ref() {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// The runners a child scope lists as carriers: they may open routes under
/// it and run sessions in its folder.
pub const CARRIERS: [&str; 2] = ["thalamus-harness", "broca"];

/// A child scope that could not be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Where scopes are published: the daemon through ck-mc's serving handle,
/// or a stand-in in tests.
#[async_trait]
pub trait ScopePublisher: Send + Sync {
    fn supports_billing(&self) -> bool {
        false
    }

    async fn describe(&self, _selector: &ScopeParent) -> Result<Option<ScopeStamp>, ScopeError> {
        Ok(None)
    }

    async fn pause(&self) {}

    fn resume(&self) {}

    /// An acknowledgment per submitted record, in submission order. A
    /// transport or envelope failure applies to the whole call instead.
    async fn sync(
        &self,
        generation: u64,
        scopes: Vec<ScopeRecord>,
    ) -> Result<Vec<Result<(), ScopeError>>, ScopeError>;
}

struct ModulePublisher(ModuleHandle, linked::PublicationGate);

#[async_trait]
impl ScopePublisher for ModulePublisher {
    fn supports_billing(&self) -> bool {
        self.0.daemon_supports(SCOPE_BILLED_TO_PARENT_CAPABILITY)
    }

    async fn describe(&self, selector: &ScopeParent) -> Result<Option<ScopeStamp>, ScopeError> {
        self.0
            .scope_describe(selector.owner.clone(), selector.scope_ref.clone())
            .await
            .map_err(scope_call_error)
            .and_then(|reply| {
                if reply.status == ScopeStatus::Ended {
                    Err(linked::ended())
                } else {
                    Ok(reply.scope)
                }
            })
    }

    async fn pause(&self) {
        self.1.pause().await;
    }

    fn resume(&self) {
        self.1.resume();
    }

    async fn sync(
        &self,
        generation: u64,
        scopes: Vec<ScopeRecord>,
    ) -> Result<Vec<Result<(), ScopeError>>, ScopeError> {
        let _publication = self.1.begin()?;
        if scopes.iter().any(|scope| scope.billed_to_parent) && !self.supports_billing() {
            return Err(linked::pending());
        }
        let expected: Vec<(String, u64, bool)> = scopes
            .iter()
            .map(|scope| {
                (
                    scope.scope_ref.clone(),
                    scope.scope_epoch,
                    scope.billed_to_parent,
                )
            })
            .collect();
        let reply = self
            .0
            .scope_sync(generation, scopes)
            .await
            .map_err(scope_call_error)?;
        if reply.generation != generation || reply.results.len() != expected.len() {
            return Err(ScopeError {
                code: "child_scope_sync_protocol".into(),
                message: "scope.sync answered another generation or record count".into(),
            });
        }
        let mut outcomes = Vec::with_capacity(expected.len());
        for (result, (scope_ref, epoch, billed)) in reply.results.into_iter().zip(expected) {
            if result.scope_ref != scope_ref || result.scope_epoch != epoch {
                return Err(ScopeError {
                    code: "child_scope_sync_protocol".into(),
                    message: "scope.sync answered for another scope".into(),
                });
            }
            outcomes.push(scope_record_outcome(result, billed));
        }
        Ok(outcomes)
    }
}

fn scope_record_outcome(result: ScopeRecordResult, billed: bool) -> Result<(), ScopeError> {
    if result.outcome == ScopeRecordOutcome::Refused {
        let error = ScopeError {
            code: result.code.unwrap_or_else(|| "child_scope_refused".into()),
            message: result
                .message
                .unwrap_or_else(|| "the daemon refused the child scope".into()),
        };
        Err(if billed {
            linked::as_link_wait(error)
        } else {
            error
        })
    } else if billed && result.parent_state == Some(ParentState::Ended) {
        Err(linked::ended())
    } else if billed && result.parent_state != Some(ParentState::Linked) {
        Err(linked::pending())
    } else {
        Ok(())
    }
}

fn scope_call_error(error: ScopeCallError) -> ScopeError {
    match error {
        ScopeCallError::Refused { code, message, .. } => ScopeError { code, message },
        other => ScopeError {
            code: "child_scope_sync_failed".into(),
            message: other.to_string(),
        },
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    /// The last sync answered for `records`, with any refusals kept by record.
    synced: bool,
    records: BTreeMap<ScopeKey, Record>,
    refused: BTreeMap<ScopeKey, ScopeError>,
    chats: Vec<SavedScope>,
    sweep_after: u64,
    durable: Option<durable::OrdinaryStore>,
    payer_logs: std::collections::BTreeSet<(String, &'static str)>,
    link_counter: u64,
    waiting_parents: BTreeMap<String, linked::WaitingParent>,
    scope_in_use: Option<SessionRef>,
    checked_links: std::collections::BTreeSet<String>,
}

type ScopeKey = (String, Kind);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Folder,
    Project(String),
    Worker(String, String),
    Linked(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedScope {
    session: SessionRef,
    scope_ref: String,
    last_used_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<linked::Binding>,
}

/// A preflight has not created a chat. Only an initial send may pick a new
/// scope; a resume without a binding uses the folder scope from older builds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChildUse {
    Preflight,
    FirstSend,
    ContinueSend,
    Resume,
}

struct Record {
    wire: ScopeRecord,
    worker: Option<Arc<WorkerScope>>,
}

impl State {
    fn insert_ordinary(&mut self, key: ScopeKey, record: Record) -> Result<(), ScopeError> {
        if key.1 == Kind::Folder {
            // Commit before publishing. A crash after scope.sync but before the
            // send (or its answer) must not leave the next sync missing a ref.
            if let Some(store) = &self.durable {
                let folders = self
                    .records
                    .iter()
                    .filter(|(stored, _)| stored.1 == Kind::Folder && *stored != &key)
                    .map(|(_, record)| &record.wire)
                    .chain(std::iter::once(&record.wire));
                store.save_folders(folders)?;
            }
        } else {
            self.save_chats(Some((&key, &record.wire)))?;
        }
        self.records.insert(key, record);
        Ok(())
    }

    fn save_chats(&self, pending: Option<(&ScopeKey, &ScopeRecord)>) -> Result<(), ScopeError> {
        if let Some(store) = &self.durable {
            let projects = self.records.iter().filter_map(|(key, record)| {
                (matches!(key.1, Kind::Project(_))
                    && pending.is_none_or(|(replacing, _)| replacing != key))
                .then_some(&record.wire)
            });
            store.save_bindings(projects.chain(pending.map(|(_, wire)| wire)), &self.chats)?;
        }
        Ok(())
    }

    /// Forget side chats that nobody asked about for an hour. Only a tidy-up:
    /// when the store can't be read or written now, they stay until the next.
    fn sweep(&mut self, now: u64) {
        self.waiting_parents.retain(|_, waiting| waiting.alive());
        self.sweep_after = now.saturating_add(SWEEP_INTERVAL_MS);
        if let Err(error) = self.forget_idle(now) {
            tracing::warn!(target: "mc_module::child_scopes", %error,
                "ck-mc: idle side chats could not be forgotten");
        }
    }

    fn forget_idle(&mut self, now: u64) -> Result<(), ScopeError> {
        let in_use = self.scope_in_use.as_ref();
        let expired = |chat: &SavedScope| {
            in_use != Some(&chat.session)
                && now.saturating_sub(chat.last_used_ms) >= SIDE_CHAT_IDLE_MS
        };
        if self.chats.iter().any(expired) {
            let open = self
                .durable
                .as_ref()
                .map(durable::OrdinaryStore::open_stages)
                .transpose()?
                .unwrap_or_default();
            let previous = self.chats.clone();
            self.chats
                .retain(|chat| !expired(chat) || open.contains(chat.session.session.as_str()));
            if self.chats.len() != previous.len() {
                if let Err(error) = self.save_chats(None).and_then(|()| self.save_links(None)) {
                    self.chats = previous;
                    return Err(error);
                }
                let before = self.records.len();
                self.records.retain(|key, record| {
                    !matches!(key.1, Kind::Linked(_))
                        || self
                            .chats
                            .iter()
                            .any(|chat| chat.scope_ref == record.wire.scope_ref)
                });
                if self.records.len() != before {
                    self.synced = false;
                    self.checked_links.retain(|scope_ref| {
                        self.chats.iter().any(|chat| &chat.scope_ref == scope_ref)
                    });
                }
            }
        }
        Ok(())
    }

    fn remember(
        &mut self,
        session: &SessionRef,
        scope_ref: &str,
        now: u64,
    ) -> Result<(), ScopeError> {
        if let Some(index) = self.chats.iter().position(|chat| &chat.session == session) {
            let previous = self.chats[index].last_used_ms;
            if now.saturating_sub(previous) < LAST_USE_MS {
                return Ok(());
            }
            self.chats[index].last_used_ms = now;
            let saved = if self.chats[index].link.is_some() {
                self.save_links(None)
            } else {
                self.save_chats(None)
            };
            if let Err(error) = saved {
                // The binding itself is stored, so the call can go on. The
                // side chat's next call writes its last use again.
                self.chats[index].last_used_ms = previous;
                tracing::warn!(target: "mc_module::child_scopes", %error,
                    "ck-mc: a side chat's last use could not be saved");
            }
        } else {
            self.chats.push(SavedScope {
                session: session.clone(),
                scope_ref: scope_ref.into(),
                last_used_ms: now,
                link: None,
            });
            if let Err(error) = self.save_chats(None) {
                self.chats.pop();
                return Err(error);
            }
        }
        Ok(())
    }

    async fn publish(
        &mut self,
        publisher: &dyn ScopePublisher,
        pending: Option<(&ScopeKey, &Record)>,
    ) -> Result<(), ScopeError> {
        serial::disk(self, |state| state.sweep(crate::wall_clock::now_ms())).await;
        self.synced = false;
        for retry in 0..=MAX_EPOCH_RAISES {
            let live = |record: &Record| {
                record
                    .worker
                    .as_ref()
                    .is_none_or(|worker| worker.check_live().is_ok())
            };
            self.records.retain(|_, record| live(record));
            let pending = pending.filter(|(_, record)| live(record));
            let supported = publisher.supports_billing();
            let closed = self.closed_links();
            let mut records: Vec<_> = self
                .records
                .iter()
                .chain(pending)
                .filter(|(_, record)| supported || !record.wire.billed_to_parent)
                .filter(|(_, record)| !closed.contains(record.wire.scope_ref.as_str()))
                .collect();
            if pending.is_some() {
                records.sort_by_key(|(key, _)| *key);
            }
            let (keys, wires): (Vec<_>, Vec<_>) = records
                .into_iter()
                .map(|(key, record)| (key.clone(), record.wire.clone()))
                .unzip();
            self.generation += 1;
            let outcomes = publisher.sync(self.generation, wires).await?;
            if outcomes.len() != keys.len() {
                return Err(ScopeError {
                    code: "child_scope_sync_protocol".into(),
                    message: "scope.sync answered another record count".into(),
                });
            }
            self.refused.clear();
            let mut raised = false;
            for (key, outcome) in keys.into_iter().zip(outcomes) {
                let Err(error) = outcome else { continue };
                if matches!(key.1, Kind::Worker(..)) {
                    let worker = self
                        .records
                        .get(&key)
                        .or_else(|| {
                            pending
                                .filter(|(pending, _)| **pending == key)
                                .map(|(_, record)| record)
                        })
                        .and_then(|record| record.worker.as_ref());
                    if let Some(worker) = worker {
                        worker.end(error.clone());
                    }
                    self.refused.insert(key, error);
                    continue;
                }
                if retry < MAX_EPOCH_RAISES
                    && !matches!(key.1, Kind::Linked(_))
                    && error.code == subc_protocol::error_codes::SCOPE_EPOCH_ENDED
                {
                    let mut wire = self.records[&key].wire.clone();
                    if let Some(epoch) = wire.scope_epoch.checked_add(1) {
                        wire.scope_epoch = epoch;
                        // A downgrade's full sync can end a newer build's
                        // record. The same ref and payer live at the next epoch.
                        let record_key = key.clone();
                        match serial::disk(self, move |state| {
                            state.insert_ordinary(record_key, Record { wire, worker: None })
                        })
                        .await
                        {
                            Ok(()) => {
                                raised = true;
                                continue;
                            }
                            Err(error) => {
                                self.refused.insert(key, error);
                                continue;
                            }
                        }
                    }
                }
                self.refused.insert(key, error);
            }
            if !raised {
                self.synced = true;
                return Ok(());
            }
        }
        unreachable!("the final publication cannot raise an epoch")
    }

    // A full sync can install some records even when another was refused.
    // Reassert the ordinary records without any disposable Worker scopes.
    async fn publish_preserving_ordinary(
        &mut self,
        publisher: &dyn ScopePublisher,
        pending: Option<(&ScopeKey, &Record)>,
        worker_call: bool,
    ) -> Result<(), ScopeError> {
        let Err(error) = self.publish(publisher, pending).await else {
            return Ok(());
        };
        let mut dropped = Vec::new();
        let mut evict = |record: &Record, first_publication: bool| {
            if let Some(worker) = &record.worker {
                worker.end(if first_publication {
                    error.clone()
                } else {
                    ScopeError {
                        code: "worker_scope_evicted".into(),
                        message: format!(
                            "the lab Worker scope was dropped after scope.sync failed: {error}"
                        ),
                    }
                });
                dropped.push(record.wire.scope_ref.clone());
                true
            } else {
                false
            }
        };
        if let Some((_, pending)) = pending {
            evict(pending, true);
        }
        self.records.retain(|_, record| !evict(record, false));
        if dropped.is_empty() {
            return Err(error);
        }
        let fallback = self.publish(publisher, None).await;
        tracing::warn!(target: "mc_module::child_scopes", scopes = ?dropped, %error, retry_error = ?fallback.as_ref().err(),
            "ck-mc: dropped lab Worker scopes after scope.sync failed");
        if !worker_call && fallback.is_ok() {
            Ok(())
        } else {
            Err(error)
        }
    }
}

/// ck-mc's ordinary project scopes and this process's one-shot lab scopes.
pub struct ChildScopes {
    module_id: String,
    /// Lab Worker sessions never resume. Don't reuse their references after
    /// the first sync of a new process ends the previous process's Workers.
    incarnation: String,
    publisher: Mutex<Option<Arc<dyn ScopePublisher>>>,
    serial: serial::Serial,
    watch: Mutex<Option<Arc<linked::Watch>>>,
}

impl ChildScopes {
    /// Create an in-memory registry for callers that don't resume runs.
    pub fn new(module_id: impl Into<String>) -> Self {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let incarnation =
            hex(&Sha256::digest(format!("{}:{start}", std::process::id())))[..32].to_owned();
        Self {
            module_id: module_id.into(),
            incarnation,
            publisher: Mutex::new(None),
            serial: serial::Serial::default(),
            watch: Mutex::new(None),
        }
    }

    /// Restore the owner's whole ordinary set before any sync can replace it.
    pub fn open(module_id: impl Into<String>, context_path: &Path) -> Result<Self, ScopeError> {
        Self::open_typed(module_id, context_path).map_err(|error| ScopeError {
            code: "child_scope_store".into(),
            message: error.to_string(),
        })
    }

    pub fn open_for_start(
        module_id: impl Into<String>,
        context_path: &Path,
    ) -> Result<Self, mc_db::startup_error::StartupError> {
        Self::open_typed(module_id, context_path).map_err(|error| match error {
            mc_db::startup_error::StartupError::Other(message) => {
                format!("child_scope_store: {message}").into()
            }
            damage => damage,
        })
    }

    fn open_typed(
        module_id: impl Into<String>,
        context_path: &Path,
    ) -> Result<Self, mc_db::startup_error::StartupError> {
        let mut scopes = Self::new(module_id);
        let store = durable::OrdinaryStore::new(context_path, &scopes.module_id);
        let state = Arc::get_mut(&mut scopes.serial.state)
            .expect("new scope state")
            .get_mut();
        state.records = store.load_folders()?;
        state.chats = store.load_bindings(&mut state.records)?;
        store.load_links(&mut state.records, &mut state.chats)?;
        state.durable = Some(store);
        state.sweep(crate::wall_clock::now_ms());
        Ok(scopes)
    }

    /// The module id ck-mc runs under, as the daemon launched it.
    pub fn module_id(&self) -> &str {
        &self.module_id
    }

    /// Publish through the daemon from now on.
    pub fn install(&self, handle: ModuleHandle) {
        let publisher = Arc::new(ModulePublisher(handle.clone(), Default::default()));
        self.set_publisher(publisher.clone());
        let watch = linked::Watch::start(handle, self.serial.clone(), publisher.clone());
        *self.watch.lock().expect("child scope watch") = Some(watch.clone());
        self.restore_publication(publisher, watch, false);
    }

    fn restore_publication(
        &self,
        publisher: Arc<dyn ScopePublisher>,
        watch: Arc<linked::Watch>,
        reconnected: bool,
    ) {
        let serial = self.serial.clone();
        // The serve future must be polled before control replies can arrive.
        // Start restoration without making registration wait for those replies.
        tokio::spawn(async move {
            let _ = serial
                .run(move |mut state| async move {
                    if !state.synced
                        && !state.records.is_empty()
                        && (reconnected
                            || publisher.supports_billing()
                                && state.chats.iter().any(|chat| chat.link.is_some()))
                    {
                        let _ = state
                            .publish_preserving_ordinary(publisher.as_ref(), None, false)
                            .await;
                    }
                    if publisher.supports_billing() {
                        state.watch_open_links(&watch).await;
                    }
                    (state, ())
                })
                .await;
        });
    }

    pub fn set_publisher(&self, publisher: Arc<dyn ScopePublisher>) {
        *self.publisher.lock().expect("child scope publisher") = Some(publisher);
    }

    /// The next use syncs again, for example after the daemon answered
    /// `scope_not_synced`: it restarted and forgot ck-mc's scopes.
    pub async fn forget_sync(&self) {
        let _ = self
            .serial
            .run(|mut state| async move {
                state.synced = false;
                state.checked_links.clear();
                (state, ())
            })
            .await;
    }

    /// The scope for `project_root`, published first when it is new. A lab
    /// run that requests `sidekick` gets its own Worker scope, which also
    /// names the project; every other caller gets the folder's ordinary one.
    pub async fn for_child(&self, project_root: &str) -> Result<ScopeSelector, ScopeError> {
        self.select(project_root, None).await
    }

    pub async fn for_session(
        &self,
        child: &Child,
        purpose: ChildUse,
    ) -> Result<ScopeSelector, ScopeError> {
        self.for_session_with_billing(child, purpose, false).await
    }

    pub fn service_links(&self) -> bool {
        self.publisher()
            .is_ok_and(|publisher| publisher.supports_billing())
    }

    pub async fn is_linked(&self, session: &SessionRef) -> Result<bool, ScopeError> {
        let session = session.clone();
        self.serial
            .run(move |state| async move {
                let linked = state
                    .chats
                    .iter()
                    .any(|saved| saved.session == session && saved.link.is_some());
                (state, linked)
            })
            .await
    }

    pub async fn pause_publication(&self) {
        if let Ok(publisher) = self.publisher() {
            publisher.pause().await;
        }
    }

    pub async fn resume_publication(&self) {
        self.forget_sync().await;
        if let Ok(publisher) = self.publisher() {
            publisher.resume();
        }
        if let Some(watch) = self.link_watch() {
            watch.reconnect();
            if let Ok(publisher) = self.publisher() {
                self.restore_publication(publisher, watch, true);
            }
        }
    }

    fn link_watch(&self) -> Option<Arc<linked::Watch>> {
        self.watch.lock().expect("child scope watch").clone()
    }

    pub async fn note_chat_scope(&self, session: &SessionRef, chat: &crate::route::ChatScope) {
        let Ok(publisher) = self.publisher() else {
            return;
        };
        if !publisher.supports_billing() {
            return;
        }
        let session = session.session.clone();
        let parent = linked::parent_of(chat);
        let watch = self.link_watch();
        let _ = self
            .serial
            .run(move |mut state| async move {
                if let Some(waiting) = state.waiting_parents.get_mut(&session) {
                    waiting.repoint(parent.clone());
                }
                let _ = state
                    .refresh_links(publisher.as_ref(), None, Some(&session), &parent)
                    .await;
                if let Some(watch) = watch {
                    watch.reconcile(&state);
                }
                (state, ())
            })
            .await;
    }

    pub async fn note_payer_wait(&self, child: &Child) {
        let child = child.clone();
        let _ = self
            .serial
            .run(move |mut state| async move {
                state.use_wait(&child, "waiting_for_runner");
                (state, ())
            })
            .await;
    }

    /// Activate a linked record for a send only after its exact parent epoch
    /// has been described and is on the shared watch.
    pub async fn for_session_with_billing(
        &self,
        child: &Child,
        purpose: ChildUse,
        new_links: bool,
    ) -> Result<ScopeSelector, ScopeError> {
        use tokio::time::{sleep_until, timeout_at, Duration, Instant};

        if LAB_WORKER_SCOPE.try_with(|_| ()).is_err() {
            if let Ok(publisher) = self.publisher() {
                let retry = purpose == ChildUse::FirstSend
                    && new_links
                    && matches!(child.payer, Payer::Chat(_));
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut delays = [1, 2, 5].into_iter().chain(std::iter::repeat(10));
                loop {
                    let (child, publisher) = (child.clone(), publisher.clone());
                    let module = self.module_id.clone();
                    let incarnation = self.incarnation.clone();
                    let prepare = async {
                        let linked = self
                            .serial
                            .run(move |mut state| async move {
                                state.scope_in_use = Some(child.session.clone());
                                let answer = state
                                    .select_link(
                                        &child,
                                        purpose,
                                        new_links,
                                        publisher.as_ref(),
                                        (&module, &incarnation),
                                    )
                                    .await;
                                state.scope_in_use = None;
                                (state, answer)
                            })
                            .await??;
                        if let (Some(link), Some(watch)) = (linked.as_ref(), self.link_watch()) {
                            if purpose != ChildUse::Preflight {
                                watch.active(link)?;
                            }
                            if matches!(purpose, ChildUse::FirstSend | ChildUse::ContinueSend) {
                                watch.opened(&link.parent).await?;
                            }
                        }
                        Ok::<_, ScopeError>(linked)
                    };
                    let answer = if matches!(purpose, ChildUse::FirstSend | ChildUse::ContinueSend)
                    {
                        timeout_at(deadline, prepare)
                            .await
                            .unwrap_or_else(|_| Err(linked::pending()))
                    } else {
                        prepare.await
                    };
                    match answer {
                        Ok(Some(link)) => return Ok(link.scope),
                        Ok(None) => break,
                        Err(error)
                            if retry
                                && matches!(
                                    error.code.as_str(),
                                    linked::PENDING | linked::ENDED
                                ) =>
                        {
                            let next = Instant::now()
                                + Duration::from_secs(delays.next().expect("retry schedule"));
                            sleep_until(deadline.min(next)).await;
                            if Instant::now() >= deadline {
                                return Err(linked::pending());
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        let child = Child {
            payer: child.payer.without_link(),
            ..child.clone()
        };
        self.select(
            child.project_root.as_deref().unwrap_or(""),
            Some((&child, purpose)),
        )
        .await
    }

    pub async fn finish_link(&self, session: &SessionRef, payer_changed: bool) {
        let Some(watch) = self.link_watch() else {
            return;
        };
        let session = session.clone();
        let _ = self
            .serial
            .run(move |mut state| async move {
                state.finish_link(&session, &watch, payer_changed).await;
                (state, ())
            })
            .await;
    }

    async fn select(
        &self,
        project_root: &str,
        child: Option<(&Child, ChildUse)>,
    ) -> Result<ScopeSelector, ScopeError> {
        let worker = LAB_WORKER_SCOPE.try_with(Arc::clone).ok();
        let project_root = project_root.to_owned();
        let child = child.map(|(child, purpose)| (child.clone(), purpose));
        let publisher = self.publisher();
        let module_id = self.module_id.clone();
        let incarnation = self.incarnation.clone();
        self.serial
            .run(move |mut state| async move {
                let result = state
                    .select(
                        &project_root,
                        child.as_ref().map(|(child, purpose)| (child, *purpose)),
                        worker,
                        publisher,
                        (&module_id, &incarnation),
                    )
                    .await;
                (state, result)
            })
            .await?
    }

    pub async fn end_worker_scope(&self, worker: &WorkerScope) -> Result<(), ScopeError> {
        worker.mark_ended();
        let attempted = worker.attempted.clone();
        let key = worker.key.clone();
        let publisher = self.publisher();
        self.serial
            .run(move |mut state| async move {
                let removed = state.records.remove(&key).is_some();
                if removed {
                    state.synced = false;
                }
                let result = if state.synced || !(attempted.load(Ordering::Acquire) || removed) {
                    Ok(())
                } else {
                    match publisher {
                        Ok(publisher) => {
                            state
                                .publish_preserving_ordinary(publisher.as_ref(), None, false)
                                .await
                        }
                        Err(error) => Err(error),
                    }
                };
                (state, result)
            })
            .await?
    }

    fn publisher(&self) -> Result<Arc<dyn ScopePublisher>, ScopeError> {
        self.publisher
            .lock()
            .expect("child scope publisher")
            .clone()
            .ok_or_else(|| ScopeError {
                code: "child_scope_owner_unavailable".into(),
                message: "ck-mc is not serving yet".into(),
            })
    }
}

impl State {
    async fn select(
        &mut self,
        project_root: &str,
        child: Option<(&Child, ChildUse)>,
        worker: Option<Arc<WorkerScope>>,
        publisher: Result<Arc<dyn ScopePublisher>, ScopeError>,
        (module_id, incarnation): (&str, &str),
    ) -> Result<ScopeSelector, ScopeError> {
        let state = self;
        let now = crate::wall_clock::now_ms();
        let saved = child.and_then(|(child, _)| {
            state
                .chats
                .iter()
                .find(|chat| chat.session == child.session)
        });
        let had_binding = saved.is_some();
        let saved_key = saved.and_then(|saved| {
            state
                .records
                .iter()
                .find(|(_, record)| record.wire.scope_ref == saved.scope_ref)
                .map(|(key, _)| key.clone())
        });
        let key = match &worker {
            Some(worker) if worker.key.0 == project_root => worker.key.clone(),
            Some(_) => {
                return Err(ScopeError {
                    code: "worker_scope_workdir_mismatch".into(),
                    message: "the child folder is not the lab Worker scope's folder".into(),
                })
            }
            None => saved_key.unwrap_or_else(|| {
                let kind = match child {
                    Some((
                        Child {
                            payer: Payer::Project(id),
                            ..
                        },
                        ChildUse::Preflight | ChildUse::FirstSend,
                    )) => Kind::Project(id.clone()),
                    _ => Kind::Folder,
                };
                (project_root.into(), kind)
            }),
        };
        let project_root = key.0.as_str();
        if !Path::new(project_root).is_absolute() {
            return Err(ScopeError {
                code: "child_scope_invalid_workdir".into(),
                message: format!("{project_root} is not an absolute folder"),
            });
        }
        if let Some(worker) = &worker {
            worker.check_live()?;
        }
        let existing = state.records.get(&key);
        if matches!(key.1, Kind::Linked(_)) {
            // A concurrent first send may have bound this session after it
            // was checked for an ordinary scope. Never skip link admission.
            return Err(linked::pending());
        }
        let had_record = existing.is_some();
        let (scope_ref, epoch) = existing.map_or_else(
            || {
                let folder_digest = hex(&Sha256::digest(project_root.as_bytes()));
                let scope_ref = match &key.1 {
                    Kind::Worker(project, run) => format!(
                        "mc-child-lab-worker-{}-{}",
                        incarnation,
                        hex(&Sha256::digest(format!(
                            "{folder_digest}\0{project}\0{run}"
                        )))
                    ),
                    // A new record carries this process's incarnation, so it never
                    // matches a ref the daemon already ended, such as one whose
                    // stored record was lost. Later processes reuse the stored
                    // reference and payer.
                    Kind::Folder => {
                        format!("mc-child-project-{incarnation}-{folder_digest}")
                    }
                    Kind::Project(project) => format!(
                        "mc-child-project-id-{}-{}",
                        incarnation,
                        hex(&Sha256::digest(format!("{folder_digest}\0{project}")))
                    ),
                    Kind::Linked(_) => unreachable!("linked records are allocated separately"),
                };
                (scope_ref, 1)
            },
            |record| (record.wire.scope_ref.clone(), record.wire.scope_epoch),
        );
        let selector = ScopeSelector::new(
            Principal::Reserved {
                module_id: module_id.to_owned(),
            },
            &scope_ref,
            Some(epoch),
        );
        // A refused record is offered again with every call that needs it: the
        // daemon may take it now, for example once its folder is back.
        if state.synced && had_record && !state.refused.contains_key(&key) {
            if worker.is_none() {
                if let Some((child, purpose)) = child {
                    if had_binding || purpose == ChildUse::FirstSend {
                        let session = child.session.clone();
                        let scope_ref = scope_ref.clone();
                        serial::disk(state, move |state| {
                            state.remember(&session, &scope_ref, now)
                        })
                        .await?;
                    }
                }
            }
            if now >= state.sweep_after {
                serial::disk(state, move |state| state.sweep(now)).await;
            }
            return Ok(selector);
        }
        let publisher = publisher?;
        let project_id = match &key.1 {
            Kind::Project(project) | Kind::Worker(project, _) => Some(project.clone()),
            Kind::Folder | Kind::Linked(_) => None,
        };
        let remember = worker.is_none()
            && (had_binding || child.is_some_and(|(_, p)| p == ChildUse::FirstSend));
        let new_record = || {
            let kind = if worker.is_some() {
                ScopeKind::Worker
            } else {
                ScopeKind::Ephemeral
            };
            // The folder is kept exactly as the session's scope spelled
            // it, never normalized.
            let wire = ScopeRecord::new(scope_ref.clone(), epoch, kind)
                .with_project_id(project_id)
                .with_workdir(Some(project_root.to_owned()))
                .with_carriers(
                    CARRIERS
                        .map(|module_id| {
                            ScopeCarrier::new(Principal::Reserved {
                                module_id: module_id.into(),
                            })
                        })
                        .into(),
                );
            Record {
                wire,
                worker: worker.clone(),
            }
        };
        if let Some(worker) = &worker {
            if state.records.contains_key(&key) {
                state
                    .publish_preserving_ordinary(publisher.as_ref(), None, true)
                    .await?;
            } else {
                // A timed-out caller can drop this future while the daemon
                // is publishing. Do not keep a Worker the daemon has not
                // acknowledged in `state.records`, where every later sync
                // would resend it; the run's teardown removes it at the daemon.
                let pending = new_record();
                worker.attempted.store(true, Ordering::Release);
                state
                    .publish_preserving_ordinary(publisher.as_ref(), Some((&key, &pending)), true)
                    .await?;
                worker.check_live()?;
                state.records.insert(key.clone(), pending);
            }
        } else {
            // An ordinary record stays even when publication fails so a
            // later sync for another project never ends this one.
            if !had_record {
                let record = new_record();
                let key = key.clone();
                serial::disk(state, move |state| state.insert_ordinary(key, record)).await?;
            }
            if let Some((child, _)) = child.filter(|_| remember) {
                let session = child.session.clone();
                let scope_ref = scope_ref.clone();
                serial::disk(state, move |state| {
                    state.remember(&session, &scope_ref, now)
                })
                .await?;
            }
            state
                .publish_preserving_ordinary(publisher.as_ref(), None, false)
                .await?;
        }
        if let Some(error) = state.refused.get(&key) {
            return Err(error.clone());
        }
        if let Some(worker) = &worker {
            worker.check_live()?;
        }
        Ok(ScopeSelector::new(
            selector.owner,
            scope_ref,
            Some(state.records[&key].wire.scope_epoch),
        ))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(any(test, feature = "test-support"))]
pub mod tests {
    use super::*;
    use std::collections::VecDeque;
    use subc_protocol::scope::ScopeStamp;

    // Windows needs a drive prefix even for an absolute fixture that only
    // labels a mock publication and never touches the filesystem.
    macro_rules! fixture_workdir {
        ($path:literal) => {{
            #[cfg(windows)]
            let path = concat!("C:", $path);
            #[cfg(not(windows))]
            let path = $path;
            path
        }};
    }
    #[cfg(test)]
    const WORK_A: &str = fixture_workdir!("/work/a");
    #[cfg(test)]
    const WORK_B: &str = fixture_workdir!("/work/b");
    #[cfg(test)]
    const WORK_LAB: &str = fixture_workdir!("/work/lab");
    #[cfg(test)]
    const WORK_LAST: &str = fixture_workdir!("/work/last");
    pub const WORK_NEW: &str = fixture_workdir!("/work/new");
    pub const WORK_OLD: &str = fixture_workdir!("/work/old");
    pub const WORK_ORDINARY: &str = fixture_workdir!("/work/ordinary");

    #[derive(Default)]
    pub struct Recorder {
        pub syncs: Mutex<Vec<(u64, Vec<ScopeRecord>)>>,
        pub stall_workers: AtomicBool,
        pub reject_workers: AtomicBool,
        errors: Mutex<VecDeque<ScopeError>>,
    }

    impl Recorder {
        pub async fn mint_stamp(&self, scopes: &ChildScopes, workdir: &str) -> ScopeStamp {
            let selector = scopes.for_child(workdir).await.unwrap();
            let published = self.syncs.lock().unwrap();
            let record = published
                .last()
                .unwrap()
                .1
                .iter()
                .find(|record| record.scope_ref == selector.scope_ref)
                .unwrap();
            assert_eq!(selector.scope_epoch, Some(record.scope_epoch));
            // Model the daemon's bind stamp with the same folder canonicalization it uses at sync.
            let root = subc_daemon::ProjectRootId::from_path_allowing_missing(
                record.workdir.as_ref().unwrap(),
            )
            .unwrap();
            ScopeStamp::new(
                selector.owner,
                record.scope_ref.clone(),
                record.scope_epoch,
                record.kind,
            )
            .with_workdir(Some(root.as_path().to_str().unwrap().to_owned()))
            .with_project_id(record.project_id.clone())
        }
    }

    fn refusal(code: &str) -> ScopeError {
        ScopeError {
            code: code.into(),
            message: "the scope fixture refused this sync".into(),
        }
    }

    #[async_trait]
    impl ScopePublisher for Recorder {
        async fn sync(
            &self,
            generation: u64,
            scopes: Vec<ScopeRecord>,
        ) -> Result<Vec<Result<(), ScopeError>>, ScopeError> {
            let has_worker = scopes.iter().any(|record| record.kind == ScopeKind::Worker);
            let count = scopes.len();
            self.syncs.lock().unwrap().push((generation, scopes));
            if let Some(error) = self.errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            if has_worker && self.reject_workers.load(Ordering::Relaxed) {
                return Err(refusal("worker_refused"));
            }
            if has_worker && self.stall_workers.load(Ordering::Relaxed) {
                // The client library gives up on an unanswered sync, and only
                // then can the next one start. This one takes longer than the
                // shortest review, so the review's deadline comes first.
                tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                return Err(refusal("child_scope_sync_failed"));
            }
            Ok(vec![Ok(()); count])
        }
    }

    #[cfg(test)]
    fn setup() -> (ChildScopes, Arc<Recorder>) {
        let scopes = ChildScopes::new("magic-context");
        let recorder = Arc::new(Recorder::default());
        scopes.set_publisher(recorder.clone());
        (scopes, recorder)
    }

    #[cfg(test)]
    async fn for_worker(
        scopes: &ChildScopes,
        worker: &Arc<WorkerScope>,
    ) -> Result<ScopeSelector, ScopeError> {
        LAB_WORKER_SCOPE
            .scope(worker.clone(), scopes.for_child(&worker.key.0))
            .await
    }

    #[tokio::test]
    async fn each_new_project_syncs_every_project_once() {
        let scopes = ChildScopes::new("magic-context");
        let recorder = Arc::new(Recorder::default());
        scopes.set_publisher(recorder.clone());
        let first = scopes.for_child(WORK_A).await.unwrap();
        assert_eq!(scopes.for_child(WORK_A).await.unwrap(), first);
        scopes.for_child(WORK_B).await.unwrap();
        let syncs = recorder.syncs.lock().unwrap().clone();
        assert_eq!(syncs.len(), 2, "a known project does not sync again");
        let (generation, records) = &syncs[1];
        assert_eq!(*generation, 2);
        let folders: Vec<_> = records
            .iter()
            .map(|record| record.workdir.clone().unwrap())
            .collect();
        assert_eq!(folders, [WORK_A, WORK_B]);
        assert_eq!(records[0].carriers.len(), 2);
        assert!(records
            .iter()
            .all(|record| record.kind == ScopeKind::Ephemeral && record.project_id.is_none()));
        scopes.forget_sync().await;
        scopes.for_child(WORK_A).await.unwrap();
        assert_eq!(
            recorder.syncs.lock().unwrap().len(),
            3,
            "a forgotten sync syncs again"
        );
    }

    #[tokio::test]
    async fn first_sync_after_restart_keeps_all_ordinary_records_and_ends_old_workers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        let first = ChildScopes::open("magic-context", &path).unwrap();
        let before = Arc::new(Recorder::default());
        first.set_publisher(before.clone());
        let a = first.for_child(WORK_A).await.unwrap();
        let b = first.for_child(WORK_B).await.unwrap();
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        let old_worker = for_worker(&first, &worker).await.unwrap();
        let old_set = before.syncs.lock().unwrap().last().unwrap().1.clone();
        drop(first);

        let fresh = ChildScopes::open("magic-context", &path).unwrap();
        let after = Arc::new(Recorder::default());
        fresh.set_publisher(after.clone());
        // Even when the first call is for a new project, the daemon's full
        // replacement must not end any previously published ordinary refs.
        fresh.for_child(WORK_NEW).await.unwrap();
        assert_eq!(fresh.for_child(WORK_A).await.unwrap(), a);
        assert_eq!(fresh.for_child(WORK_B).await.unwrap(), b);
        let syncs = after.syncs.lock().unwrap();
        assert_eq!(syncs.len(), 1);
        assert_eq!(ordinary_folders(&syncs[0].1), [WORK_A, WORK_B, WORK_NEW]);
        assert_eq!(&syncs[0].1[..2], &old_set[..2]);
        assert!(syncs[0]
            .1
            .iter()
            .all(|r| r.scope_ref != old_worker.scope_ref));
    }

    #[tokio::test]
    async fn an_ended_worker_pair_is_not_republished_after_daemon_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        let first = ChildScopes::open("magic-context", &path).unwrap();
        let before = Arc::new(Recorder::default());
        first.set_publisher(before.clone());
        let ordinary = first.for_child(WORK_A).await.unwrap();
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        let ended = for_worker(&first, &worker).await.unwrap();
        first.end_worker_scope(&worker).await.unwrap();
        assert_eq!(
            ordinary_folders(&before.syncs.lock().unwrap().last().unwrap().1),
            [WORK_A]
        );

        let restarted_daemon = Arc::new(Recorder::default());
        first.set_publisher(restarted_daemon.clone());
        first.forget_sync().await;
        assert_eq!(
            for_worker(&first, &worker).await.unwrap_err().code,
            "worker_scope_ended"
        );
        assert_eq!(first.for_child(WORK_A).await.unwrap(), ordinary);
        drop(first);

        let fresh = ChildScopes::open("magic-context", &path).unwrap();
        fresh.set_publisher(restarted_daemon.clone());
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        let next = for_worker(&fresh, &worker).await.unwrap();
        assert_ne!(next.scope_ref, ended.scope_ref);
        let syncs = restarted_daemon.syncs.lock().unwrap();
        assert_eq!(ordinary_folders(&syncs[0].1), [WORK_A]);
        assert!(syncs
            .iter()
            .all(|(_, records)| records.iter().all(|r| r.scope_ref != ended.scope_ref)));
    }

    #[tokio::test]
    async fn a_scope_is_not_published_if_its_record_cannot_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        let scopes = ChildScopes::open("magic-context", &path).unwrap();
        let published = Arc::new(Recorder::default());
        scopes.set_publisher(published.clone());
        db.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_scope_save BEFORE INSERT ON schema_migrations_meta
                 BEGIN SELECT RAISE(ABORT, 'scope store unavailable'); END;",
            )
        })
        .unwrap();
        let error = scopes.for_child(WORK_A).await.unwrap_err();
        assert_eq!(error.code, "child_scope_store");
        assert!(published.syncs.lock().unwrap().is_empty());
        db.with_connection(|conn| conn.execute_batch("DROP TRIGGER reject_scope_save;"))
            .unwrap();
        scopes.for_child(WORK_A).await.unwrap();
        assert_eq!(published.syncs.lock().unwrap().len(), 1);
    }

    #[test]
    fn unreadable_ordinary_set_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, 'not json')",
                [format!("{STORE_KEY_PREFIX}magic-context")],
            )
        })
        .unwrap();
        let error = ChildScopes::open("magic-context", &path).err().unwrap();
        assert_eq!(error.code, "child_scope_store");
    }

    #[tokio::test]
    async fn worker_projects_have_separate_scopes_in_the_same_folder() {
        let scopes = ChildScopes::new("magic-context");
        let recorder = Arc::new(Recorder::default());
        scopes.set_publisher(recorder.clone());
        let root = WORK_LAB;
        let plain = scopes.for_child(root).await.unwrap();
        let first = for_worker(
            &scopes,
            &WorkerScope::new(root, "project-a", "run-a").unwrap(),
        )
        .await
        .unwrap();
        let second = for_worker(
            &scopes,
            &WorkerScope::new(root, "project-b", "run-a").unwrap(),
        )
        .await
        .unwrap();
        assert_ne!(first, plain);
        assert_ne!(first, second);
        assert_eq!(scopes.for_child(root).await.unwrap(), plain);
        let syncs = recorder.syncs.lock().unwrap();
        assert_eq!(syncs.len(), 3);
        assert_eq!(syncs[0].1[0], syncs[2].1[0]);
        assert_eq!(syncs[2].1.len(), 3);
        for (record, project) in syncs[2]
            .1
            .iter()
            .zip([None, Some("project-a"), Some("project-b")])
        {
            assert_eq!(record.workdir.as_deref(), Some(root));
            assert_eq!(record.project_id.as_deref(), project);
            assert_eq!(record.carriers, syncs[0].1[0].carriers);
            assert_eq!(
                record.kind,
                if project.is_some() {
                    ScopeKind::Worker
                } else {
                    ScopeKind::Ephemeral
                }
            );
        }
    }

    #[tokio::test]
    async fn refused_worker_publication_leaves_ordinary_scopes_usable() {
        let (scopes, recorder) = setup();
        scopes.for_child(WORK_OLD).await.unwrap();
        recorder.reject_workers.store(true, Ordering::Relaxed);
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        let error = for_worker(&scopes, &worker).await.unwrap_err();
        assert_eq!(error, refusal("worker_refused"));
        scopes.for_child(WORK_NEW).await.unwrap();

        let syncs = recorder.syncs.lock().unwrap();
        assert_eq!(syncs.len(), 4);
        assert_eq!(syncs[1].1[0].kind, ScopeKind::Worker);
        assert_eq!(syncs[2], (3, syncs[0].1.clone()));
        assert_eq!(ordinary_folders(&syncs[3].1), [WORK_NEW, WORK_OLD]);
    }

    #[tokio::test]
    async fn ordinary_records_stay_after_a_failed_sync() {
        let (scopes, recorder) = setup();
        recorder
            .errors
            .lock()
            .unwrap()
            .push_back(refusal("ordinary_refused"));
        let error = scopes.for_child(WORK_OLD).await.unwrap_err();
        assert_eq!(error, refusal("ordinary_refused"));
        scopes.for_child(WORK_NEW).await.unwrap();

        let syncs = recorder.syncs.lock().unwrap();
        assert_eq!(syncs.len(), 2);
        assert_eq!(ordinary_folders(&syncs[1].1), [WORK_NEW, WORK_OLD]);
    }

    #[tokio::test]
    async fn ordinary_sync_evicts_a_worker_that_can_no_longer_be_published() {
        let (scopes, recorder) = setup();
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        for_worker(&scopes, &worker).await.unwrap();
        recorder.reject_workers.store(true, Ordering::Relaxed);
        scopes.for_child(WORK_NEW).await.unwrap();
        let error = for_worker(&scopes, &worker).await.unwrap_err();
        assert_eq!(error.code, "worker_scope_evicted");
        assert!(error.message.contains("worker_refused"), "{error}");

        let syncs = recorder.syncs.lock().unwrap();
        assert_eq!(
            syncs.len(),
            3,
            "an evicted Worker does not get a new publication"
        );
        assert_eq!(ordinary_folders(&syncs[2].1), [WORK_NEW]);
    }

    #[tokio::test]
    async fn ordinary_records_stay_when_retrying_without_workers_also_fails() {
        let (scopes, recorder) = setup();
        scopes.for_child(WORK_OLD).await.unwrap();
        let worker = WorkerScope::new(WORK_LAB, "project", "run").unwrap();
        for_worker(&scopes, &worker).await.unwrap();
        recorder
            .errors
            .lock()
            .unwrap()
            .extend([refusal("first_error"), refusal("retry_error")]);
        assert_eq!(
            scopes.for_child(WORK_NEW).await.unwrap_err(),
            refusal("first_error")
        );
        let error = for_worker(&scopes, &worker).await.unwrap_err();
        assert_eq!(error.code, "worker_scope_evicted");
        scopes.for_child(WORK_LAST).await.unwrap();

        let syncs = recorder.syncs.lock().unwrap();
        assert_eq!(syncs.len(), 5);
        assert_eq!(ordinary_folders(&syncs[3].1), [WORK_NEW, WORK_OLD]);
        assert_eq!(
            ordinary_folders(&syncs[4].1),
            [WORK_LAST, WORK_NEW, WORK_OLD]
        );
    }

    #[cfg(test)]
    fn ordinary_folders(records: &[ScopeRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|record| {
                assert_eq!(record.kind, ScopeKind::Ephemeral);
                record.workdir.as_deref().unwrap()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_relative_folder_or_no_daemon_is_refused_by_name() {
        let scopes = ChildScopes::new("magic-context");
        let error = scopes.for_child("work/a").await.unwrap_err();
        assert_eq!(error.code, "child_scope_invalid_workdir");
        let error = scopes.for_child(WORK_A).await.unwrap_err();
        assert_eq!(error.code, "child_scope_owner_unavailable");
    }
}

#[cfg(test)]
#[path = "child_scopes/session_tests.rs"]
mod session_tests;
