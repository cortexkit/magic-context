//! When dreamer tasks run, and what one task run does.
//!
//! The engine learns a project when a session of it is set up, with the
//! memory profile that session resolved. Every task that profile declares,
//! and that the module implements, gets a schedule for the project; a task
//! of the person's own memories (the global review) gets one schedule for
//! the whole machine instead, and runs in the folder and with the profile of
//! a project that declares it. A task of a workspace's shared memories (the
//! workspace curate) gets one schedule for each workspace of two or more
//! projects, and runs in the folder and with the profile of one of its
//! projects seen in this process. A task that runs once per workspace (the
//! workspace lift) gets no schedule: the engine starts it for a project
//! whose workspace holds two or more projects, and records the workspace it
//! completed for. Once a minute the engine starts every due task whose owner
//! it can run in this process. There is no cap of the engine's own on how
//! many run at once: provider limits come back from routing or the runner as
//! waits.
//!
//! One run takes its owner's lock (one writer per owner's memories at a
//! time), asks the task for its batches, and sends each to a model
//! ([`super::run`]). The lift writes a project's memories and its
//! workspace's, so it takes both locks, in the one order every run takes
//! them in ([`store::lock_order`]). Each accepted reply is applied in its
//! own transaction, with the locks checked in that same transaction, so a
//! run that lost one writes nothing more. A run that used its token budget
//! stops before its next batch; what it already applied stays.
//!
//! The lock keeps two writers of one computer apart; in a build with the
//! `memory-replica` feature, the role lease keeps two computers apart
//! ([`super::lease`]). Before it takes its locks, a run
//! opens the watch of each owner's role, and a run whose role this computer
//! doesn't hold, or that Entorhinal doesn't answer for within
//! [`lease::FIRST_NOTICE`], is skipped with the reason, its schedule moving
//! on as for any skip. Before each paid batch the run checks that its
//! acting window is still at least [`lease::MARGIN_MS`] ahead and records
//! the generation it acts under in its journal, which refuses one older
//! than it has seen; what the batch applies carries that generation to the
//! user's other computers. The model's answer can take longer than the
//! window left, so the run checks the window again, with the same margin,
//! right before it commits the batch, and discards the batch when it has
//! closed. A run that lost its role stops before its next batch
//! (`lease_lost`); one asked for its role finishes the batch in flight and
//! stops (`handed_back`). The watch closes when the run ends.

use std::collections::{BTreeSet, HashMap, HashSet};

#[path = "engine/keeper.rs"]
pub mod keeper;
#[path = "engine/pack_round.rs"]
mod pack_round;
mod personal;
pub use pack_round::RECENT_CHAT_MS;
pub use personal::ScheduleSeed;
#[path = "engine/roots.rs"]
mod roots;
#[path = "engine/route_retry.rs"]
mod route_retry;
#[path = "engine/run_all.rs"]
mod run_all;
pub use run_all::RunAll;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::TransactionBehavior;
use serde_json::{json, Value};

use super::lease::{self, Clock, Lease, RoleLeases, Standing};
use super::run::{self, TaskError, TaskReply, TaskRun};
use super::skip::{Kind as SkipKind, Reason as SkipReason};
use super::store::{self, OwnerKey, RunEnd, Settled};
use super::task::{
    Batch, Owner, PlanningWrite, ReadStore, RunPlan, Task, TaskContext, WithoutBatch,
};
use super::{restart, tasks};
use crate::client::{DispatchCheck, RunnerClient};
use crate::context_db::ContextDb;
use crate::memory_context::project_registry::RegisteredRoots;
use crate::memory_profile::Profile;
use crate::routing::{Router, DREAM_DEMANDS};
use crate::summary::account_wait::ROUTING_NOT_READY;
use crate::workspace_members::{Lookup, WorkspaceMembers};
use roots::RootProgress;

/// What a log line calls a run that panicked.
const RUN_JOB: &str = "dreamer run";
/// What a log line calls a panicked check whether a workspace gets schedules.
const CHECK_JOB: &str = "dreamer workspace check";
/// What a log line calls a batch of a run that panicked.
const BATCH_JOB: &str = "dreamer batch";
/// What the run's record says of a batch that panicked.
const BATCH_PANICKED: &str = "the batch panicked";

/// How long a lock lasts without renewal: longer than one model batch.
/// A stalled writer can still be alive when its lock expires.
const LOCK_MS: i64 = run::RUN_TIMEOUT.as_millis() as i64 + 5 * 60_000;

/// How long [`Engine::finish_due`] waits between its tries to record the end of
/// a run.
const SETTLE_PAUSES: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How often the engine looks for due tasks. A schedule names minutes, so a
/// task starts within a minute of its slot.
pub const TICK: Duration = Duration::from_secs(60);
const NIGHTLY_ROUTING_REFUSAL_LIMIT: u8 = 10;
/// When a primer's child fails without its model answering, only that primer
/// may be affected, or the provider may be down for all of them. The next
/// primer tells which: when this many in a row fail that way, the run ends.
const SHARED_PRIMER_FAILURES_IN_A_ROW: usize = 2;

pub use crate::config::dreamer_settings::Settings;

/// Each task kind's default schedule. A kind not listed has no default.
const DEFAULT_SCHEDULES: &[(&str, &str)] = &[
    ("keeper", "0 2 * * *"),
    ("map-memories", "0 2 * * *"),
    ("verify", "0 3 * * *"),
    ("verify-broad", "0 4 * * 0"),
    ("curate", "0 4 * * 0"),
    ("curate-workspace", "0 4 * * 0"),
    ("compress-cues", "0 4 * * *"),
    ("classify-memories", "0 6 * * *"),
    ("reflect-events", "0 5 * * *"),
    ("review-user-memories", "0 3 * * *"),
    ("promote-primers", "0 3 * * *"),
    ("refresh-primers", "0 3 * * *"),
    ("maintain-docs", "30 5 * * *"),
];

/// The default schedule of `kind`: empty for a kind without one.
pub fn default_schedule(kind: &str) -> &'static str {
    DEFAULT_SCHEDULES
        .iter()
        .find(|(known, _)| *known == kind)
        .map_or("", |(_, schedule)| schedule)
}

/// The kinds that have a default schedule.
#[cfg(any(test, feature = "test-support"))]
pub fn scheduled_kinds() -> impl Iterator<Item = &'static str> {
    DEFAULT_SCHEDULES.iter().map(|(kind, _)| *kind)
}

/// How the apps name each task kind to the person, in English: a short
/// title and one sentence on what a run does. The app read `dreamer.status`
/// adds both to a task whose kind is listed here. A kind with a default
/// schedule, or one the dreamer runs, must have an entry (a test checks both
/// lists). A task has one name everywhere, so a kind with settings has the
/// title and the description of its settings group, word for word; a test in
/// `mc-module`, which sees both, compares them.
const TASK_WORDS: &[(&str, &str, &str)] = &[
    (
        "keeper",
        "Memory keeper",
        "Checks the project's memories against its code, its history and each other, and corrects, merges or archives what is out of date. Changes it isn't very sure of become proposals.",
    ),
    (
        "map-memories",
        "Link memories to files",
        "Finds the files each memory is about, so that a later check knows what to read.",
    ),
    (
        "verify",
        "Check new and changed memories",
        "Reads the code behind memories that are new or whose files changed, and corrects or archives the ones that are no longer true.",
    ),
    (
        "verify-broad",
        "Check all memories against the project",
        "The full check: every memory is read against the project, not only the ones that are new or whose files changed.",
    ),
    (
        "curate",
        "Tidy up memories",
        "Merges memories that say the same thing, shortens long ones and archives those that add nothing.",
    ),
    (
        "curate-workspace",
        "Tidy up workspace memories",
        "Tidies the memories that all projects of a workspace share: merges repeats, shortens long ones and archives those that add nothing.",
    ),
    (
        "lift-workspace",
        "Share memories with the workspace",
        "Moves memories that hold for every project of the workspace to the workspace's memories.",
    ),
    (
        "compress-cues",
        "Write notes for the picture of memories",
        "Writes a short note on each memory, for the picture of the memories that didn't fit into the chat.",
    ),
    (
        "classify-memories",
        "Rate how important memories are",
        "Rates how important each new memory is and marks safety rules, so that the most important ones stay when there isn't room for all.",
    ),
    (
        "reflect-events",
        "Learn from corrections",
        "Looks for mistakes and corrections that came up on several days, and saves what to do better as a memory.",
    ),
    (
        "review-user-memories",
        "Review what is known about you",
        "Checks what was noted about how you work and keeps what recurs as a memory.",
    ),
    (
        "promote-primers",
        "Collect repeated questions",
        "Finds questions that came up on several days, so that they get a stored answer.",
    ),
    (
        "refresh-primers",
        "Update answers to repeated questions",
        "Collects questions that keep coming up, writes their answers from the project and updates the ones that are out of date.",
    ),
    (
        "maintain-docs",
        "Suggest changes to project documents",
        "Suggests changes to the project's ARCHITECTURE.md and STRUCTURE.md when the code has moved on.",
    ),
];

/// The title and description the apps show for a task of `kind`; `None`
/// for a kind without an entry.
pub fn task_words(kind: &str) -> Option<(&'static str, &'static str)> {
    TASK_WORDS
        .iter()
        .find(|(known, _, _)| *known == kind)
        .map(|(_, title, description)| (*title, *description))
}

fn schedule(settings: &Settings, kind: &str) -> String {
    settings
        .schedules
        .get(kind)
        .cloned()
        .unwrap_or_else(|| default_schedule(kind).to_owned())
}

/// A project seen in this process, its runner folder for tasks that read
/// no code, and the profile its tasks come from.
#[derive(Clone)]
struct Project {
    root: String,
    profile: Arc<Profile>,
    /// The settings its schedules were made under. Seeing the project again
    /// with the same root, profile and settings changes nothing.
    settings: Settings,
}

#[derive(Default)]
struct StartupRecovery {
    ready: bool,
    /// Keeper sessions left started whose saved verdicts wait for the
    /// project's memory pack: it says which categories the keeper may change,
    /// and it's known only once the project was seen in this process.
    waiting: Vec<keeper::Recovery>,
    reported: Vec<RecoveryFailure>,
}

impl StartupRecovery {
    fn failed(&mut self, class: RecoveryFailure) {
        if !self.reported.contains(&class) {
            tracing::warn!(target: "mc_module::dreamer::engine", ?class, "ck-mc: dreamer: closing interrupted runs failed");
            self.reported.push(class);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryFailure {
    Sqlite(rusqlite::ErrorCode),
    StoreRead,
    Keeper,
}

/// The dreamer of one module process.
pub struct Engine {
    /// Names this process in the locks it holds.
    holder: String,
    pid: u32,
    recovery: Arc<Mutex<StartupRecovery>>,
    tasks: Arc<Vec<Box<dyn Task>>>,
    projects: Mutex<HashMap<String, Project>>,
    roots: Mutex<roots::Registry>,
    /// Where the person's own tasks run ([`Task::global`]): the first project
    /// seen in this process whose profile declares one, by id, with its
    /// folder and profile. Those tasks read no project files, but a runner
    /// creates a child session only in a folder, and the profile supplies
    /// the task's prompts and categories. The choice changes only when that
    /// project is seen again with a profile that declares no such task.
    global: Mutex<Option<(String, Project)>>,
    /// The workspace each project seen in this process is in, by its memory
    /// context: what a task that runs once per workspace ([`Task::once`])
    /// runs for, and the workspaces whose shared memories get a schedule
    /// ([`Task::workspace`]). A project in no workspace has no entry.
    workspaces: Mutex<HashMap<String, String>>,
    /// Projects seen in this process whose memory pack was refused, with the
    /// sentence that says why. A project's pack is what declares its nightly
    /// tasks and their texts; with the pack refused nothing says which tasks
    /// the project has, and running the bundled coding pack's tasks instead
    /// would silently replace the pack it asked for. Such a project runs no
    /// nightly task, and carries neither the person's tasks nor a
    /// workspace's.
    refused: Mutex<HashMap<String, String>>,
    /// Owners reserved in this process, and the task holding each reservation.
    running: Arc<Mutex<HashMap<OwnerKey, String>>>,
    project_only: bool,
    app_holds_loaded: std::sync::OnceLock<()>,
    closed_apps_waiting: Mutex<HashSet<String>>,
    deleted_app_chats: Mutex<HashSet<cortexkit_role_compaction::read::SessionRef>>,
    chat_sources: Mutex<Option<super::chat_filter::ReadSources>>,
    /// Consecutive routing readiness refusals for each owner's scheduled task.
    routing_refusals: Mutex<HashMap<(OwnerKey, String), u8>>,
    route_retries: Mutex<route_retry::RouteRetries>,
    /// Workspaces whose schedules a round is checking with Entorhinal.
    checking: Mutex<HashSet<String>>,
    /// The embedding provider the person's settings configure for a
    /// project's folder, when they configure one. A project's run plans
    /// with it ([`Task::plan`]); without a source no run has one.
    embedding: Option<EmbeddingSource>,
    keeper_settings: Option<KeeperSettings>,
    /// Whether a project enables the memory mural, an image of the memories
    /// that do not fit in the text memory block. When it is off, skip
    /// `compress-cues`, the paid maintenance task that shortens those
    /// memories into cues for the image.
    mural_enabled: Option<MuralEnabled>,
    /// Where runs open their roles' lease watches.
    leases: Arc<dyn RoleLeases>,
    /// The monotonic clock acting windows are read on.
    clock: Clock,
    /// The maintenance pool and the module runtime that owns lease I/O.
    runtimes: std::sync::OnceLock<(tokio::runtime::Handle, super::runtime::OnRuntime)>,
}

/// Where a run finds the embedding provider for a project's folder.
pub type EmbeddingSource = Arc<dyn Fn(&str) -> Option<crate::embedding::Provider> + Send + Sync>;
type MuralEnabled = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
type KeeperSettings = Arc<dyn Fn() -> Option<Settings> + Send + Sync>;

impl Engine {
    /// Two processes with the same numeric PID must still be distinct lock
    /// holders when they share the store across process namespaces.
    pub fn for_process(tasks: Vec<Box<dyn Task>>) -> Self {
        static HOLDER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        Self::with_holder(
            HOLDER
                .get_or_init(|| process_holder(std::process::id()))
                .clone(),
            tasks,
        )
    }

    /// An engine whose runs open no lease until [`Self::with_leases`] gives
    /// it Entorhinal: until then every run is skipped as unanswered.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(holder: impl Into<String>, tasks: Vec<Box<dyn Task>>) -> Self {
        let mut engine = Self::with_holder(holder, tasks);
        // Standalone task and replay fixtures supply their checkout directly.
        engine.roots.get_mut().unwrap().fixture = true;
        engine
    }

    fn with_holder(holder: impl Into<String>, tasks: Vec<Box<dyn Task>>) -> Self {
        Self {
            holder: holder.into(),
            pid: std::process::id(),
            recovery: Arc::default(),
            tasks: Arc::new(tasks),
            projects: Mutex::default(),
            roots: Mutex::default(),
            global: Mutex::default(),
            workspaces: Mutex::default(),
            refused: Mutex::default(),
            running: Arc::default(),
            project_only: false,
            app_holds_loaded: std::sync::OnceLock::new(),
            closed_apps_waiting: Mutex::default(),
            deleted_app_chats: Mutex::default(),
            chat_sources: Mutex::default(),
            routing_refusals: Mutex::default(),
            route_retries: Mutex::default(),
            checking: Mutex::default(),
            embedding: None,
            keeper_settings: None,
            mural_enabled: None,
            leases: Arc::new(lease::NoEntorhinal),
            clock: lease::system_clock(),
            runtimes: std::sync::OnceLock::new(),
        }
    }

    pub async fn refresh_registry_roots(&self, client: &impl RunnerClient) {
        let answer = crate::memory_context::project_registry::read(client)
            .await
            .map(Arc::new);
        self.roots.lock().expect("dreamer roots").replace(answer);
    }

    pub fn set_chat_exclusions(&self, read: mc_db::chat_sources::ReadSources) {
        *self.chat_sources.lock().expect("dreamer chat sources") = Some(read);
    }

    fn can_read_chat_sources(&self, kind: &str) -> bool {
        if !matches!(
            kind,
            tasks::reflect_events::KIND
                | tasks::refresh_primers::KIND
                | tasks::review_user_memories::KIND
        ) {
            return true;
        }
        let source = self
            .chat_sources
            .lock()
            .expect("dreamer chat sources")
            .clone();
        source.is_none_or(|read| read() != super::chat_filter::Sources::Unreadable)
    }

    /// The latest registry read, never an older answer from before an outage.
    pub fn registered_roots(&self) -> Option<Arc<RegisteredRoots>> {
        self.roots.lock().expect("dreamer roots").answered()
    }

    /// The engine with `leases` as where its runs open their role leases.
    pub fn with_leases(mut self, leases: Arc<dyn RoleLeases>) -> Self {
        self.leases = leases;
        self
    }

    /// The engine reading acting windows on `clock` instead of the
    /// system's monotonic clock.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_idle_for_tests(&self) -> bool {
        self.running.lock().unwrap().is_empty()
    }

    /// The engine with `source` as where a project's runs find their
    /// embedding provider.
    pub fn with_embedding(mut self, source: EmbeddingSource) -> Self {
        self.embedding = Some(source);
        self
    }

    pub fn with_mural_enabled(mut self, enabled: MuralEnabled) -> Self {
        self.mural_enabled = Some(enabled);
        self
    }

    pub fn bind_runtime(&self, dreamer: &tokio::runtime::Handle) {
        assert!(
            self.runtimes
                .set((dreamer.clone(), super::runtime::OnRuntime::current()))
                .is_ok(),
            "the dreamer runtime is bound once, at module start"
        );
    }

    pub fn spawn<F>(&self, work: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match self.runtimes.get() {
            Some((dreamer, _)) => dreamer.spawn(work),
            // Direct engine tests need no second runtime.
            None => tokio::spawn(work),
        }
    }

    /// Recover before dispatch. If the startup attempt fails, a later round
    /// or Run Now can try again, but a successful pass is never repeated.
    pub fn start(&self, db: &ContextDb, now: i64) -> bool {
        let mut state = self.recovery.lock().expect("dreamer recovery");
        if !state.ready && !Self::recover(db, now, &mut state) {
            return false;
        }
        // Before a project's next keeper run: it can't start while an earlier
        // session of the project stands. One that can't be ended is tried
        // again each round and stops no other task.
        if !self.project_only && self.recover_keeper(db, now, &mut state.waiting).is_err() {
            state.failed(RecoveryFailure::Keeper);
        }
        true
    }

    /// Close the runs that a stopped process left open, and list the keeper
    /// sessions it left started.
    fn recover(db: &ContextDb, now: i64, state: &mut StartupRecovery) -> bool {
        let recovery = db
            .with_connection(|conn| {
                restart::recover(
                    conn,
                    now,
                    restart::pid_namespace().as_deref(),
                    restart::probe_pid,
                )
            })
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(code, _) => RecoveryFailure::Sqlite(code.code),
                _ => RecoveryFailure::StoreRead,
            })
            .and_then(|recovery| {
                state.waiting = keeper::left_started(db).map_err(|_| RecoveryFailure::Keeper)?;
                Ok(recovery)
            });
        match recovery {
            Ok(recovery) => {
                if recovery.closed > 0 {
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        closed_count = %recovery.closed,
                        "ck-mc: dreamer: open runs were marked interrupted during startup recovery"
                    );
                }
                for retry in recovery.retries {
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        kind = %retry.kind,
                        resume = %retry.number,
                        spend = "checkpointed",
                        "ck-mc: dreamer: an interrupted task is due again in the same slot"
                    );
                }
                for kind in recovery.limited {
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        %kind,
                        "ck-mc: dreamer: an interrupted task reached the same-slot resume limit"
                    );
                }
                for kind in recovery.alive {
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        %kind,
                        "ck-mc: dreamer: an interrupted task did not resume because its previous writer is still running"
                    );
                }
                state.ready = true;
                true
            }
            Err(class) => {
                state.failed(class);
                false
            }
        }
    }

    /// The task declarations `profile` makes that this engine runs: enabled,
    /// of a kind it implements and has a routing demand for.
    fn declarations<'p>(&self, profile: &'p Profile) -> Vec<&'p Value> {
        profile.body["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|task| task["enabled"].as_bool().unwrap_or(true))
            .filter(|task| {
                let kind = task["kind"].as_str().unwrap_or_default();
                self.task(kind).is_some()
                    && demand(kind).is_some()
                    && (!self.project_only
                        || (!self.is_global(task)
                            && !self.is_workspace(task)
                            && !self.is_once(task)
                            && kind != keeper::KIND))
            })
            .collect()
    }

    /// The kind of `task` and whether the profile enables it, as the
    /// profile this process last saw `project` with declares it. `None` for
    /// a project not seen in this process, or a task its profile doesn't
    /// declare.
    pub fn declared(&self, project: &str, task: &str) -> Option<(String, bool)> {
        let projects = self.projects.lock().expect("dreamer projects");
        let profile = &projects.get(project)?.profile;
        profile.body["tasks"]
            .as_array()?
            .iter()
            .find(|declaration| {
                declaration["id"].as_str().or(declaration["kind"].as_str()) == Some(task)
            })
            .map(|declaration| {
                (
                    declaration["kind"].as_str().unwrap_or_default().to_owned(),
                    declaration["enabled"].as_bool().unwrap_or(true),
                )
            })
    }

    fn task(&self, kind: &str) -> Option<&dyn Task> {
        self.tasks
            .iter()
            .find(|task| task.kind() == kind)
            .map(Box::as_ref)
    }

    /// Whether `declaration` is a task of the person's own memories.
    fn is_global(&self, declaration: &Value) -> bool {
        self.task(declaration["kind"].as_str().unwrap_or_default())
            .is_some_and(|task| task.global())
    }

    /// Whether `declaration` is a task that runs once per project and
    /// workspace instead of on a schedule.
    fn is_once(&self, declaration: &Value) -> bool {
        self.task(declaration["kind"].as_str().unwrap_or_default())
            .is_some_and(|task| task.once())
    }

    /// Whether `declaration` is a task of a workspace's shared memories.
    fn is_workspace(&self, declaration: &Value) -> bool {
        self.task(declaration["kind"].as_str().unwrap_or_default())
            .is_some_and(|task| task.workspace())
    }

    /// Mark every owner in `owners` as having a run in progress in this
    /// process, all or none. `false`, and nothing marked, when one of them
    /// already has one.
    fn claim(&self, owners: &[OwnerKey], task: &str) -> bool {
        let mut running = self.running.lock().expect("dreamer runs");
        if owners.iter().any(|owner| running.contains_key(owner)) {
            return false;
        }
        running.extend(owners.iter().cloned().map(|owner| (owner, task.to_owned())));
        true
    }

    fn release(&self, owners: &[OwnerKey]) {
        let mut running = self.running.lock().expect("dreamer runs");
        for owner in owners {
            running.remove(owner);
        }
    }

    /// Open the lease of each owner's role, in [`store::lock_order`], for a
    /// run that is about to start. `Err` says why the run can't act for one
    /// of them; every watch opened is closed then. A build without the
    /// `memory-replica` feature takes no lease ([`lease::ENABLED`]): the run
    /// gets none, and opens no watch.
    async fn take_leases(&self, owners: &[OwnerKey]) -> Result<Vec<Lease>, SkipReason> {
        // A personal project does not leave this computer. Its shared process
        // reservation and SQLite owner lock already exclude every other run.
        if self.project_only || !lease::ENABLED {
            return Ok(Vec::new());
        }
        let mut held = Vec::new();
        for owner in store::lock_order(owners) {
            let role = lease::role(&owner);
            let lease = match self.runtimes.get() {
                Some((_, module)) => {
                    Lease::open_on(
                        module.clone(),
                        self.leases.clone(),
                        role,
                        self.clock.clone(),
                    )
                    .await
                }
                None => {
                    Lease::open_watch(&*self.leases, &role, &self.clock, Default::default()).await
                }
            };
            match lease {
                Ok(lease) => held.push(lease),
                Err(mut reason) => {
                    close(held).await;
                    if reason.kind == SkipKind::RoleElsewhere && owner.level == "project" {
                        reason.kind = SkipKind::ProjectRoleElsewhere;
                    }
                    return Err(reason);
                }
            }
        }
        Ok(held)
    }

    /// Before a write or paid batch of run `run_id`: whether the run may still act
    /// for every role of `leases`, and if so the generation of each, now
    /// recorded in its journal ([`store::journal_leases`]). `Err` is the
    /// outcome the run ends with, and why. A run without leases (a build
    /// without `memory-replica`) journals nothing, and its changes carry no
    /// epoch.
    async fn fence(
        &self,
        db: &ContextDb,
        run_id: i64,
        leases: &[Lease],
    ) -> Result<Vec<(String, i64)>, (&'static str, String)> {
        if leases.is_empty() {
            return Ok(Vec::new());
        }
        let mut gens = Vec::new();
        for lease in leases {
            match lease.standing(&self.clock).await {
                Standing::Acting { gen } => gens.push((
                    lease.role().to_owned(),
                    i64::try_from(gen).unwrap_or(i64::MAX),
                )),
                Standing::HandedBack => {
                    return Err((
                        "handed_back",
                        format!(
                            "{} was handed over to another computer that asked for it",
                            lease.role()
                        ),
                    ))
                }
                Standing::Lost(reason) => return Err(("lease_lost", reason)),
            }
        }
        match db.with_connection(|conn| store::journal_leases(conn, run_id, &gens)) {
            Ok(Ok(())) => Ok(gens),
            Ok(Err(refused)) => Err(("lease_lost", refused)),
            Err(error) => Err((
                "failed",
                format!("recording the run's leases failed: {error}"),
            )),
        }
    }

    /// Write what a run's planning found ([`RunPlan::write`]) through the
    /// gate ([`Self::commit`]), after fencing the run's roles. `Err` is the
    /// outcome the run ends with, its failure class and why; a refusal ends
    /// it as skipped. A write that fails in the store is recorded with
    /// `failure_class`, the task's class for a failed planning write
    /// ([`Task::planning_write_failure_class`]); losing a role or a lock is
    /// not a failure of the write and records none.
    #[allow(clippy::too_many_arguments)]
    async fn write_planned(
        &self,
        db: &ContextDb,
        owner: &OwnerKey,
        carrier: &str,
        locks: &[OwnerKey],
        run_id: i64,
        leases: &[Lease],
        write: PlanningWrite,
        failure_class: Option<&'static str>,
        deletion_fence: &mc_db::side_chats::Fence,
    ) -> Result<usize, PlanningStop> {
        if lease::ENABLED && !self.project_only && leases.is_empty() {
            return Err(PlanningStop::Other(
                "lease_lost",
                None,
                "the run holds no maintenance role".into(),
            ));
        }
        let gens = self
            .fence(db, run_id, leases)
            .await
            .map_err(|(outcome, reason)| PlanningStop::Other(outcome, None, reason))?;
        let window = || still_acting(leases, &gens, &self.clock);
        let gate = Gate {
            owner,
            carrier,
            locks,
            run_id,
            gens: &gens,
            window: &window,
            deletion_fence: Some((deletion_fence, false)),
        };
        match self.commit(db, &gate, write) {
            Gated::Written(recorded) => Ok(recorded),
            Gated::LockLost => Err(PlanningStop::Other(
                "lock_lost",
                None,
                "the run lost its maintenance lock".into(),
            )),
            Gated::Failed(error) => Err(PlanningStop::Other("failed", failure_class, error)),
            Gated::LeaseClosed(reason) => Err(PlanningStop::Other("lease_lost", None, reason)),
            Gated::Refused(reason) => Err(PlanningStop::Skipped(reason)),
        }
    }

    /// The one way a nightly run's durable effects reach the store: a
    /// batch's answer, what an unusable answer or a step cap leaves behind,
    /// and what planning found without a model (a watermark, a primer
    /// promotion, a docs proposal's new status). Planning itself only reads
    /// ([`super::task::ReadStore`]).
    ///
    /// The write runs in one transaction that holds the run's locks, and
    /// names the run and the role generations its batch was sent under in
    /// the replica outbox, so the person's other computers can tell who held
    /// the role. Just before it commits, still inside that transaction, the
    /// gate checks the acting window of the run's roles and that the project
    /// the run runs with may still run nightly tasks
    /// ([`Self::carrier_refused`]): a project whose memory pack (the package
    /// that declares a project's memory categories and nightly tasks) was
    /// refused runs none. Nothing is awaited between that check and the
    /// commit, so a refusal this process learned before the check rolls the
    /// whole write back, and one learned after it is the same as one
    /// learned after the commit. When a planning write is refused nothing of
    /// that plan is stored: the run ends as skipped with the reason, and a
    /// later run plans again from the watermark it left unchanged. Run rows,
    /// lease journals, locks and schedule settlement are the run's own
    /// bookkeeping and are written outside the gate.
    fn commit<T>(
        &self,
        db: &ContextDb,
        gate: &Gate<'_>,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, String>,
    ) -> Gated<T> {
        let stopped = std::cell::RefCell::new(None);
        let written = write_locked(db, gate.locks, &self.holder, |tx| {
            if let Some((fence, independent_memories)) = gate.deletion_fence {
                if !fence
                    .permits(tx, independent_memories)
                    .map_err(|error| error.to_string())?
                {
                    *stopped.borrow_mut() = Some(Gated::Refused(input_deleted()));
                    return Err("the run's input was deleted".into());
                }
            }
            mc_db::replica_writer::name_writer(tx, "dreamer", Some(gate.run_id), gate.gens)
                .map_err(|error| error.to_string())?;
            let value = write(tx)?;
            mc_db::replica_writer::unname_writer(tx).map_err(|error| error.to_string())?;
            let stop = match (gate.window)() {
                Err(reason) => Some(Gated::LeaseClosed(reason)),
                Ok(()) => self
                    .carrier_refused(gate.owner, gate.carrier)
                    .map(Gated::Refused),
            };
            // A run that showed a model rows of a chat a retire deleted since
            // must not store what it derived from them: its whole result is
            // discarded, updates of existing memories included.
            let stop = match stop {
                Some(stop) => Some(stop),
                None => mc_db::closed_chats::chat_closed_since(tx, gate.run_id)
                    .map_err(|error| error.to_string())?
                    .map(|why| Gated::Refused(SkipReason::new(SkipKind::ChatDeleted, why))),
            };
            if let Some(stop) = stop {
                *stopped.borrow_mut() = Some(stop);
                return Err("the write was stopped before its commit".into());
            }
            Ok(value)
        });
        if let Some(stop) = stopped.into_inner() {
            return stop;
        }
        match written {
            Ok(Some(value)) => Gated::Written(value),
            Ok(None) => Gated::LockLost,
            Err(error) => Gated::Failed(error),
        }
    }

    /// The project a task of `workspace`'s shared memories runs with: of
    /// the projects seen in this process in that workspace, the first by id
    /// whose profile declares such a task (`task`, when one is named), with
    /// its folder and profile. The task reads no project files, but a
    /// runner creates a child session only in a folder, and the profile
    /// supplies the task's prompts and categories.
    fn workspace_carrier(&self, workspace: &str, task: Option<&str>) -> Option<(String, Project)> {
        let projects = self.projects.lock().expect("dreamer projects");
        let workspaces = self.workspaces.lock().expect("dreamer workspaces");
        let mut members: Vec<(&String, &Project)> = projects
            .iter()
            .filter(|(id, _)| workspaces.get(*id).map(String::as_str) == Some(workspace))
            .collect();
        members.sort_by(|a, b| a.0.cmp(b.0));
        members
            .into_iter()
            .find(|(_, project)| {
                self.declarations(&project.profile)
                    .into_iter()
                    .any(|declaration| {
                        self.is_workspace(declaration)
                            && task.is_none_or(|task| declaration["id"].as_str() == Some(task))
                    })
            })
            .map(|(id, project)| (id.clone(), project.clone()))
    }

    /// Learn which workspace `project` is in, from its memory context: the
    /// workspace a task that runs once per workspace runs for. `None` for a
    /// project in no workspace.
    pub fn see_workspace(&self, project: &str, workspace: Option<&str>) {
        let mut workspaces = self.workspaces.lock().expect("dreamer workspaces");
        match workspace {
            Some(workspace) => {
                workspaces.insert(project.to_owned(), workspace.to_owned());
            }
            None => {
                workspaces.remove(project);
            }
        }
    }

    /// Forget every project seen in this process that `settings` no longer
    /// runs for, with its workspace and any of the person's own tasks it
    /// carried, so nothing starts for it until the settings list it again.
    /// Its schedules stay in the store and are picked up when it is.
    pub fn retain_projects(&self, settings: &Settings) {
        self.projects
            .lock()
            .expect("dreamer projects")
            .retain(|project, _| settings.runs_for(project));
        self.workspaces
            .lock()
            .expect("dreamer workspaces")
            .retain(|project, _| settings.runs_for(project));
        let mut carrier = self.global.lock().expect("dreamer global owner");
        if carrier
            .as_ref()
            .is_some_and(|(project, _)| !settings.runs_for(project))
        {
            *carrier = None;
        }
        drop(carrier);
        self.refused
            .lock()
            .expect("dreamer refused projects")
            .retain(|project, _| settings.runs_for(project));
    }

    /// Learn `project` from this round's folder context: with the pack the
    /// record chose, or
    /// the bundled coding pack when it chose none, as its prompts render;
    /// or, when the context's pack choice was refused, as a project that
    /// runs no nightly task ([`Self::see_refused_project`]).
    pub fn see_project_context(
        &self,
        db: &ContextDb,
        project: &str,
        root: &str,
        context: Option<&crate::memory_profile::MemoryContext>,
        settings: &Settings,
        now: i64,
    ) {
        if let Some(reason) = crate::memory_categories::pack_state(context).reason {
            self.see_refused_project(project, reason);
            return;
        }
        match crate::memory_profile::prompt_profile(context) {
            Ok(profile) => self.see_project(db, project, root, Arc::new(profile), settings, now),
            Err(refusal) => tracing::warn!(
                target: "mc_module::dreamer::engine",
                %project,
                ?refusal,
                "ck-mc: dreamer: the project's memory profile could not load"
            ),
        }
    }

    /// Learn that `project`'s memory pack was refused, `reason` saying why.
    /// Until a session of it has a pack again it runs no nightly task: the
    /// engine forgets it as a project it runs tasks for, the person's tasks
    /// it carried move to the next project that declares them, and each of
    /// its schedules that comes due is skipped with the reason. Its
    /// schedules stay in the store and run again once it has a pack.
    pub fn see_refused_project(&self, project: &str, reason: &str) {
        if project == crate::memory_levels::SUMMARY_ONLY_STAGE_KEY {
            return;
        }
        self.refused
            .lock()
            .expect("dreamer refused projects")
            .insert(project.to_owned(), reason.to_owned());
        self.projects
            .lock()
            .expect("dreamer projects")
            .remove(project);
        let carries = self
            .global
            .lock()
            .expect("dreamer global owner")
            .as_ref()
            .is_some_and(|(carrier, _)| carrier == project);
        if !carries {
            return;
        }
        let next = {
            let projects = self.projects.lock().expect("dreamer projects");
            let mut eligible: Vec<(&String, &Project)> = projects
                .iter()
                .filter(|(_, seen)| {
                    self.declarations(&seen.profile)
                        .into_iter()
                        .any(|declaration| self.is_global(declaration))
                })
                .collect();
            eligible.sort_by(|a, b| a.0.cmp(b.0));
            eligible
                .first()
                .map(|(id, seen)| ((*id).clone(), (*seen).clone()))
        };
        *self.global.lock().expect("dreamer global owner") = next;
    }

    /// Why a run for `owner` that runs with the project `carrier` may not
    /// start, or write, now: that project's memory pack was refused after
    /// the run was queued. A run is queued with the project it was learned
    /// with, and a later round can learn the refusal while the run waits to
    /// start or between its batches; such a project runs no nightly task,
    /// and carries neither the person's tasks nor a workspace's, so the run
    /// writes nothing. `None` while the project may run tasks.
    fn carrier_refused(&self, owner: &OwnerKey, carrier: &str) -> Option<SkipReason> {
        let refused = self.refused.lock().expect("dreamer refused projects");
        let reason = refused.get(carrier)?;
        Some(SkipReason::new(
            SkipKind::PackRefused,
            if owner.level == "project" && owner.owner_id == carrier {
                format!("{reason}; the project runs no nightly task without its memory pack")
            } else {
                format!(
                "{reason}; {carrier}, the project this task runs with, runs no nightly task without its memory pack"
            )
            },
        ))
    }

    fn carrier_unavailable(&self, owner: &OwnerKey, carrier: &str) -> Option<SkipReason> {
        self.carrier_refused(owner, carrier).or_else(|| {
            (!self
                .projects
                .lock()
                .expect("dreamer projects")
                .contains_key(carrier))
            .then(|| {
                SkipReason::new(
                    SkipKind::ProjectUnavailable,
                    format!("{carrier}, the project this task runs with, is unavailable"),
                )
            })
        })
    }

    /// Learn `project` from a session set up for it, and schedule its tasks.
    /// A task of the person's own memories gets one schedule for the whole
    /// machine, however many projects declare it. `root` is the folder its
    /// runs use; seeing the project again with another folder moves its
    /// later runs there and leaves its schedules as they are.
    pub fn see_project(
        &self,
        db: &ContextDb,
        project: &str,
        root: &str,
        profile: Arc<Profile>,
        settings: &Settings,
        now: i64,
    ) {
        if project == crate::memory_levels::SUMMARY_ONLY_STAGE_KEY {
            return;
        }
        let seen = Project {
            root: root.to_owned(),
            profile,
            settings: settings.clone(),
        };
        // A project whose pack arrives is no longer refused; its schedules
        // run again from their next slots.
        self.refused
            .lock()
            .expect("dreamer refused projects")
            .remove(project);
        let unchanged = self
            .projects
            .lock()
            .expect("dreamer projects")
            .get(project)
            .is_some_and(|known| {
                known.root == seen.root
                    && known.profile.digest == seen.profile.digest
                    && known.settings == seen.settings
            });
        if unchanged {
            // The person's tasks may have lost the project they ran with
            // while this one stayed the same.
            self.offer_global(project, &seen);
            return;
        }
        let owner = OwnerKey::project(project);
        let global = OwnerKey::global();
        let scheduled = db.with_connection(|conn| {
            for declaration in self.declarations(&seen.profile) {
                // A task that runs once per workspace never gets a schedule,
                // whatever the settings say; the rounds start it instead. A
                // task of a workspace's shared memories is scheduled for the
                // workspace, not for each of its projects.
                if self.is_once(declaration) || self.is_workspace(declaration) {
                    continue;
                }
                let kind = declaration["kind"].as_str().unwrap_or_default();
                let task = declaration["id"].as_str().unwrap_or(kind);
                let owner = if self.is_global(declaration) {
                    &global
                } else {
                    &owner
                };
                let schedule = if kind == keeper::KIND
                    && (crate::memory_levels::is_reserved_project_key(project)
                        || !settings.keeper_runs_for(project))
                {
                    String::new()
                } else {
                    schedule(settings, kind)
                };
                store::ensure_schedule(conn, owner, task, &schedule, now)?;
            }
            Ok::<_, rusqlite::Error>(())
        });
        if let Err(error) = scheduled {
            tracing::warn!(target: "mc_module::dreamer::engine", %project, %error, "ck-mc: dreamer: scheduling a project failed");
            return;
        }
        tell(db, &owner);
        self.offer_global(project, &seen);
        self.projects
            .lock()
            .expect("dreamer projects")
            .insert(project.to_owned(), seen);
    }

    /// Let `project` carry the person's own tasks when none does yet, or
    /// update what it carries them with when it already does. A carrier
    /// whose profile no longer declares such a task gives them up.
    fn offer_global(&self, project: &str, seen: &Project) {
        let declares = self
            .declarations(&seen.profile)
            .into_iter()
            .any(|declaration| self.is_global(declaration));
        let mut carrier = self.global.lock().expect("dreamer global owner");
        if carrier
            .as_ref()
            .is_none_or(|(carries, _)| carries == project)
        {
            *carrier = declares.then(|| (project.to_owned(), seen.clone()));
        }
    }

    /// Start every due task whose owner this process can run: a project seen
    /// in this process, or the person's own memories once any project that
    /// declares their tasks has been seen. A due task of a project not seen
    /// since the process started stays due until the module learns a carrier.
    #[cfg(any(test, feature = "test-support"))]
    pub fn tick<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
    ) {
        self.tick_checked(db, client, settings, now, None);
    }

    pub fn tick_checked<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
        checked: Option<&BTreeSet<String>>,
    ) {
        if !self.start(db, now) {
            return;
        }
        self.keeper_lists_on_tick(db, settings, now);
        let due = match db.with_connection(|conn| store::due(conn, now)) {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(target: "mc_module::dreamer::engine", %error, "ck-mc: dreamer: reading due tasks failed");
                return;
            }
        };
        let refused = self
            .refused
            .lock()
            .expect("dreamer refused projects")
            .clone();
        // Due schedules skipped this round because the project they run
        // with has its pack refused, by owner, each with why: a project's
        // own; the person's, when every project seen in this process has
        // its pack refused; and a workspace's, when every project of it seen
        // in this process has.
        let mut skipped = RefusedSlots::new();
        let mut skip = |due: store::Due, reason: &dyn Fn() -> SkipReason| {
            skipped
                .entry((due.owner.level.clone(), due.owner.owner_id.clone()))
                .or_insert_with(|| (reason(), Vec::new()))
                .1
                .push(due);
        };
        let mut retries = self.route_retry_candidates(db, now);
        // A run can finish on the maintenance pool while the round is still
        // walking due work. Leave sibling retries for a later round anyway.
        let mut reserved_this_round = (!retries.is_empty()).then(HashSet::new);
        retries.sort_by(|a, b| {
            (&a.slot.owner.level, &a.slot.owner.owner_id, &a.slot.task).cmp(&(
                &b.slot.owner.level,
                &b.slot.owner.owner_id,
                &b.slot.task,
            ))
        });
        let due = due.into_iter().map(|slot| (slot, None)).chain(
            retries
                .into_iter()
                .map(|wait| (wait.slot.clone(), Some(wait))),
        );
        for (due, retry) in due {
            if due.owner.level == "project" {
                if let Some(reason) = refused.get(&due.owner.owner_id) {
                    if retry.is_none() {
                        skip(due, &|| {
                            SkipReason::new(
                                SkipKind::PackRefused,
                                format!(
                                "{reason}; the project runs no nightly task without its memory pack"
                            ),
                            )
                        });
                    }
                    continue;
                }
            }
            let carrier = self.carrier_for(&due);
            let Some((carrier, Project { root, profile, .. })) = carrier else {
                if retry.is_some() {
                    continue;
                }
                // The person's tasks have no project to run with when every
                // project seen has its pack refused, and a workspace's have
                // none when every project of it seen has: the slot is
                // skipped, not kept due, so they don't all start at once
                // later. A workspace none of whose projects this process has
                // seen keeps waiting for one.
                if due.owner.level == "global"
                    && !refused.is_empty()
                    && self.projects.lock().expect("dreamer projects").is_empty()
                {
                    skip(due, &|| {
                        SkipReason::new(SkipKind::NoProjectPack, "every project on this computer has its memory pack refused; the person's tasks run with a project that has one")
                    });
                } else if due.owner.level == "workspace"
                    && self.workspace_refused(&due.owner.owner_id, &refused)
                {
                    let workspace = due.owner.owner_id.clone();
                    skip(due, &|| {
                        SkipReason::new(SkipKind::NoWorkspacePack, format!("every project of workspace {workspace} this module has seen has its memory pack refused; the workspace's tasks run with one of its projects that has one"))
                    });
                }
                continue;
            };
            // Refusing a carrier can expose another one during the round.
            // Work stays due until a round has read the new carrier's pack record.
            if checked.is_some_and(|checked| !checked.contains(&carrier)) {
                continue;
            }
            let owners = std::slice::from_ref(&due.owner);
            if retry.is_some()
                && reserved_this_round
                    .as_ref()
                    .is_some_and(|reserved| reserved.contains(&due.owner))
            {
                continue;
            }
            if !self.claim(owners, &due.task) {
                continue;
            }
            if retry
                .as_ref()
                .is_some_and(|wait| !self.consume_route_retry(wait))
            {
                self.release(owners);
                continue;
            }
            if let Some(reserved) = &mut reserved_this_round {
                reserved.insert(due.owner.clone());
            }
            let engine = Arc::clone(self);
            let (db, client, settings) = (Arc::clone(db), Arc::clone(client), settings.clone());
            self.spawn(async move {
                let owner = due.owner.clone();
                let start = retry.map_or(DueStart::Scheduled, DueStart::RouteRetry);
                let run = engine.run_due(
                    &db, &*client, &settings, due, &carrier, &root, &profile, start,
                );
                crate::job_panic::caught(RUN_JOB, &owner.owner_id, run).await;
                engine.release(std::slice::from_ref(&owner));
            });
        }
        self.skip_refused(db, skipped, now);
        self.start_once(db, client, settings, now, checked);
        self.schedule_workspaces(db, client, settings, now);
    }

    /// Whether `workspace` has projects this process has seen and every one
    /// of them is in `refused`, so none can carry its tasks. False for a
    /// workspace whose projects this process hasn't seen yet.
    fn workspace_refused(&self, workspace: &str, refused: &HashMap<String, String>) -> bool {
        let workspaces = self.workspaces.lock().expect("dreamer workspaces");
        let mut members = workspaces
            .iter()
            .filter(|(_, of)| of.as_str() == workspace)
            .map(|(project, _)| project)
            .peekable();
        members.peek().is_some() && members.all(|project| refused.contains_key(project))
    }

    /// Skip each due schedule in `skipped` (by owner level and id, with why)
    /// the way a run that can't start here is skipped: its schedule records
    /// the reason and moves to its next slot, once ([`store::settle_slot`]).
    /// One line is logged for each owner.
    fn skip_refused(&self, db: &ContextDb, skipped: RefusedSlots, now: i64) {
        for ((level, id), (reason, dues)) in skipped {
            let whose = match level.as_str() {
                "global" => "(the person's)".to_owned(),
                "workspace" => format!("(workspace {id})"),
                _ => id,
            };
            let mut tasks = Vec::new();
            let settled = db.with_connection(|conn| {
                dues.iter().try_for_each(|due| {
                    store::settle_slot(
                        conn,
                        due,
                        &Settled::Skipped {
                            reason: reason.clone(),
                        },
                        None,
                        now,
                    )
                    .map(|settled| {
                        if settled {
                            self.clear_routing_refusals(due);
                            tasks.push(due.task.as_str());
                        }
                    })
                })
            });
            if !tasks.is_empty() {
                tracing::info!(
                    target: "mc_module::dreamer::engine",
                    project = %whose,
                    tasks = ?tasks,
                    reason = %reason.technical,
                    "ck-mc: dreamer: skipped the due tasks of a project whose memory pack was refused"
                );
            }
            if let Err(error) = settled {
                tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    project = %whose,
                    %error,
                    "ck-mc: dreamer: recording skipped tasks failed"
                );
            }
            if let Some(due) = dues.first() {
                tell(db, &due.owner);
            }
        }
    }

    /// Give each workspace a project seen in this process is in a schedule
    /// for every task of its shared memories ([`Task::workspace`]) that the
    /// workspace's carrier project declares ([`Self::workspace_carrier`]),
    /// once Entorhinal lists two or more projects in it. A workspace of one
    /// project shares no memories and gets no schedule; nor does one
    /// Entorhinal doesn't answer for, until a later round asks again. Its
    /// answer is kept for a while, so most rounds don't wait on it. Seeing a
    /// schedule again changes it only when the settings changed it.
    fn schedule_workspaces<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
    ) {
        let workspaces: BTreeSet<String> = self
            .workspaces
            .lock()
            .expect("dreamer workspaces")
            .values()
            .cloned()
            .collect();
        for workspace in workspaces {
            let Some((_, carrier)) = self.workspace_carrier(&workspace, None) else {
                continue;
            };
            let tasks: Vec<(String, String)> = self
                .declarations(&carrier.profile)
                .into_iter()
                .filter(|declaration| self.is_workspace(declaration))
                .map(|declaration| {
                    let kind = declaration["kind"].as_str().unwrap_or_default();
                    let task = declaration["id"].as_str().unwrap_or(kind);
                    (task.to_owned(), schedule(settings, kind))
                })
                .collect();
            if !self
                .checking
                .lock()
                .expect("dreamer workspace checks")
                .insert(workspace.clone())
            {
                continue;
            }
            let engine = Arc::clone(self);
            let (db, client) = (Arc::clone(db), Arc::clone(client));
            self.spawn(async move {
                let check = async {
                    if let Lookup::Members(members) =
                        crate::workspace_members::workspace_members(&*client, &workspace).await
                    {
                        if members.members.len() >= 2 {
                            let owner = OwnerKey::workspace(&workspace);
                            if let Err(error) = db.with_connection(|conn| {
                                for (task, schedule) in &tasks {
                                    store::ensure_schedule(conn, &owner, task, schedule, now)?;
                                }
                                Ok::<_, rusqlite::Error>(())
                            }) {
                                tracing::warn!(
                                    target: "mc_module::dreamer::engine",
                                    %workspace,
                                    %error,
                                    "ck-mc: dreamer: scheduling a workspace failed"
                                );
                            }
                        }
                    }
                };
                // A check that panicked is over too: a workspace left marked
                // as being checked would get no schedule until a restart.
                crate::job_panic::caught(CHECK_JOB, &workspace, check).await;
                engine
                    .checking
                    .lock()
                    .expect("dreamer workspace checks")
                    .remove(&workspace);
            });
        }
    }

    /// Start each task that runs once per workspace ([`Task::once`]) for
    /// every project seen in this process whose workspace it has not
    /// completed for yet, unless its last attempt is too recent to try
    /// again ([`once_retry_at`]) or a run of the project is in progress.
    /// Whether the workspace holds two or more projects is asked of
    /// Entorhinal in the started task, before anything is locked or
    /// recorded.
    fn start_once<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        now: i64,
        checked: Option<&BTreeSet<String>>,
    ) {
        for (project, seen, workspace) in self.once_projects() {
            // A project whose folder is gone waits for a round that finds
            // one; nothing is recorded for it meanwhile.
            if checked.is_some_and(|checked| !checked.contains(&project))
                || folder_missing(&seen.root).is_some()
            {
                continue;
            }
            let declarations: Vec<Value> = self
                .declarations(&seen.profile)
                .into_iter()
                .filter(|declaration| self.is_once(declaration))
                .cloned()
                .collect();
            let owner = OwnerKey::project(&project);
            for declaration in declarations {
                if !self.once_ready(db, &owner, &workspace, &declaration, now) {
                    continue;
                }
                // The lift writes the project's memories and the
                // workspace's, so no other run of either may be in progress.
                let owners = [OwnerKey::workspace(&workspace), owner.clone()];
                let kind = declaration["kind"].as_str().unwrap_or_default();
                let task = declaration["id"].as_str().unwrap_or(kind);
                if !self.claim(&owners, task) {
                    continue;
                }
                let engine = Arc::clone(self);
                let (db, client, settings) = (Arc::clone(db), Arc::clone(client), settings.clone());
                let (project, seen, workspace) = (project.clone(), seen.clone(), workspace.clone());
                self.spawn(async move {
                    let run = engine.run_once(
                        &db,
                        &*client,
                        &settings,
                        &project,
                        &workspace,
                        &seen,
                        &declaration,
                    );
                    crate::job_panic::caught(RUN_JOB, &project, run).await;
                    engine.release(&owners);
                });
                // One run per project at a time: another such task waits for
                // a later round.
                break;
            }
        }
    }

    /// Run once-per-workspace `declaration` for `project` in `workspace`,
    /// when Entorhinal lists two or more projects in that workspace, and
    /// record how it ended. Without that answer nothing is locked or
    /// recorded, so a later round asks again.
    #[allow(clippy::too_many_arguments)]
    async fn run_once<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &C,
        settings: &Settings,
        project: &str,
        workspace: &str,
        seen: &Project,
        declaration: &Value,
    ) {
        let kind = declaration["kind"].as_str().unwrap_or_default();
        let task = declaration["id"].as_str().unwrap_or(kind);
        let owner = OwnerKey::project(project);
        // A run that can't act is recorded as one that did not complete, so
        // the next try waits out the once-task's retry wait
        // (`once_retry_at`) instead of coming every round.
        let skip = |reason: SkipReason| {
            let mut end = RunEnd::default();
            end.skip(reason.clone());
            match db.with_connection(|conn| {
                store::settle_once(conn, &owner, task, workspace, None, &end, now_ms())
            }) {
                Ok(()) => tracing::info!(
                    target: "mc_module::dreamer::engine",
                    %task,
                    %project,
                    %workspace,
                    reason = %reason.technical,
                    "ck-mc: dreamer: skipped a project task in a workspace"
                ),
                Err(error) => tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    %task,
                    %project,
                    %error,
                    "ck-mc: dreamer: recording a task for the project failed"
                ),
            }
            tell(db, &owner);
        };
        // The round that started it learned the project with its pack; a
        // later one may have learned it was refused since.
        if let Some(reason) = self.carrier_refused(&owner, project) {
            skip(reason);
            return;
        }
        let members = match crate::workspace_members::workspace_members(client, workspace).await {
            Lookup::Members(members) if members.members.len() >= 2 => members,
            // A workspace of one project has nothing to lift into, and one
            // Entorhinal doesn't list or doesn't answer for is asked again on
            // a later round. None of them counts as done.
            Lookup::Members(_) | Lookup::Unknown | Lookup::NotAnswering => return,
        };
        // The lift moves rows from the project to the workspace, so it holds
        // both owners' locks, taken together in the one order every run
        // takes them in (`store::lock_order`): workspace, then project.
        let locks = [OwnerKey::workspace(workspace), owner.clone()];
        let release = |db: &ContextDb| {
            if let Err(error) =
                db.with_connection(|conn| store::unlock_all(conn, &locks, &self.holder))
            {
                tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    %project,
                    %error,
                    "ck-mc: dreamer: releasing the project's locks failed"
                );
            }
        };
        // It writes both owners' memories, so it acts only while this
        // computer holds both roles, taken in the same order.
        let leases = match self.take_leases(&locks).await {
            Ok(leases) => leases,
            Err(reason) => {
                skip(reason);
                return;
            }
        };
        let now = now_ms();
        match db.with_connection(|conn| {
            store::lock_all(conn, &locks, &self.holder, task, now, now + LOCK_MS)
        }) {
            Ok(true) => {}
            // Another writer holds the project's or the workspace's
            // memories: a later round tries again.
            Ok(false) => {
                close(leases).await;
                return;
            }
            Err(error) => {
                tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    %project,
                    %task,
                    %error,
                    "ck-mc: dreamer: locking a project for the task failed"
                );
                close(leases).await;
                return;
            }
        }
        // Another process may have completed the task between this round's
        // check and the lock.
        let done = db
            .with_connection(|conn| store::once_record(conn, &owner, task))
            .map(|record| record.done_for.as_deref() == Some(workspace));
        if !matches!(done, Ok(false)) {
            release(db);
            close(leases).await;
            return;
        }
        // Starting it took time: the project may have lost its pack meanwhile.
        if let Some(reason) = self.carrier_refused(&owner, project) {
            skip(reason);
            release(db);
            close(leases).await;
            return;
        }
        let due = store::Due {
            owner: owner.clone(),
            task: task.to_owned(),
            schedule: String::new(),
            next_due_at: now,
            failures: 0,
            watermark: None,
        };
        let (run, end) = match begin_run(db, &due, kind, &seen.profile, None) {
            Ok(run_id) => {
                tracing::info!(
                    target: "mc_module::dreamer::engine",
                    %run_id,
                    %task,
                    %project,
                    %workspace,
                    "ck-mc: dreamer: a project task run started in a workspace"
                );
                let progress = RootProgress::default();
                let work = self.run_task(
                    db,
                    client,
                    settings,
                    &due,
                    project,
                    kind,
                    declaration,
                    &seen.root,
                    &seen.profile,
                    run_id,
                    Some(&*members),
                    &locks,
                    None,
                    &leases,
                    &progress,
                );
                let end = ended(&due, work).await;
                log_run_skip(run_id, &due, &end);
                (Some(run_id), end)
            }
            Err(error) => (
                None,
                RunEnd {
                    outcome: "failed".into(),
                    error: Some(error),
                    ..RunEnd::default()
                },
            ),
        };
        close(leases).await;
        if end.applied > 0 {
            db.changed(mc_db::context_db::Change::Memories {
                level: "workspace".into(),
                owner: workspace.to_owned(),
            });
        }
        let ended = now_ms();
        if let Err(error) = db.with_connection(|conn| match run {
            Some(run) => store::finish_once(conn, &owner, task, workspace, run, &end, ended),
            None => store::settle_once(conn, &owner, task, workspace, None, &end, ended),
        }) {
            tracing::warn!(
                target: "mc_module::dreamer::engine",
                %task,
                %project,
                %error,
                "ck-mc: dreamer: recording a task for the project failed"
            );
        }
        if kind == super::tasks::lift_workspace::KIND && end.applied > 0 {
            self.curate_after_lift(db, settings, seen, workspace, ended);
        }
        release(db);
        tell(db, &owner);
    }

    /// Make each task of `workspace`'s shared memories that `seen`'s profile
    /// declares due [`CURATE_AFTER_LIFT`] after a lift into the workspace
    /// that moved memories ended at `ended`, and give the workspace the
    /// task's schedule if it has none yet.
    ///
    /// This lives where the lift's run is settled because only the lift's
    /// end knows that it moved memories and when it ended; the curate's own
    /// schedule knows neither. A lift is what fills a workspace with copies
    /// of one rule written separately in many projects, so the curate
    /// follows it instead of waiting for its weekly slot. Every project of
    /// the workspace runs its own lift, usually a few rounds apart, and each
    /// that moves memories pushes the curate to half an hour after itself:
    /// one curate run then follows the last of them, rather than one per
    /// lift, and none races a lift for the workspace's lock. A lift that
    /// moves nothing leaves the curate on its schedule.
    fn curate_after_lift(
        &self,
        db: &ContextDb,
        settings: &Settings,
        seen: &Project,
        workspace: &str,
        ended: i64,
    ) {
        let owner = OwnerKey::workspace(workspace);
        for declaration in self.declarations(&seen.profile) {
            if !self.is_workspace(declaration) {
                continue;
            }
            let kind = declaration["kind"].as_str().unwrap_or_default();
            let task = declaration["id"].as_str().unwrap_or(kind);
            if let Err(error) = db.with_connection(|conn| {
                store::ensure_schedule(conn, &owner, task, &schedule(settings, kind), ended)?;
                store::due_at(conn, &owner, task, ended + CURATE_AFTER_LIFT)
            }) {
                tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    %task,
                    %workspace,
                    %error,
                    "ck-mc: dreamer: bringing a workspace task forward failed"
                );
            }
        }
    }

    /// Run one due task to its end and settle its schedule. `carrier` is the
    /// project the run runs with: the owner itself for a project's task, the
    /// project that carries the person's or a workspace's task otherwise.
    #[allow(clippy::too_many_arguments)]
    async fn run_due<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &C,
        settings: &Settings,
        mut due: store::Due,
        carrier: &str,
        root: &str,
        profile: &Profile,
        start: DueStart,
    ) {
        let (retry, approved_restart) = match start {
            DueStart::Scheduled => (None, None),
            DueStart::RouteRetry(retry) => (Some(retry), None),
            DueStart::RunAll { restart } => (None, Some(restart)),
        };
        let early_manual = approved_restart.flatten().is_some() && now_ms() < due.next_due_at;
        // The slot is settled once: if it was settled since this run was
        // queued (skipped by a later round, or by another process), that
        // result stands.
        let settle = |settled: Settled, checkout_kind: Option<&str>| {
            if retry.is_some() {
                return;
            }
            match db
                .with_connection(|conn| store::settle_slot(conn, &due, &settled, None, now_ms()))
            {
                Ok(true) => {
                    self.clear_routing_refusals(&due);
                    if let Settled::Skipped { reason } = &settled {
                        if let Some(kind) = checkout_kind {
                            tracing::info!(
                                target: "mc_module::dreamer::engine",
                                project = %carrier,
                                task = %kind,
                                reason = %reason.technical,
                                "ck-mc: dreamer: skipped checkout work for a project"
                            );
                        } else {
                            log_slot_skip(&due, reason);
                        }
                    }
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    target: "mc_module::dreamer::engine",
                    task = %due.task,
                    owner_id = %due.owner.owner_id,
                    %error,
                    "ck-mc: dreamer: settling a task for its owner failed"
                ),
            }
            tell(db, &due.owner);
        };
        let skip = |reason| settle(Settled::Skipped { reason }, None);
        if let Some(reason) = self.carrier_refused(&due.owner, carrier) {
            skip(reason);
            return;
        }
        let Some(declaration) = self
            .declarations(profile)
            .into_iter()
            .find(|declaration| declaration["id"].as_str() == Some(due.task.as_str()))
            .cloned()
        else {
            skip(SkipReason::new(
                SkipKind::TaskNotDeclared,
                format!("the project's profile no longer declares {}", due.task),
            ));
            return;
        };
        if retry.is_some() && (!settings.runs_for(carrier) || self.is_once(&declaration)) {
            return;
        }
        let kind = declaration["kind"].as_str().unwrap_or_default().to_owned();
        if !self.can_read_chat_sources(&kind) {
            return;
        }
        if kind == keeper::KIND && !self.keeper_listed(carrier, settings) {
            skip(SkipReason::new(
                SkipKind::Disabled,
                "the keeper is not enabled for this project",
            ));
            return;
        }
        let roots = match self.task_roots(carrier, &kind, root) {
            Ok(roots) => roots,
            Err(reason) => {
                settle(Settled::Skipped { reason }, Some(&kind));
                return;
            }
        };
        // Check a single-folder task before recording a run. Docs record a
        // separate outcome for each folder, including those they can't read.
        let reader = match if client.own_app_harness().is_some() {
            // Text tasks need no list of available tools. Tasks that need them are held
            // by the app runner before it can select or send a question.
            Ok(None)
        } else {
            roots.reader(client, &kind, &declaration).await
        } {
            Ok(reader) => reader,
            Err(missing) => {
                skip(missing);
                return;
            }
        };
        let members = match self.members_for(client, &due.owner, &kind).await {
            Ok(members) => members,
            Err(settled) => {
                settle(settled, None);
                return;
            }
        };
        // A computer that doesn't hold the owner's role skips the slot, as
        // for any other skip; the next slot asks again.
        let leases = match self.take_leases(std::slice::from_ref(&due.owner)).await {
            Ok(leases) => leases,
            Err(reason) => {
                skip(reason);
                return;
            }
        };
        let locked = db.with_connection(|conn| {
            store::lock(
                conn,
                &due.owner,
                &self.holder,
                &due.task,
                now_ms(),
                now_ms() + LOCK_MS,
            )
        });
        match locked {
            Ok(true) => {}
            // Nothing but the lock stands in the way, and it ends by itself.
            // The slot stays due, so a later round runs the task: moving it
            // to its next slot would cost a weekly task a week, and every
            // other task of the owner that comes due meanwhile its turn. A
            // writer that is doing this very slot settles it when it ends.
            Ok(false) => {
                close(leases).await;
                return;
            }
            Err(error) => {
                close(leases).await;
                settle(
                    Settled::Failed {
                        error: format!("locking the project failed: {error}"),
                    },
                    None,
                );
                return;
            }
        }
        // A previous holder can settle this slot between tick's read and
        // this lock. Settlement precedes unlocking the owner's store row.
        let same_slot = db.with_connection(|conn| store::same_slot(conn, &due));
        if let Err(error) = &same_slot {
            tracing::warn!(target: "mc_module::dreamer::engine", %error, "ck-mc: dreamer: rechecking a due slot failed");
        }
        if !matches!(same_slot, Ok(true)) {
            self.unlock_owner(db, &due.owner);
            close(leases).await;
            return;
        }
        if !self.project_only
            && due.owner.level == "project"
            && !matches!(
                db.with_connection(|conn| {
                    let tx =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    let run = restart::reconcile_own_app(&tx, &due, now_ms())?;
                    tx.commit()?;
                    Ok::<_, rusqlite::Error>(run)
                }),
                Ok(true)
            )
        {
            self.unlock_owner(db, &due.owner);
            close(leases).await;
            return;
        }
        // Starting it took time (a reader, the workspace's projects, the
        // roles, the lock): the project may have lost its pack meanwhile.
        if let Some(reason) = self.carrier_refused(&due.owner, carrier) {
            skip(reason);
            self.unlock_owner(db, &due.owner);
            close(leases).await;
            return;
        }
        let run = if let Some(retry) = retry {
            // A pack or its carrier can change while admission awaits leases.
            // Unlike a now-due cron slot, an early retry can leave its timer alone.
            let current = self.carrier_for(&due).is_some_and(|(id, seen)| {
                id == carrier
                    && seen.root == root
                    && seen.profile.digest == profile.digest
                    && seen.settings.runs_for(carrier)
                    && schedule(&seen.settings, &kind) == due.schedule
            }) && (kind != keeper::KIND || self.keeper_listed(carrier, settings));
            let admitted = if current {
                self.begin_route_retry(db, &mut due, &retry, &kind, profile)
            } else {
                Ok(None)
            };
            match admitted {
                Ok(Some(run)) => Ok(run),
                result => {
                    if let Err(error) = result {
                        tracing::warn!(target: "mc_module::dreamer::engine", %error, "ck-mc: dreamer: preparing route retries failed");
                    }
                    self.unlock_owner(db, &due.owner);
                    close(leases).await;
                    return;
                }
            }
        } else if self.project_only {
            match db.with_connection(|conn| {
                restart::start_own_app(
                    conn,
                    &due,
                    &kind,
                    &profile.name,
                    now_ms(),
                    (&self.holder, self.pid),
                )
            }) {
                Ok(Some(id)) => {
                    tell(db, &due.owner);
                    db.with_connection(|conn| mc_db::closed_chats::mark_run(conn, id))
                        .map(|_| id)
                        .map_err(|error| error.to_string())
                }
                Ok(None) => {
                    self.unlock_owner(db, &due.owner);
                    close(leases).await;
                    return;
                }
                Err(error) => Err(format!("recording the run failed: {error}")),
            }
        } else if let Some(approved_restart) = approved_restart {
            match run_all::begin_approved_run(
                db,
                &due,
                &kind,
                &profile.name,
                (&self.holder, self.pid),
                approved_restart,
            ) {
                Ok(Some(run_id)) => Ok(run_id),
                Ok(None) => {
                    self.unlock_owner(db, &due.owner);
                    close(leases).await;
                    return;
                }
                Err(error) => Err(format!("recording the run failed: {error}")),
            }
        } else {
            begin_run(db, &due, &kind, profile, Some((&self.holder, self.pid)))
        };
        let (run, end) = match run {
            Ok(run_id) => {
                let work = self.run_for_roots(
                    db,
                    client,
                    settings,
                    &due,
                    carrier,
                    &kind,
                    &declaration,
                    &roots,
                    profile,
                    run_id,
                    members.as_deref(),
                    std::slice::from_ref(&due.owner),
                    reader.as_ref(),
                    &leases,
                );
                (Some(run_id), ended(&due, work).await)
            }
            Err(error) => (
                None,
                RunEnd {
                    outcome: "failed".into(),
                    error: Some(error),
                    ..RunEnd::default()
                },
            ),
        };
        close(leases).await;
        if let Some(chat) = client.own_app_deleted_chat() {
            self.record_app_deletion(db, chat);
        }
        let next_due = self.finish_due(db, &due, run, &end, early_manual).await;
        if end.pre_admission_route_wait
            && end.outcome == "waiting"
            && end.error.as_deref() == Some(run::NO_AVAILABLE_MODEL)
        {
            if let (Some(run), Some(next_due)) = (run, next_due) {
                self.route_retries
                    .lock()
                    .expect("dreamer route waits")
                    .settled(&due, run, next_due, now_ms());
            }
        }
    }

    /// The workspace and its projects a run of `kind` for `owner` is given
    /// ([`TaskContext::workspace`]). A run of a workspace's shared memories
    /// is given its workspace, and starts only when Entorhinal lists two or
    /// more projects in it; otherwise `Err` says how its schedule is left. A
    /// project's run of a task that also reads the project's workspace is
    /// given that workspace when it holds two or more projects, and runs
    /// without it otherwise. Every other run is given none.
    async fn members_for<C: RunnerClient>(
        &self,
        client: &C,
        owner: &OwnerKey,
        kind: &str,
    ) -> Result<Option<Arc<WorkspaceMembers>>, Settled> {
        match owner.level.as_str() {
            "workspace" => {
                match crate::workspace_members::workspace_members(client, &owner.owner_id).await {
                    Lookup::Members(members) if members.members.len() >= 2 => Ok(Some(members)),
                    Lookup::Members(_) | Lookup::Unknown => Err(Settled::Skipped {
                        reason: SkipReason::new(
                            SkipKind::WorkspaceTooSmall,
                            format!(
                                "Entorhinal lists fewer than two projects in workspace {}",
                                owner.owner_id
                            ),
                        ),
                    }),
                    Lookup::NotAnswering => Err(Settled::Waiting {
                        until: now_ms() + ENTORHINAL_RETRY,
                        reason: format!(
                            "Entorhinal did not answer for the projects of workspace {}",
                            owner.owner_id
                        ),
                    }),
                }
            }
            "project" if self.task(kind).is_some_and(|task| task.sees_workspace()) => {
                let workspace = self
                    .workspaces
                    .lock()
                    .expect("dreamer workspaces")
                    .get(&owner.owner_id)
                    .cloned();
                let Some(workspace) = workspace else {
                    return Ok(None);
                };
                Ok(
                    match crate::workspace_members::workspace_members(client, &workspace).await {
                        Lookup::Members(members) if members.members.len() >= 2 => Some(members),
                        Lookup::Members(_) | Lookup::Unknown | Lookup::NotAnswering => None,
                    },
                )
            }
            _ => Ok(None),
        }
    }

    fn routing_refusal_limit_reached(&self, due: &store::Due) -> bool {
        if due.schedule.is_empty() {
            return false;
        }
        let mut refusals = self
            .routing_refusals
            .lock()
            .expect("dreamer routing refusals");
        let count = refusals
            .entry((due.owner.clone(), due.task.clone()))
            .or_default();
        *count = count.saturating_add(1);
        *count >= NIGHTLY_ROUTING_REFUSAL_LIMIT
    }

    fn clear_routing_refusals(&self, due: &store::Due) {
        if !due.schedule.is_empty() {
            self.routing_refusals
                .lock()
                .expect("dreamer routing refusals")
                .remove(&(due.owner.clone(), due.task.clone()));
        }
    }

    /// Record the run and its schedule together, then release the owner's lock.
    /// Until that is recorded the run counts as running and its slot as due, so
    /// the next round would pay for the same work again. A store that another
    /// writer holds is therefore asked again for a while.
    async fn finish_due(
        &self,
        db: &ContextDb,
        due: &store::Due,
        run: Option<i64>,
        end: &RunEnd,
        early_manual: bool,
    ) -> Option<i64> {
        self.route_retries
            .lock()
            .expect("dreamer route waits")
            .forget(due);
        if end.outcome != "waiting" || end.error.as_deref() != Some(ROUTING_NOT_READY) {
            self.clear_routing_refusals(due);
        }
        let settled = match end.outcome.as_str() {
            // These runs stopped with batches left. The slot stays due if
            // the role was lost, so the next holder can take it up.
            "failed" | "lock_lost" | "lease_lost" => Settled::Failed {
                error: end.error.clone().unwrap_or_default(),
            },
            "skipped" => Settled::Skipped {
                reason: end.skip_reason.clone().expect("a skipped run has a reason"),
            },
            "waiting" => {
                let reason = end.error.clone().unwrap_or_default();
                let last = end.batches.last();
                if let Some(until) = last.and_then(|batch| batch["own_app_wait_until"].as_i64()) {
                    Settled::OwnAppWait { until, reason }
                } else if last.is_some_and(|batch| batch["own_app_setup"].is_string()) {
                    Settled::OwnAppHold { reason }
                } else {
                    Settled::Waiting {
                        until: end
                            .batches
                            .iter()
                            .rev()
                            .find_map(|batch| batch["wait_until"].as_i64())
                            .unwrap_or_else(|| now_ms() + 5 * 60_000),
                        reason,
                    }
                }
            }
            "pack_changed" => Settled::Waiting {
                until: now_ms(),
                reason: "pack changed".into(),
            },
            "applied" => Settled::Ran { status: "applied" },
            "budget_stopped" => Settled::Ran {
                status: "budget_stopped",
            },
            "cancelled" => Settled::Ran {
                status: "cancelled",
            },
            // Another computer asked for the role and runs the task from
            // here: nothing failed.
            "handed_back" => Settled::Ran {
                status: "handed_back",
            },
            _ => Settled::Ran {
                status: "nothing_to_do",
            },
        };
        // A slot is settled once: a run that ends after its slot was settled
        // otherwise (skipped by a later round because its project lost its
        // pack meanwhile, or settled by another process) leaves that result
        // as it is.
        let mut pauses = SETTLE_PAUSES.iter();
        let next_due = loop {
            let now = now_ms();
            let settling = db.with_connection(|conn| match run {
                Some(run) if early_manual => {
                    store::finish_early_slot(conn, due, run, end, &settled, now, &self.holder)
                }
                Some(run) => store::finish_slot(conn, due, run, end, &settled, now, &self.holder),
                None => store::settle_slot(conn, due, &settled, None, now).map(|_| None),
            });
            match settling {
                Ok(next_due) => break next_due,
                Err(error) => {
                    let pause = pauses.next();
                    tracing::warn!(
                        target: "mc_module::dreamer::engine",
                        task = %due.task,
                        owner_id = %due.owner.owner_id,
                        %error,
                        tried_again = pause.is_some(),
                        "ck-mc: dreamer: settling a task for its owner failed"
                    );
                    let Some(pause) = pause else {
                        break None;
                    };
                    tokio::time::sleep(*pause).await;
                }
            }
        };
        if let Some(batch) = end
            .batches
            .last()
            .filter(|batch| batch["code"] == "app_closed")
        {
            if let Some(harness) = batch["own_app_setup"].as_str() {
                self.closed_apps_waiting
                    .lock()
                    .expect("closed app waits")
                    .insert(harness.to_owned());
            }
        }
        // After the settling, because what kept the store busy then would have
        // stopped this as well.
        if !self.project_only && (end.panicked || end.outcome == "failed") {
            self.free_keeper(db, &due.owner);
        }
        self.unlock_owner(db, &due.owner);
        tell(db, &due.owner);
        next_due
    }

    fn unlock_owner(&self, db: &ContextDb, owner: &OwnerKey) {
        if let Err(error) = db.with_connection(|conn| store::unlock(conn, owner, &self.holder)) {
            tracing::warn!(
                target: "mc_module::dreamer::engine",
                owner_id = %owner.owner_id,
                %error,
                "ck-mc: dreamer: releasing the owner's lock failed"
            );
        }
    }

    /// Why the person can't start `kind` for `project` now, or the profile's
    /// task id it would run with the project's schedule row. Recovery must
    /// succeed before the preview or the run reads the schedule.
    pub fn run_now_check(
        &self,
        db: &ContextDb,
        project: &str,
        kind: &str,
        now: i64,
    ) -> Result<RunNowSlot, RunNowRefused> {
        if !self.project_only && !self.start(db, now) {
            return Err(RunNowRefused::Recovering);
        }
        if !self.can_read_chat_sources(kind) {
            return Err(RunNowRefused::Evidence(
                "The chats this task can read could not be verified.".into(),
            ));
        }
        // The admission a scheduled run takes: a project whose memory pack
        // was refused runs no nightly task. Such a project is also forgotten
        // as seen, and the person is told the same.
        if self
            .carrier_refused(&OwnerKey::project(project), project)
            .is_some()
        {
            return Err(RunNowRefused::NotSeen);
        }
        let (root, profile, settings) = self
            .projects
            .lock()
            .expect("dreamer projects")
            .get(project)
            .map(|seen| {
                (
                    seen.root.clone(),
                    Arc::clone(&seen.profile),
                    seen.settings.clone(),
                )
            })
            .ok_or(RunNowRefused::NotSeen)?;
        if kind == keeper::KIND && !self.keeper_listed(project, &settings) {
            return Err(RunNowRefused::Disabled);
        }
        let declaration = profile.body["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|task| task["kind"].as_str() == Some(kind))
            .ok_or(RunNowRefused::NotDeclared)?;
        if self.project_only && !self.declarations(&profile).contains(&declaration) {
            return Err(RunNowRefused::NotDeclared);
        }
        if !declaration["enabled"].as_bool().unwrap_or(true) {
            return Err(RunNowRefused::Disabled);
        }
        let task = declaration["id"].as_str().unwrap_or(kind);
        let owner = OwnerKey::project(project);
        let slot = db
            .with_connection(|conn| {
                let due = match store::schedule_of(conn, &owner, task)? {
                    Some(due) if !due.schedule.trim().is_empty() => due,
                    _ if self.project_only && !personal::has_schedules(conn, &owner)? => {
                        let seed = self
                            .personal_seed(&profile, &settings)
                            .expect("personal project");
                        let Some((_, schedule)) = seed
                            .definitions
                            .iter()
                            .find(|(id, schedule)| id == task && !schedule.trim().is_empty())
                        else {
                            return Ok(None);
                        };
                        let due = store::Due {
                            owner: owner.clone(),
                            task: task.to_owned(),
                            schedule: schedule.clone(),
                            next_due_at: super::cron::next_due(schedule, now).unwrap_or_default(),
                            failures: 0,
                            watermark: None,
                        };
                        return Ok(Some(RunNowSlot {
                            due,
                            retry: None,
                            seed: Some(seed),
                        }));
                    }
                    _ => return Ok::<_, rusqlite::Error>(None),
                };
                let retry = if self.project_only {
                    None
                } else {
                    restart::pending_retry(conn, &due, kind)?
                };
                Ok(Some(RunNowSlot {
                    due,
                    retry,
                    seed: None,
                }))
            })
            .map_err(|error| RunNowRefused::Store(error.to_string()))?
            .ok_or(RunNowRefused::NotScheduled)?;
        if !self.project_only {
            self.task_roots(project, kind, &root)
                .and_then(|roots| roots.check_evidence(declaration))
                .map_err(|why| RunNowRefused::Evidence(why.technical))?;
        }
        let held = db
            .with_connection(|conn| store::lock_holder(conn, &owner, now))
            .map_err(|error| RunNowRefused::Store(error.to_string()))?;
        if held.is_some()
            || self
                .running
                .lock()
                .expect("dreamer runs")
                .contains_key(&owner)
        {
            return Err(RunNowRefused::Locked);
        }
        Ok(slot)
    }

    /// Start `kind` for `project` now, for the person. It runs as a
    /// scheduled run does, takes the project's lock first, and settles the
    /// task's schedule when it ends, so it counts as the task's run. Returns
    /// the profile's task id and the run's id once the run is recorded; the
    /// rest of the run continues in the background.
    pub fn run_now<C: RunnerClient + Router + Send + Sync + 'static>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &Arc<C>,
        settings: &Settings,
        project: &str,
        kind: &str,
        approved: Option<&RunNowSlot>,
    ) -> Result<(String, i64), RunNowRefused> {
        let now = now_ms();
        if self.project_only && !self.start(db, now) {
            return Err(RunNowRefused::Recovering);
        }
        let RunNowSlot {
            mut due,
            retry,
            seed,
        } = self.run_now_check(db, project, kind, now)?;
        if approved.is_some_and(|approved| approved.retry != retry || approved.seed != seed) {
            return Err(RunNowRefused::SlotChanged);
        }
        let (root, profile) = self
            .projects
            .lock()
            .expect("dreamer projects")
            .get(project)
            .map(|seen| (seen.root.clone(), Arc::clone(&seen.profile)))
            .ok_or(RunNowRefused::NotSeen)?;
        let declaration = self
            .declarations(&profile)
            .into_iter()
            .find(|declaration| declaration["id"].as_str() == Some(due.task.as_str()))
            .cloned()
            .ok_or(RunNowRefused::NotDeclared)?;
        let roots = self
            .task_roots(project, kind, &root)
            .map_err(|why| RunNowRefused::Evidence(why.technical))?;
        if !self.claim(std::slice::from_ref(&due.owner), &due.task) {
            return Err(RunNowRefused::Locked);
        }
        let claimed = due.owner.clone();
        let release = |engine: &Self| engine.release(std::slice::from_ref(&claimed));
        match db.with_connection(|conn| {
            store::lock(
                conn,
                &due.owner,
                &self.holder,
                &due.task,
                now,
                now + LOCK_MS,
            )
        }) {
            Ok(true) => {}
            Ok(false) => {
                release(self);
                return Err(RunNowRefused::Locked);
            }
            Err(error) => {
                release(self);
                return Err(RunNowRefused::Store(error.to_string()));
            }
        }
        // Checked again once the lock is held, as a scheduled run does before
        // it records its start.
        if self.carrier_refused(&due.owner, project).is_some() {
            let _ = db.with_connection(|conn| store::unlock(conn, &due.owner, &self.holder));
            release(self);
            return Err(RunNowRefused::NotSeen);
        }
        if let Some(seed) = seed {
            let seeded = db.with_connection(|conn| {
                let tx = rusqlite::Transaction::new_unchecked(
                    conn,
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                if personal::has_schedules(&tx, &due.owner)? {
                    return Ok(None);
                }
                Self::seed_definitions(&tx, &due.owner, &seed.definitions, now)?;
                let slot = store::schedule_of(&tx, &due.owner, &due.task)?;
                tx.commit()?;
                Ok::<_, rusqlite::Error>(slot)
            });
            match seeded {
                Ok(Some(slot)) => due = slot,
                failed => {
                    self.unlock_owner(db, &due.owner);
                    release(self);
                    return Err(match failed {
                        Err(error) => RunNowRefused::Store(error.to_string()),
                        _ => RunNowRefused::SlotChanged,
                    });
                }
            }
        }
        let run = db.with_connection(|conn| {
            let run_id = if self.project_only {
                restart::start_own_app(
                    conn,
                    &due,
                    kind,
                    &profile.name,
                    now_ms(),
                    (&self.holder, self.pid),
                )?
            } else {
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let may_run = restart::reconcile_own_app(&tx, &due, now_ms())?;
                tx.commit()?;
                if !may_run {
                    return Ok(None);
                }
                restart::start_manual(
                    conn,
                    &due,
                    kind,
                    &profile.name,
                    now_ms(),
                    (&self.holder, self.pid),
                    retry,
                )?
            };
            // As for a scheduled run: before the run reads anything, which
            // chats a retire had already closed, so its write gate can tell
            // one closed while it ran.
            if let Some(run_id) = run_id {
                mc_db::closed_chats::mark_run(conn, run_id)?;
            }
            Ok::<_, rusqlite::Error>(run_id)
        });
        let run_id = match run {
            Ok(Some(run_id)) => run_id,
            other => {
                let _ = db.with_connection(|conn| store::unlock(conn, &due.owner, &self.holder));
                release(self);
                return Err(match other {
                    Err(error) => {
                        tell(db, &due.owner);
                        RunNowRefused::Store(format!("recording the run failed: {error}"))
                    }
                    _ => RunNowRefused::SlotChanged,
                });
            }
        };
        tell(db, &due.owner);
        tracing::info!(
            target: "mc_module::dreamer::engine",
            %run_id,
            task = %due.task,
            %project,
            "ck-mc: dreamer: a person started a project task run"
        );
        let task = due.task.clone();
        let engine = Arc::clone(self);
        let (db, client, settings, kind) = (
            Arc::clone(db),
            Arc::clone(client),
            settings.clone(),
            kind.to_owned(),
        );
        self.spawn(async move {
            let end = ended(&due, async {
                // A project run of a task that also reads its workspace is given
                // the workspace as a scheduled run is; a project run never
                // refuses for want of one.
                let members = engine
                    .members_for(&*client, &due.owner, &kind)
                    .await
                    .ok()
                    .flatten();
                let reader = if client.own_app_harness().is_some() {
                    Ok(None)
                } else {
                    roots.reader(&*client, &kind, &declaration).await
                };
                match reader {
                    Ok(reader) => {
                        match engine.take_leases(std::slice::from_ref(&due.owner)).await {
                            Ok(leases) => {
                                let end = engine
                                    .run_for_roots(
                                        &db,
                                        &*client,
                                        &settings,
                                        &due,
                                        &due.owner.owner_id,
                                        &kind,
                                        &declaration,
                                        &roots,
                                        &profile,
                                        run_id,
                                        members.as_deref(),
                                        std::slice::from_ref(&due.owner),
                                        reader.as_ref(),
                                        &leases,
                                    )
                                    .await;
                                close(leases).await;
                                end
                            }
                            // The run is already recorded, so it ends as skipped,
                            // as one whose tools are missing does.
                            Err(reason) => end_skipped(run_id, &due, reason),
                        }
                    }
                    // The run is already recorded, so it ends as skipped, which
                    // settles its schedule as a scheduled run's skip does.
                    Err(missing) => end_skipped(run_id, &due, missing),
                }
            })
            .await;
            if let Some(chat) = client.own_app_deleted_chat() {
                engine.record_app_deletion(&db, chat);
            }
            engine
                .finish_due(&db, &due, Some(run_id), &end, now < due.next_due_at)
                .await;
            engine.release(std::slice::from_ref(&due.owner));
        });
        Ok((task, run_id))
    }

    /// Run one task to its end; the caller records the outcome with its schedule.
    /// `carrier` is the project the run runs with ([`Self::carrier_refused`]),
    /// checked before planning, before each batch, and by the write gate at
    /// each write ([`Self::commit`]).
    /// `workspace` is what the run is given of its workspace
    /// ([`TaskContext::workspace`]), and `locks` the owners whose locks the
    /// run holds, all of which it renews before each batch and checks before
    /// each write. `reader` is the tool provider a task that reads code
    /// reads with ([`reader_for`]). `leases` are the run's role leases,
    /// checked and journaled before each batch ([`Self::fence`]).
    #[allow(clippy::too_many_arguments)]
    async fn run_task<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &Arc<ContextDb>,
        client: &C,
        settings: &Settings,
        due: &store::Due,
        carrier: &str,
        kind: &str,
        declaration: &Value,
        root: &str,
        profile: &Profile,
        run_id: i64,
        workspace: Option<&WorkspaceMembers>,
        locks: &[OwnerKey],
        reader: Option<&crate::dreamer::plan::Reader>,
        leases: &[Lease],
        progress: &RootProgress,
    ) -> RunEnd {
        if let Some(hold) = own_app_tools_hold(client, kind) {
            return hold;
        }
        if kind == keeper::KIND {
            return self
                .run_keeper(keeper::Run {
                    db,
                    client,
                    settings,
                    due,
                    project: carrier,
                    root,
                    profile,
                    run_id,
                    workspace,
                    locks,
                    leases,
                })
                .await;
        }
        let mut end = RunEnd::default();
        let (task, demand) = match (self.task(kind), demand(kind)) {
            (Some(task), Some(demand)) => (task, demand),
            _ => {
                end.outcome = "failed".into();
                end.error = Some(format!("no task kind {kind}"));
                return end;
            }
        };
        let owner = match due.owner.level.as_str() {
            "global" => Owner::Global,
            "workspace" => Owner::Workspace {
                id: due.owner.owner_id.clone(),
            },
            _ => Owner::Project {
                id: due.owner.owner_id.clone(),
                root: root.to_owned(),
            },
        };
        // A later round may have learned, while the run was being started,
        // that the project it runs with lost its pack: it plans nothing. The
        // gate checks again at every write ([`Self::commit`]).
        if let Some(reason) = self.carrier_refused(&due.owner, carrier) {
            end.skip(reason);
            return end;
        }
        let embedding = self.run_embedding(&owner);
        // Asked once per run, and not again within it whatever core answers:
        // a run without the guidance still curates.
        let guidance = if task.reads_guidance() {
            match super::guidance::for_run(client, workspace).await {
                Ok(guidance) => Some(guidance),
                Err(reason) => {
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        %run_id,
                        task = %due.task,
                        owner_id = %due.owner.owner_id,
                        %reason,
                        "ck-mc: dreamer: the run showed no workspace guidance"
                    );
                    None
                }
            }
        } else {
            None
        };
        let branches = settings
            .branches
            .get(&due.owner.owner_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let context = TaskContext {
            db: ReadStore::new(db),
            owner: &owner,
            profile,
            declaration,
            workspace,
            guidance: guidance.as_deref(),
            branches,
        };
        let mural_off = kind == tasks::compress_cues::KIND
            && !self
                .mural_enabled
                .as_ref()
                .is_some_and(|enabled| enabled(root, &due.owner.owner_id));
        let visibility_generation = crate::memory_profile::visibility::generation();
        let deletion_fence = match nightly_deletion_fence(db, &due.owner) {
            Ok(fence) => fence,
            Err(error) => {
                end.outcome = "failed".into();
                end.error = Some(format!("reading nightly deletion generations: {error}"));
                return end;
            }
        };
        let planned = if mural_off {
            end.error = Some("mural is not enabled".into());
            Ok(RunPlan::default())
        } else {
            task.plan_run(&context, embedding.as_ref()).await
        };
        let batches = match planned {
            Ok(RunPlan {
                mut batches,
                write,
                after_write,
            }) => {
                // What planning found is written through the gate before any
                // batch is sent; the batches a task plans from what that
                // write stored follow it.
                let written = match write {
                    Some(write) => match self
                        .write_planned(
                            db,
                            &due.owner,
                            carrier,
                            locks,
                            run_id,
                            leases,
                            write,
                            task.planning_write_failure_class(),
                            &deletion_fence,
                        )
                        .await
                    {
                        Ok(recorded) => {
                            tracing::info!(
                                target: "mc_module::dreamer::engine",
                                %run_id,
                                recorded_count = %recorded,
                                "ck-mc: dreamer: recorded changes that needed no model"
                            );
                            if let Some(after_write) = after_write {
                                after_write(db);
                            }
                            Ok(())
                        }
                        Err(stopped) => Err(stopped),
                    },
                    None => Ok(()),
                };
                written.and_then(|()| {
                    if !mural_off {
                        batches.extend(task.plan_after_write(&context).map_err(evidence_stop)?);
                    }
                    Ok(batches)
                })
            }
            Err(reason) => Err(evidence_stop(reason)),
        };
        match batches {
            Ok(batches) if batches.is_empty() => {
                end.outcome = "nothing_to_do".into();
                if end.error.is_none() {
                    match task.without_batch(&owner) {
                        Some(WithoutBatch::NoWork(reason)) => end.error = Some(reason),
                        Some(WithoutBatch::Skipped(reason)) => end.skip(reason),
                        None => (),
                    }
                }
            }
            Ok(batches) => {
                self.send_batches(
                    db,
                    client,
                    settings,
                    due,
                    carrier,
                    locks,
                    demand,
                    run_id,
                    root,
                    reader,
                    (&profile.digest, visibility_generation),
                    batches,
                    leases,
                    progress,
                    &deletion_fence,
                    &mut end,
                )
                .await
            }
            Err(PlanningStop::Skipped(reason)) => end.skip(reason),
            Err(PlanningStop::Other(outcome, failure_class, reason)) => {
                end.outcome = outcome.into();
                end.failure_class = failure_class.map(str::to_owned);
                end.error = Some(reason);
            }
        }
        // A run that did nothing says why; those texts are this program's own.
        // A failure's text can hold more and is logged where it happens.
        let nothing_done = match end.outcome.as_str() {
            "nothing_to_do" | "skipped" => end.recorded_error().unwrap_or_else(|| {
                if end.batches.is_empty() {
                    "".into()
                } else {
                    "the answers held nothing to save".into()
                }
            }),
            // The code before the colon; the rest can be another program's text.
            "waiting" => end
                .error
                .as_deref()
                .and_then(|reason| reason.split(':').next())
                .unwrap_or_default()
                .into(),
            _ => Default::default(),
        };
        tracing::info!(
            target: "mc_module::dreamer::engine",
            %run_id,
            task = %due.task,
            owner_id = %due.owner.owner_id,
            outcome = %end.outcome,
            applied_count = %end.applied,
            proposed_count = %end.proposed,
            batch_count = %end.batches.len(),
            tokens = %end.input_tokens + end.output_tokens,
            reason = %nothing_done,
            "ck-mc: dreamer: a task run ended"
        );
        end
    }

    fn batch_authority(
        self: &Arc<Self>,
        due: &store::Due,
        carrier: &str,
        digest: &str,
        generation: u64,
    ) -> crate::client::DispatchCheck {
        let engine = self.clone();
        let scheduled = due.clone();
        let carrier_id = carrier.to_owned();
        let digest = digest.to_owned();
        Arc::new(move || {
            engine
                .carrier_refused(&scheduled.owner, &carrier_id)
                .is_none()
                && engine
                    .carrier_for(&scheduled)
                    .is_some_and(|(project, current)| {
                        project == carrier_id
                            && current.profile.digest == digest
                            && crate::memory_profile::visibility::generation() == generation
                    })
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_batches<C: RunnerClient + Router>(
        self: &Arc<Self>,
        db: &ContextDb,
        client: &C,
        settings: &Settings,
        due: &store::Due,
        carrier: &str,
        locks: &[OwnerKey],
        demand: &'static crate::routing::DreamDemand,
        run_id: i64,
        root: &str,
        reader: Option<&crate::dreamer::plan::Reader>,
        authority: (&str, u64),
        mut batches: Vec<Box<dyn Batch>>,
        leases: &[Lease],
        progress: &RootProgress,
        deletion_fence: &mc_db::side_chats::Fence,
        end: &mut RunEnd,
    ) {
        // The pack that built these inputs may no longer be the one checked
        // for the project by the time routing admits a send.
        let authorize = self.batch_authority(due, carrier, authority.0, authority.1);
        let name = match db.with_connection(|conn| store::runner_name(conn, &run_id.to_string())) {
            Ok(name) => name,
            Err(error) => {
                end.outcome = "failed".into();
                end.error = Some(format!("reading the run's start: {error}"));
                return;
            }
        };
        end.outcome = "nothing_to_do".into();
        let can_defer = matches!(
            demand.kind,
            tasks::map_memories::KIND | tasks::verify::VERIFY | tasks::verify::VERIFY_BROAD
        );
        if can_defer || batches.iter().any(|batch| batch.stands_alone()) {
            match db.with_connection(|conn| store::prior_request_failures(conn, due, run_id)) {
                Ok(ids) if !ids.is_empty() => batches.sort_by_cached_key(|batch| {
                    batch.memory_ids().iter().any(|id| ids.contains(id))
                }),
                Ok(_) => (),
                Err(error) => {
                    end.outcome = "failed".into();
                    end.error = Some(format!(
                        "reading the previous run's request failures: {error}"
                    ));
                    return;
                }
            }
        }
        let budget = match db.with_connection(|conn| store::resumed_budget(conn, due, run_id)) {
            Ok(budget) => budget,
            Err(error) => {
                end.outcome = "failed".into();
                end.error = Some(format!(
                    "reading the scheduled occurrence's token spend: {error}"
                ));
                return;
            }
        };
        let (resumed_run, carried) = budget.carry.map_or((None, 0), |(prior, tokens)| {
            if budget.last_waited {
                tracing::info!(
                    target: "mc_module::dreamer::engine",
                    %run_id,
                    task = %due.task,
                    owner_id = %due.owner.owner_id,
                    %tokens,
                    "ck-mc: dreamer: a run carried over tokens from account waits"
                );
            }
            (Some(prior), tokens)
        });
        // The run's children are attributed to the task, and to the project
        // when a project owns the run; a workspace's or the person's run
        // serves no one project.
        let purpose = crate::attribution::Purpose::dream(
            demand.kind,
            (due.owner.level == "project").then_some(due.owner.owner_id.as_str()),
        );
        let mut failed_primers = 0;
        let mut first_primer_error = None;
        let mut shared_failures = 0;
        // How many batches got an answer that was used, and the first failure
        // of a batch that was put aside because it stands alone.
        let mut answered = 0_usize;
        let mut first_put_aside: Option<String> = None;
        // The batches in the order they are sent, by their place in the plan,
        // each with whether this is its second try.
        let mut order: Vec<(usize, bool)> = (0..batches.len()).map(|at| (at, false)).collect();
        let mut next = 0;
        while let Some(&(at, again)) = order.get(next) {
            if !db
                .with_connection(|conn| deletion_fence.permits(conn, false))
                .unwrap_or(false)
            {
                end.skip(input_deleted());
                return;
            }
            let index = next;
            next += 1;
            let batch = &batches[at];
            let total = order.len();
            // A later round may have learned that the project the run runs
            // with lost its pack: no further batch is sent.
            if let Some(mut reason) = self.carrier_unavailable(&due.owner, carrier) {
                reason.technical.push_str(&format!(
                    "; {} of {} batches left unsent",
                    total - index,
                    total
                ));
                end.skip(reason);
                return;
            }
            let used = carried
                .saturating_add(progress.input)
                .saturating_add(progress.output)
                .saturating_add(end.input_tokens)
                .saturating_add(end.output_tokens);
            if used >= settings.budget_tokens {
                end.outcome = "budget_stopped".into();
                end.error = Some(format!(
                    "used {} of {} tokens; {} of {} batches left unsent",
                    used,
                    settings.budget_tokens,
                    total - index,
                    total
                ));
                return;
            }
            // The locks must still be ours before a model is paid for.
            let renewed = db.with_connection(|conn| {
                store::renew_all(conn, locks, &self.holder, now_ms() + LOCK_MS)
            });
            if !matches!(renewed, Ok(true)) {
                end.outcome = "lock_lost".into();
                end.error = Some(format!(
                    "{} lock passed to another writer",
                    whose(&due.owner)
                ));
                return;
            }
            // So must the roles, with enough of their acting windows left,
            // and the generations they are held at are journaled first.
            let gens = match self.fence(db, run_id, leases).await {
                Ok(gens) => gens,
                Err((outcome, reason)) => {
                    end.outcome = outcome.into();
                    end.error = Some(format!(
                        "{reason}; {} of {} batches left unsent",
                        total - index,
                        total
                    ));
                    return;
                }
            };
            let dispatch = SendAuthority::new(authorize.clone(), leases, &gens, self.clock.clone());
            if self.project_only
                && !matches!(
                    db.with_connection(|conn| {
                        restart::before_own_app_question(conn, run_id, &self.holder)
                    }),
                    Ok(true)
                )
            {
                end.outcome = "lock_lost".into();
                end.error = Some("The app question could not be recorded before sending.".into());
                return;
            }
            let job = TaskRun {
                demand,
                run_id: &format!("{name}.{}", progress.batches + index),
                project_root: batch.folder().unwrap_or(root),
                reader,
                remaining_tokens: settings.budget_tokens - used,
                attribution: Some(crate::attribution::Attribution {
                    db,
                    purpose: &purpose,
                    deletion_fence: Some(deletion_fence),
                }),
            };
            // A panic is a failure of this batch's own, like a request the
            // provider refused: the others are sent all the same, and the
            // run's record keeps what they did and cost.
            let result = crate::job_panic::caught(
                BATCH_JOB,
                &due.owner.owner_id,
                run::run_guarded(
                    client,
                    &job,
                    batch.as_ref(),
                    crate::summary::run::SendFence::new(dispatch.check.clone()),
                    (db, due.spend_work()),
                ),
            )
            .await
            .unwrap_or_else(|| {
                Err(TaskError::Failed {
                    error: BATCH_PANICKED.into(),
                    usage: None,
                    unusable_reply: false,
                    request_specific: true,
                })
            });
            let usage = run::task_usage(&result);
            let (input, output) = run::usage_tokens(usage);
            if budget.journaled
                && (input != 0 || output != 0)
                && db
                    .with_connection(|conn| {
                        restart::checkpoint(
                            conn,
                            run_id,
                            &self.holder,
                            progress
                                .input
                                .saturating_add(end.input_tokens)
                                .saturating_add(input),
                            progress
                                .output
                                .saturating_add(end.output_tokens)
                                .saturating_add(output),
                            now_ms(),
                        )
                    })
                    .is_err()
            {
                tracing::warn!(target: "mc_module::dreamer::engine", "ck-mc: dreamer: checkpointing a batch's token spend failed");
            }
            // Nor is an answer written once that is learned while the batch
            // ran; what it cost is still counted.
            let refused = |end: &mut RunEnd, mut reason: SkipReason| {
                reason.technical.push_str(&format!(
                    "; the batch's answer was discarded; {} of {} batches left unsent",
                    total - index - 1,
                    total
                ));
                end.skip(reason);
            };
            if let Some(reason) = dispatch.lease_loss() {
                let (input, output) = record_usage(end, usage);
                end.batches.push(json!({
                    "input_tokens": input, "output_tokens": output, "resumed_run": resumed_run,
                }));
                end.outcome = "lease_lost".into();
                end.error = Some(reason);
                return;
            }
            if let Some(reason) = self.carrier_unavailable(&due.owner, carrier) {
                match &result {
                    Ok(reply) => record_batch(end, reply),
                    Err(TaskError::Skipped(skipped)) => record_batch(end, &skipped.reply),
                    _ => {
                        end.input_tokens = end.input_tokens.saturating_add(input);
                        end.output_tokens = end.output_tokens.saturating_add(output);
                    }
                }
                refused(end, reason);
                return;
            }
            // A second try is extra: every other batch is behind it and the
            // task's place is recorded. Waiting for it would start the whole
            // task over, and a failure that says nothing about the batch, such
            // as a lost connection, undoes nothing of the others. So the run
            // ends here as it stands.
            if again
                && matches!(
                    result,
                    Err(TaskError::AccountWait { .. }
                        | TaskError::PackChanged(_)
                        | TaskError::Failed {
                            request_specific: false,
                            unusable_reply: false,
                            ..
                        })
                )
            {
                end.input_tokens = end.input_tokens.saturating_add(input);
                end.output_tokens = end.output_tokens.saturating_add(output);
                let mut entry = json!({"input_tokens": input, "output_tokens": output});
                if let Err(TaskError::Failed { error, .. }) = &result {
                    entry["error"] = json!(error);
                }
                end.batches.push(entry);
                break;
            }
            // The project can leave its workspace while the model answers, and
            // its memories must not follow it there.
            if let (Ok(reply), Some((project, workspace))) = (&result, batch.needs_member()) {
                let gone = match crate::workspace_members::is_member(client, workspace, project)
                    .await
                {
                    Some(true) => None,
                    Some(false) => Some(SkipReason::new(
                        SkipKind::LeftWorkspace,
                        format!("{project} is no longer in workspace {workspace}"),
                    )),
                    None => Some(SkipReason::new(
                        SkipKind::WorkspaceUnconfirmed,
                        format!("Entorhinal did not say whether {project} is still in workspace {workspace}"),
                    )),
                };
                if let Some(reason) = gone {
                    record_batch(end, reply);
                    refused(end, reason);
                    if let Some(child) = reply.own_app_child(client) {
                        client.child_done(&child).await;
                    }
                    return;
                }
            }
            let records_unusable = batch.records_unusable_reply();
            let stands_alone = batch.stands_alone();
            if matches!(result, Ok(_) | Err(TaskError::Skipped(_)))
                || (stands_alone && matches!(result, Err(TaskError::Failed { .. })))
                || (records_unusable
                    && matches!(
                        result,
                        Err(TaskError::Failed {
                            unusable_reply: true,
                            ..
                        })
                    ))
            {
                // A child may outlast its acting window. Check the roles
                // again before committing an answer or a mapping attempt.
                for lease in leases {
                    lease.refresh().await;
                }
            }
            let app_child = result
                .as_ref()
                .ok()
                .and_then(|reply| reply.own_app_child(client));
            let mut accepted = result.is_ok();
            let window = || still_acting(leases, &gens, &self.clock);
            let gate = Gate {
                owner: &due.owner,
                carrier,
                locks,
                run_id,
                gens: &gens,
                window: &window,
                deletion_fence: Some((deletion_fence, independent_memory_writes(demand.kind))),
            };
            if result.is_err()
                && !db
                    .with_connection(|conn| deletion_fence.permits(conn, false))
                    .unwrap_or(false)
            {
                end.skip(input_deleted());
                return;
            }
            let write_panicked = std::sync::atomic::AtomicBool::new(false);
            let write = |reply: Option<&TaskReply>| {
                // The transaction of a write that panics rolls back.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.commit(db, &gate, |tx| match reply {
                        Some(reply) if again => batch.apply_again(tx, reply, run_id),
                        Some(reply) => batch.apply_with_cue_writes(tx, reply, run_id),
                        None => batch.skip_with_cue_writes(tx, run_id),
                    })
                }))
                .unwrap_or_else(|_| {
                    crate::job_panic::log(BATCH_JOB, &due.owner.owner_id);
                    write_panicked.store(true, std::sync::atomic::Ordering::Relaxed);
                    Gated::Failed(BATCH_PANICKED.into())
                })
            };
            // The project the run runs with may lose its pack between the
            // check above and the write; the gate then discards the answer.
            let written = match result {
                Ok(reply) => {
                    answered += 1;
                    shared_failures = 0;
                    record_batch(end, &reply);
                    write(Some(&reply))
                }
                // The model left the batch undecided at its step cap: it
                // counts as skipped, and the run goes on to its next batch.
                Err(TaskError::Skipped(skipped)) => {
                    answered += 1;
                    record_batch(end, &skipped.reply);
                    if let Some(Value::Object(entry)) = end.batches.last_mut() {
                        entry.insert("skipped".into(), json!(skipped.reason));
                    }
                    tracing::info!(
                        target: "mc_module::dreamer::engine",
                        task = %due.task,
                        owner_id = %due.owner.owner_id,
                        %run_id,
                        batch_index = %index,
                        memory_ids = ?batch.memory_ids(),
                        steps = %skipped.reply.steps.map_or_else(|| "unreported".to_owned(), |steps| steps.to_string()),
                        reason = %skipped.reason,
                        "ck-mc: dreamer: a batch reached its step cap without a usable answer, so it counts as skipped"
                    );
                    write(None)
                }
                Err(TaskError::AccountWait {
                    wait,
                    usage,
                    prior_failure,
                    pre_admission_no_model,
                }) => {
                    end.pre_admission_route_wait = pre_admission_no_model;
                    let placement_hold = wait.is_placement_changed();
                    if placement_hold {
                        end.outcome = "waiting".into();
                        end.failure_class = None;
                    } else if wait.code == ROUTING_NOT_READY
                        && self.routing_refusal_limit_reached(due)
                    {
                        end.outcome = "failed".into();
                        end.failure_class = Some("model".into());
                    } else {
                        end.outcome = "waiting".into();
                    }
                    end.error = Some(if placement_hold {
                        crate::summary::placement::task_error_text()
                    } else {
                        match wait.own_app_message().or(wait.person_ending.as_deref()) {
                            Some(message) if !message.is_empty() => {
                                format!("{}: {message}", wait.code)
                            }
                            _ => wait.code.clone(),
                        }
                    });
                    if let (Some(error), Some(prior)) = (&mut end.error, prior_failure) {
                        use std::fmt::Write as _;
                        let _ = write!(error, "; earlier attempt failed: {prior}");
                    }
                    let (input, output) = record_usage(end, usage.as_deref());
                    // When every model of the person's app failed, the same
                    // round again tonight would most likely pay for the same
                    // failures. The next night tries once more.
                    let wait_until = if placement_hold || wait.app_tried_out() {
                        crate::summary::placement::next_schedule_wait_ms(
                            &due.schedule,
                            wait.until_ms,
                        )
                    } else {
                        wait.until_ms
                    };
                    end.batches.push(json!({
                        "wait_until": wait_until, "code": wait.code,
                        "input_tokens": input, "output_tokens": output,
                        "resumed_run": resumed_run,
                    }));
                    if let Some(app) = wait.own_app_setup() {
                        if let Some(batch) = end.batches.last_mut() {
                            batch["own_app_setup"] = json!(app);
                        }
                    }
                    if wait.own_app_unavailable()
                        || (wait.own_app_setup().is_some() && !wait.own_app_lasting())
                    {
                        if let Some(batch) = end.batches.last_mut() {
                            batch["own_app_wait_until"] = json!(wait_until);
                        }
                    }
                    return;
                }
                Err(TaskError::BudgetStopped(usage)) => {
                    let (input, output) = record_usage(end, usage.as_ref());
                    end.batches
                        .push(json!({"input_tokens": input, "output_tokens": output}));
                    end.outcome = "budget_stopped".into();
                    end.error = Some(format!(
                        "used {} of {} tokens; stopped before another send for batch {} of {}",
                        used.saturating_add(input).saturating_add(output),
                        settings.budget_tokens,
                        index + 1,
                        total,
                    ));
                    return;
                }
                Err(TaskError::Cancelled(usage)) => {
                    let (input, output) = record_usage(end, usage.as_ref());
                    end.batches
                        .push(json!({"input_tokens": input, "output_tokens": output}));
                    end.outcome = "cancelled".into();
                    return;
                }
                Err(TaskError::PackChanged(usage)) => {
                    let (input, output) = record_usage(end, usage.as_ref());
                    end.batches.push(json!({
                        "input_tokens": input, "output_tokens": output, "resumed_run": resumed_run,
                    }));
                    end.outcome = "pack_changed".into();
                    end.error = Some("pack changed".into());
                    return;
                }
                Err(TaskError::Failed {
                    error,
                    usage,
                    unusable_reply,
                    request_specific,
                }) if stands_alone && (request_specific || unusable_reply) => {
                    let ids = batch.memory_ids();
                    let (input, output) = record_usage(end, usage.as_ref());
                    let mut entry = json!({
                        "error": error, "deferred_memory_ids": ids,
                        "input_tokens": input, "output_tokens": output,
                    });
                    if unusable_reply && !ids.is_empty() {
                        entry[store::UNANSWERED] = json!(ids);
                    }
                    end.batches.push(entry);
                    let kind = if unusable_reply {
                        super::dropped::Kind::Unreadable
                    } else {
                        super::dropped::Kind::Deferred
                    };
                    let what = batch_name(&ids, at, batches.len());
                    end.dropped.push(kind.reason(format!(
                        "{what}: put aside, to be tried again after the others: {error}"
                    )));
                    first_put_aside.get_or_insert(error);
                    if again {
                        continue;
                    }
                    if batch.tried_again() {
                        order.push((at, true));
                    }
                    self.commit(db, &gate, |tx| {
                        let left = if records_unusable && unusable_reply {
                            batch.skip_with_cue_writes(tx, run_id)?
                        } else {
                            Default::default()
                        };
                        batch.pass_over(tx)?;
                        Ok(left)
                    })
                }
                Err(TaskError::Failed {
                    mut error,
                    usage,
                    unusable_reply,
                    request_specific,
                }) => {
                    if can_defer && request_specific {
                        let ids = batch.memory_ids();
                        if !ids.is_empty() {
                            let (input, output) = record_usage(end, usage.as_ref());
                            end.batches.push(json!({
                                "error": error, "deferred_memory_ids": ids,
                                "input_tokens": input, "output_tokens": output,
                            }));
                            end.dropped.push(super::dropped::Kind::Deferred.reason(format!("memories {ids:?}: the provider refused this request; retry after other batches: {error}")));
                            continue;
                        }
                    }
                    if let Some(primer) = batch.primer_id() {
                        // A request the provider refused, a run that used up
                        // its steps and an answer that can't be read say
                        // nothing about the next primer.
                        if request_specific || unusable_reply {
                            shared_failures = 0;
                        } else {
                            shared_failures += 1;
                        }
                        let (input, output) = record_usage(end, usage.as_ref());
                        end.batches.push(json!({
                            "error": error, "unsaved_primer_id": primer,
                            "input_tokens": input, "output_tokens": output,
                        }));
                        let kind = if unusable_reply {
                            super::dropped::Kind::Unreadable
                        } else {
                            super::dropped::Kind::Deferred
                        };
                        end.dropped.push(kind.reason(format!(
                            "primer {primer}: its run failed; the stored answer stays, and it is tried again after the others: {error}"
                        )));
                        if shared_failures < SHARED_PRIMER_FAILURES_IN_A_ROW {
                            failed_primers += 1;
                            first_primer_error.get_or_insert(error);
                            continue;
                        }
                        end.outcome = "failed".into();
                        end.failure_class = Some("model".into());
                        end.error = Some(error);
                        return;
                    }
                    end.outcome = "failed".into();
                    end.failure_class = Some("model".into());
                    if usage.is_some() {
                        let (input, output) = record_usage(end, usage.as_ref());
                        end.batches.push(json!({
                            "error": error, "input_tokens": input, "output_tokens": output,
                        }));
                    }
                    if records_unusable && unusable_reply {
                        let write_error = match write(None) {
                            Gated::Written(_) => None,
                            Gated::LockLost => {
                                Some("the project lock passed to another writer".into())
                            }
                            Gated::Failed(reason) | Gated::LeaseClosed(reason) => Some(reason),
                            Gated::Refused(reason) => {
                                refused(end, reason);
                                return;
                            }
                        };
                        if let Some(reason) = write_error {
                            error.push_str(&format!(
                                "; the mapping attempt was not recorded: {reason}"
                            ));
                        }
                    }
                    end.error = Some(error);
                    return;
                }
            };
            let written = match written {
                // The other batches don't build on this one's write, so they
                // go on; a later run sends this one behind them.
                Gated::Failed(error)
                    if write_panicked.load(std::sync::atomic::Ordering::Relaxed)
                        && (stands_alone || can_defer || batch.primer_id().is_some()) =>
                {
                    let ids = batch.memory_ids();
                    if let Some(Value::Object(entry)) = end.batches.last_mut() {
                        entry.insert("error".into(), json!(error));
                        entry.insert("deferred_memory_ids".into(), json!(ids));
                    }
                    end.dropped
                        .push(super::dropped::Kind::Unreadable.reason(format!(
                            "{}: put aside, to be tried again after the others: {error}",
                            batch_name(&ids, at, batches.len())
                        )));
                    accepted = false;
                    answered -= 1;
                    first_put_aside.get_or_insert(error);
                    if again {
                        None
                    } else {
                        if batch.tried_again() {
                            order.push((at, true));
                        }
                        // Without this the write of a batch behind it would move a
                        // task's saved place past the lost answer.
                        Some(self.commit(db, &gate, |tx| {
                            batch.pass_over(tx)?;
                            Ok(Default::default())
                        }))
                    }
                }
                written => Some(written),
            };
            if let Some(child) = app_child {
                // A committed batch or an abandoned write needs no further
                // answers from the app. Before the write a restart may need it.
                client.child_done(&child).await;
            }
            let Some(written) = written else { continue };
            match written {
                Gated::Written((applied, cue_writes)) => {
                    if !cue_writes.is_empty() {
                        if let Some(Value::Object(entry)) = end.batches.last_mut() {
                            entry.insert("cue_writes".into(), json!(cue_writes));
                        }
                    }
                    if let (true, Some((name, done)), Some(Value::Object(entry))) =
                        (accepted, batch.done_record(), end.batches.last_mut())
                    {
                        entry.insert(name.into(), done);
                    }
                    if let (0, Some(primer), Some(Value::Object(entry))) =
                        (applied.applied, batch.primer_id(), end.batches.last_mut())
                    {
                        entry.insert("unsaved_primer_id".into(), json!(primer));
                    }
                    batch.after_commit(db);
                    if applied.applied > 0 && batch.changes_memories() {
                        use mc_db::context_db::Change;
                        let change = match due.owner.level.as_str() {
                            "project" => Some(Change::project_memories(&due.owner.owner_id)),
                            "global" => Some(Change::global_memories()),
                            "workspace" => Some(Change::Memories {
                                level: "workspace".into(),
                                owner: due.owner.owner_id.clone(),
                            }),
                            _ => None,
                        };
                        if let Some(change) = change {
                            db.changed(change);
                        }
                    }
                    end.proposed += applied.proposed;
                    end.applied += applied.applied;
                    end.dropped.extend(applied.dropped);
                    if end.applied > 0 {
                        end.outcome = "applied".into();
                    }
                }
                Gated::LockLost => {
                    end.outcome = "lock_lost".into();
                    end.error = Some(format!(
                        "{} lock passed to another writer",
                        whose(&due.owner)
                    ));
                    return;
                }
                Gated::Failed(error) => {
                    end.outcome = "failed".into();
                    end.failure_class = Some("apply".into());
                    end.error = Some(error);
                    return;
                }
                Gated::Refused(reason) => {
                    refused(end, reason);
                    return;
                }
                Gated::LeaseClosed(closed) => {
                    end.outcome = "lease_lost".into();
                    end.error = Some(format!(
                        "{closed}; the batch's answer was discarded; {} of {} batches left unsent",
                        total - index - 1,
                        total
                    ));
                    return;
                }
            }
        }
        // Every primer's child failed, so the night did nothing: the schedule
        // and the run list show it as failed, with the first reason. A child
        // that answered, even with nothing to save, did work.
        if let Some(error) = first_primer_error.filter(|_| failed_primers == batches.len()) {
            end.outcome = "failed".into();
            end.failure_class = Some("model".into());
            end.error = Some(error);
        }
        // The same holds for batches that were put aside. A task that runs
        // once is over when a run completes, so there one batch still open
        // is enough: only a run that failed is followed by another.
        let runs_once = self.task(demand.kind).is_some_and(|task| task.once());
        if let Some(error) = first_put_aside.filter(|_| runs_once || answered == 0) {
            end.outcome = "failed".into();
            end.failure_class = Some("model".into());
            end.error = Some(error);
        }
    }
}

/// What the write gate ([`Engine::commit`]) checks a run's write against:
/// the owner the run acts for and the project it runs with, the locks it
/// holds, its id, and the role generations its batch was sent under with how
/// to tell their acting windows are still open.
struct Gate<'a> {
    owner: &'a OwnerKey,
    carrier: &'a str,
    locks: &'a [OwnerKey],
    run_id: i64,
    gens: &'a [(String, i64)],
    window: &'a (dyn Fn() -> Result<(), String> + Sync),
    deletion_fence: Option<(&'a mc_db::side_chats::Fence, bool)>,
}

fn nightly_deletion_fence(
    db: &ContextDb,
    owner: &OwnerKey,
) -> rusqlite::Result<mc_db::side_chats::Fence> {
    use mc_db::side_chats::{Fence, Scope};
    let mut scopes = vec![Scope::MemoryOwner {
        level: &owner.level,
        id: &owner.owner_id,
    }];
    if owner.level == "project" {
        scopes.extend([
            Scope::Project(&owner.owner_id),
            Scope::ProjectNightly(&owner.owner_id),
        ]);
    }
    db.with_connection(|conn| Fence::capture(conn, &scopes))
}

fn input_deleted() -> SkipReason {
    SkipReason::new(
        SkipKind::InputDeleted,
        "a deletion invalidated the run's input",
    )
}

fn independent_memory_writes(kind: &str) -> bool {
    // These tasks apply only to the same live revision of each input memory;
    // they do not merge or republish text from other memories in the batch.
    matches!(kind, tasks::map_memories::KIND | tasks::classify::KIND)
}

type RefusedSlots = std::collections::BTreeMap<(String, String), (SkipReason, Vec<store::Due>)>;

enum PlanningStop {
    Skipped(SkipReason),
    Other(&'static str, Option<&'static str>, String),
}

fn evidence_stop(reason: String) -> PlanningStop {
    if super::chat_filter::failure(&reason) {
        PlanningStop::Other("waiting", None, reason)
    } else {
        PlanningStop::Other("failed", Some("input"), reason)
    }
}

/// How a write the gate was asked for ended. Every outcome but `Written`
/// leaves the store as it was.
enum Gated<T> {
    /// Committed.
    Written(T),
    /// The run no longer holds one of its owners' locks.
    LockLost,
    /// A role's acting window closed before the commit, and why.
    LeaseClosed(String),
    /// The project the run runs with may no longer run nightly tasks, and
    /// why.
    Refused(SkipReason),
    /// The write itself failed.
    Failed(String),
}

struct SendAuthority {
    check: DispatchCheck,
    loss: Arc<Mutex<Option<String>>>,
}

impl SendAuthority {
    fn new(pack: DispatchCheck, leases: &[Lease], gens: &[(String, i64)], clock: Clock) -> Self {
        let loss = Arc::new(Mutex::new(None));
        let checks: Vec<_> = leases
            .iter()
            .map(|lease| {
                (
                    lease.role().to_owned(),
                    generation(lease, gens).map(|gen| lease.dispatch_window(gen)),
                )
            })
            .collect();
        let check = Arc::new({
            let loss = loss.clone();
            move || {
                let pack_is_current = pack();
                let mut loss = loss.lock().expect("dreamer send authority");
                // Once any send in this batch was barred by lease loss,
                // even a renewal cannot authorize another send in the batch.
                if loss.is_some() {
                    return false;
                }
                for (role, check) in &checks {
                    let result = check.as_ref().map_or_else(
                        || Err(format!("no generation was recorded for {role}")),
                        |check| check(&clock),
                    );
                    if let Err(reason) = result {
                        *loss = Some(reason);
                        return false;
                    }
                }
                pack_is_current
            }
        });
        Self { check, loss }
    }

    fn lease_loss(&self) -> Option<String> {
        self.loss.lock().expect("dreamer send authority").clone()
    }
}

fn generation(lease: &Lease, gens: &[(String, i64)]) -> Option<u64> {
    gens.iter()
        .find(|(role, _)| role == lease.role())
        .map(|(_, gen)| u64::try_from(*gen).unwrap_or(0))
}

/// Whether every role of `leases` still lets the run commit a batch sent
/// under `gens` ([`Lease::still_acting`]).
fn still_acting(
    leases: &[Lease],
    gens: &[(String, i64)],
    clock: &lease::Clock,
) -> Result<(), String> {
    for lease in leases {
        let Some(gen) = generation(lease, gens) else {
            return Err(format!("no generation was recorded for {}", lease.role()));
        };
        lease.still_acting(clock, gen)?;
    }
    Ok(())
}

/// Run `write` in its own transaction, after checking in that transaction
/// that this process still holds every lock of `locks`. `None` when it
/// doesn't: nothing is written.
fn write_locked<T>(
    db: &ContextDb,
    locks: &[OwnerKey],
    holder: &str,
    write: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, String>,
) -> Result<Option<T>, String> {
    db.with_connection(|conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !store::renew_all(&tx, locks, holder, now_ms() + LOCK_MS)
            .map_err(|error| error.to_string())?
        {
            return Ok(None);
        }
        let applied = write(&tx)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(applied))
    })
}

/// A manual run's schedule and the interrupted run it would continue, if any.
pub struct RunNowSlot {
    pub due: store::Due,
    pub retry: Option<i64>,
    pub seed: Option<ScheduleSeed>,
}

enum DueStart {
    Scheduled,
    RouteRetry(route_retry::Wait),
    RunAll { restart: Option<i64> },
}

/// Why a person's run-now can't start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunNowRefused {
    /// Startup could not yet recover the runs and schedules left by a restart.
    Recovering,
    /// The interrupted run in the preview is no longer the pending retry.
    SlotChanged,
    /// The engine hasn't learned the project's folder and profile in this
    /// process, or its memory pack was refused so it runs no nightly task.
    NotSeen,
    /// The project's profile declares no task of this kind.
    NotDeclared,
    /// The profile switches the task off.
    Disabled,
    /// The task has no schedule for the project, or the settings switch it
    /// off.
    NotScheduled,
    /// A writer holds the project's lock, or a run of it is in progress.
    Locked,
    /// The project's folder is gone, or the task reads files this machine
    /// doesn't have for the project.
    Evidence(String),
    Store(String),
}

/// How a run's record names the batch at place `at` of `total`, which asks
/// about the memories `ids`.
fn batch_name(ids: &[i64], at: usize, total: usize) -> String {
    if ids.is_empty() {
        format!("batch {} of {total}", at + 1)
    } else {
        format!("memories {ids:?}")
    }
}

/// Record the start of a run that holds its owner's lock, and tell the
/// project's dreamer page it is running. Why recording failed otherwise.
fn begin_run(
    db: &ContextDb,
    due: &store::Due,
    kind: &str,
    profile: &Profile,
    scheduled_writer: Option<(&str, u32)>,
) -> Result<i64, String> {
    match db.with_connection(|conn| {
        let run_id = match scheduled_writer {
            Some((holder, pid)) => {
                restart::start_run(conn, due, kind, &profile.name, now_ms(), holder, pid)?
            }
            None => store::start_run(conn, &due.owner, &due.task, kind, &profile.name, now_ms())?,
        };
        // Before the run reads anything: which chats a retire had already
        // closed, so its write gate can tell one closed while it ran.
        mc_db::closed_chats::mark_run(conn, run_id)?;
        Ok::<_, rusqlite::Error>(run_id)
    }) {
        Ok(id) => {
            tell(db, &due.owner);
            Ok(id)
        }
        Err(error) => Err(format!("recording the run failed: {error}")),
    }
}

fn process_holder(pid: u32) -> String {
    use std::hash::{BuildHasher, RandomState};
    let nonce = RandomState::new().hash_one((pid, std::time::SystemTime::now()));
    restart::holder_name(pid, nonce)
}

/// Close every watch of `leases`, releasing their roles, and wait until
/// each is closed.
async fn close(leases: Vec<Lease>) {
    for lease in leases {
        lease.close().await;
    }
}

/// How `work`, a run of `due`, ended. A run that panicked failed: its schedule
/// moves on, instead of starting the same run again at every round.
fn ended<'a>(
    due: &'a store::Due,
    work: impl std::future::Future<Output = RunEnd> + Send + 'a,
) -> impl std::future::Future<Output = RunEnd> + Send + 'a {
    let work = crate::job_panic::caught(RUN_JOB, &due.owner.owner_id, work);
    async move {
        work.await.unwrap_or_else(|| RunEnd {
            outcome: "failed".into(),
            error: Some("the run panicked".into()),
            panicked: true,
            ..RunEnd::default()
        })
    }
}

/// End run `run_id`, already recorded, as skipped for `reason`: a run the
/// person started that can't run on this stack or whose role this computer
/// doesn't hold. Its schedule settles as a scheduled run's skip does.
fn end_skipped(run_id: i64, due: &store::Due, reason: SkipReason) -> RunEnd {
    let mut end = RunEnd::default();
    end.skip(reason);
    log_run_skip(run_id, due, &end);
    end
}

fn log_run_skip(run_id: i64, due: &store::Due, end: &RunEnd) {
    if end.outcome != "skipped" {
        return;
    }
    if let Some(reason) = &end.skip_reason {
        tracing::info!(
            target: "mc_module::dreamer::engine",
            %run_id,
            task = %due.task,
            owner_id = %due.owner.owner_id,
            reason = %reason.technical,
            "ck-mc: dreamer: a task run was skipped"
        );
    }
}

fn log_slot_skip(due: &store::Due, reason: &SkipReason) {
    match reason.kind {
        SkipKind::TaskNotDeclared
        | SkipKind::FolderMissing
        | SkipKind::NoGitHistory
        | SkipKind::NoCodeReader => tracing::warn!(
            target: "mc_module::dreamer::engine",
            task = %due.task,
            owner_id = %due.owner.owner_id,
            reason = %reason.technical,
            "ck-mc: dreamer: skipped a task for its owner"
        ),
        _ => tracing::info!(
            target: "mc_module::dreamer::engine",
            task = %due.task,
            owner_id = %due.owner.owner_id,
            reason = %reason.technical,
            "ck-mc: dreamer: skipped a task for its owner"
        ),
    }
}

fn record_batch(end: &mut RunEnd, reply: &TaskReply) {
    let (input, output) = record_usage(end, reply.usage.as_ref());
    end.batches.push(json!({
        "model": format!("{}/{}", reply.model.provider, reply.model.model),
        "runner": reply.runner,
        "child": reply.child,
        "input_tokens": input,
        "output_tokens": output,
    }));
}

fn record_usage(
    end: &mut RunEnd,
    usage: Option<&cortexkit_role_compaction::read::StepUsage>,
) -> (u64, u64) {
    let (input, output) = run::usage_tokens(usage);
    end.input_tokens += input;
    end.output_tokens += output;
    (input, output)
}

/// Tell the app reads that `owner`'s schedules, lock or runs changed. Only
/// projects have a dreamer page.
fn tell(db: &ContextDb, owner: &OwnerKey) {
    if owner.level == "project" {
        db.changed(mc_db::context_db::Change::Dreamer {
            project: owner.owner_id.clone(),
        });
    }
}

/// Whose memories `owner` names, in the messages a run records.
fn whose(owner: &OwnerKey) -> &'static str {
    match owner.level.as_str() {
        "global" => "the person's",
        "workspace" => "the workspace's",
        _ => "the project's",
    }
}

fn demand(kind: &str) -> Option<&'static crate::routing::DreamDemand> {
    DREAM_DEMANDS.iter().find(|demand| demand.kind == kind)
}

fn own_app_tools_hold<C: RunnerClient>(client: &C, kind: &str) -> Option<RunEnd> {
    let app = client.own_app_harness()?;
    (kind == keeper::KIND || demand(kind).is_some_and(|demand| demand.reads_code)).then(|| RunEnd {
        outcome: "waiting".into(),
        error: Some("tools_unsupported: This app can't run a task with tools.".into()),
        batches: vec![json!({"own_app_setup": app, "until_ms": i64::MAX})],
        ..RunEnd::default()
    })
}

/// The tool provider a task of `kind` reads code with in `root`
/// ([`super::plan::select_reader`]); `None` for a task that reads no code.
/// `Err` says what is missing when a task that reads code has none: it can't
/// run on this stack, which is neither a failure nor a wait.
async fn reader_for<C: RunnerClient>(
    client: &C,
    kind: &str,
    root: &str,
) -> Result<Option<super::plan::Reader>, SkipReason> {
    if kind == keeper::KIND || !demand(kind).is_some_and(|demand| demand.reads_code) {
        return Ok(None);
    }
    super::plan::select_reader(client, root)
        .await
        .map(Some)
        .map_err(|why| SkipReason::new(SkipKind::NoCodeReader, why))
}

/// Why no task can run in `root` now: the folder is gone. Every run creates
/// its child sessions in its project's folder, and a runner refuses a folder
/// that doesn't exist, so this holds for a task that reads no files too.
fn folder_missing(root: &str) -> Option<SkipReason> {
    let root = Path::new(root);
    (!root.is_dir()).then(|| {
        SkipReason::new(
            SkipKind::FolderMissing,
            format!(
                "the project folder {} is not on this machine",
                root.display()
            ),
        )
    })
}

/// Why a task can't run on this machine: it reads the project's files and
/// the folder is gone, or it reads git history and the folder has none.
fn missing_evidence(declaration: &Value, root: &str) -> Option<SkipReason> {
    let reads: Vec<&str> = declaration["reads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if reads.contains(&"repo-files") {
        if let Some(reason) = folder_missing(root) {
            return Some(reason);
        }
    }
    let root = Path::new(root);
    if reads.contains(&"git") && !root.join(".git").exists() {
        return Some(SkipReason::new(
            SkipKind::NoGitHistory,
            format!("the project folder {} has no git history", root.display()),
        ));
    }
    None
}

/// How long a once-per-workspace task whose run did not complete waits
/// before a round tries it again: this long for each such run in a row, up
/// to [`ONCE_RETRY_MAX`].
const ONCE_RETRY: i64 = 60 * 60_000;
const ONCE_RETRY_MAX: i64 = 24 * 60 * 60_000;

/// How long after a lift that moved memories into a workspace the curate
/// of the workspace's memories becomes due ([`Engine::curate_after_lift`]).
pub(crate) const CURATE_AFTER_LIFT: i64 = 30 * 60_000;

/// How long a run of a workspace's memories waits for Entorhinal to list
/// the workspace's projects after it didn't answer.
const ENTORHINAL_RETRY: i64 = 5 * 60_000;

/// When a once-per-workspace task with `record` may next run for
/// `workspace`; `None` once a run completed for that workspace.
fn once_retry_at(record: &store::OnceRecord, workspace: &str) -> Option<i64> {
    if record.done_for.as_deref() == Some(workspace) {
        return None;
    }
    match record.last_run_at {
        Some(last) if record.failures > 0 => {
            Some(last + (ONCE_RETRY * record.failures).min(ONCE_RETRY_MAX))
        }
        _ => Some(0),
    }
}

fn now_ms() -> i64 {
    crate::summary::run::now_ms()
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "engine_tests.rs"]
pub mod tests;

#[cfg(test)]
#[path = "engine_lift_tests.rs"]
mod lift_tests;

#[cfg(test)]
#[path = "engine_workspace_tests.rs"]
mod workspace_tests;

#[cfg(test)]
#[path = "engine_lease_tests.rs"]
mod lease_tests;

#[cfg(test)]
#[path = "engine_refused_tests.rs"]
mod refused_tests;

#[cfg(test)]
#[path = "engine_planning_tests.rs"]
mod planning_tests;

#[cfg(test)]
#[path = "engine_primer_tests.rs"]
mod primer_tests;

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "engine_retire_tests.rs"]
pub mod retire_tests;

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "engine_roots_tests.rs"]
pub mod roots_tests;

#[cfg(test)]
#[path = "engine_docs_reformat_tests.rs"]
mod docs_reformat_tests;
