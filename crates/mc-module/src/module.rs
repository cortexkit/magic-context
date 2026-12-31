//! The module: routes each call to its session's worker. Every session has
//! one worker task that handles its jobs strictly in order (Setup, notices,
//! rides, tool calls), so a session's state is never touched by two jobs at
//! once, and one session waiting on its runner never holds up another.
//!
//! Notices are acknowledged before their work runs, so a runner never waits
//! on ck-mc to send its next request. Rides and tool calls wait for their
//! answer, within the deadline the runner gave.
//!
//! Summarizer runs and stretch writes run beside the session's worker: they
//! can take minutes, and the session keeps answering rides meanwhile.
//!
//! Project upkeep (memory and commit vectors, commit indexing; see
//! [`crate::upkeep`]) runs on a timer of its own, for every project a
//! session used in the last hour, one project at a time.

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
use cortexkit_role_compaction::notice::NoticeAnswer;
use cortexkit_role_compaction::notice::NoticeRequest;
use cortexkit_role_compaction::read::SessionRef;
#[cfg(test)]
use cortexkit_role_compaction::ride::RideAnswer;
use cortexkit_role_compaction::ride::RideRequest;
#[cfg(test)]
use cortexkit_role_compaction::setup::SetupAnswer;
use cortexkit_role_compaction::setup::SetupRequest;
use cortexkit_role_compaction::view::View;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::client::RunnerClient;
use crate::config::Config;
use crate::context_db::ContextDb;
pub use crate::dreamer::runtime::{build as build_dreamer_runtime, stop as stop_dreamer_runtime};
use crate::entorhinal_changes;
pub use crate::entorhinal_changes::MarkerTask;
use crate::pass::Settings;
use crate::pre_user::Addition;
use crate::preset;
use crate::route::Route;
use crate::routing::Router;
use crate::session::Session;
use crate::store::Store;
use crate::summary::run;
use crate::summary::stretch::write::{queue, schedule};

mod app_reads;
mod app_waits;
pub(crate) mod chat_erase;
mod compaction;
pub(crate) use compaction::SetupWait;
mod dreamer;
mod dreamer_personal;
#[cfg(test)]
mod dreamer_restart_tests;
#[cfg(test)]
mod first_view_tests;
#[path = "module/fork.rs"]
mod fork;
#[path = "module/fork_rows.rs"]
mod fork_rows;
mod lifecycle;
mod memory_packs;
mod moves;
mod project_packs;
#[cfg(test)]
mod project_packs_tests;
mod project_removal;
mod retire;
mod routing_changes;
mod saved_state;
mod sharing;
pub(crate) mod side_chat_releases;
mod stretch_worker;
mod summary_work;
use summary_work::{AppSummary, SummaryWork};
#[cfg(test)]
mod stretch_worker_tests;
mod summary_route_retry;
#[path = "module/switch_view.rs"]
mod switch_view;
#[cfg(test)]
mod tool_write_tests;
mod tools;
mod upkeep;
mod user_commands;
#[path = "module/wrapup_timer.rs"]
mod wrapup_timer;

/// How long a runner waits for the `pre_user` hook before storing the
/// message as it is: the budget ck-mc declares for it.
pub const PRE_USER_BUDGET: Duration = Duration::from_millis(1_500);

/// A call ck-mc refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleError {
    /// The preset names nothing Magic Context knows.
    UnknownPreset(String),
    /// A call for a session that never had a Setup.
    UnknownSession,
    /// The session's catalog does not serve this tool.
    UnknownTool(String),
    /// The session's worker stopped.
    Stopped,
    /// A tool call failed; the text is for the model.
    Tool(String),
    /// A move holds the session ([`crate::agent_data`]).
    Gated(crate::agent_data::Gated),
    /// The project could not be marked local before admitting personal writes.
    LocalProjectUnavailable,
}

pub struct Module<C> {
    inner: Arc<Inner<C>>,
    // Temporary Module wrappers for callbacks do not own its lifetime.
    stretch_lifetime: Option<Arc<watch::Sender<()>>>,
}

impl<C> Clone for Module<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            stretch_lifetime: self.stretch_lifetime.clone(),
        }
    }
}

struct Inner<C> {
    app_read: crate::app_read::AppRead,
    context_read: crate::context_read::ContextRead,
    client: Arc<C>,
    search: Option<crate::search::background::Background>,
    /// Where each session's settings come from. They are resolved again for
    /// every job, so a configuration edit applies from the session's next
    /// pass.
    config: Arc<Config>,
    /// Where summaries are stored. Without it they live only in memory, which
    /// only tests want.
    db: Option<Arc<ContextDb>>,
    /// Where each session's own decisions survive a restart.
    store: Option<Arc<Store>>,
    pending_delete: crate::user_commands::owner::PendingDelete,
    project_leftovers_apply: tokio::sync::Mutex<()>,
    project_leftovers_wake: tokio::sync::Notify,
    /// Which sessions a move holds. Checked before a job is queued or a
    /// worker created, and again when a worker takes a job off its queue.
    journal: Arc<crate::agent_data::Journal>,
    /// Each session's worker, or what its worker kept of the session once
    /// the session went quiet ([`Slot`]). Jobs are sent under this lock, and
    /// a worker gives its place up only under it, with its queue empty, so
    /// no job ever reaches a worker that stopped.
    workers: Mutex<HashMap<SessionRef, Slot>>,
    /// The sessions set up in this process, each with the statement epoch
    /// its newest Setup named (`None` when it named none). Every notice and
    /// ride is checked against it as it arrives, before it is queued (see
    /// the `statement_order` module). In memory only: after a restart every
    /// session is set up again.
    set_up: Mutex<HashMap<SessionRef, SetUp>>,
    app_summary_waits: app_waits::Summaries,
    setup_count: AtomicUsize,
    old_database_unreadable: std::sync::OnceLock<bool>,
    /// The chats whose waiting jobs were dropped because their stores could
    /// not be read, and still can't ([`saved_state`]).
    given_up: Mutex<HashSet<SessionRef>>,
    /// The chats in memory whose reads of their transcript from the runner
    /// may be refused, so the health report can count long refusals.
    refused_reads: crate::health::RefusedReads,
    /// Summarizer runs in progress, so [`Module::idle`] can wait for them.
    summaries_running: Mutex<usize>,
    stretch_queue: Arc<queue::Queue>,
    stretch_clock: schedule::Clock,
    stretch_live: watch::Receiver<()>,
    /// The same work counted per session, for a move's `busy`.
    runs: Arc<crate::agent_data::busy::Runs>,
    stop_sessions: Arc<crate::stop_session::Sessions>,
    /// The `agent-data` service, when this build serves moves.
    agent_data: crate::agent_data::Service,
    /// Each session's project, from its Setup route's scope.
    session_projects: Arc<Mutex<HashMap<SessionRef, crate::route::Project>>>,
    project_checks: Arc<crate::personal::projects::Checks>,
    /// Projects with recent activity: folder and the last Setup or notice
    /// time, keyed by project id. Upkeep runs for these.
    active_projects: Mutex<HashMap<String, (String, i64)>>,
    upkeep_wake: upkeep::WakeProjects,
    /// The dreamer, which runs scheduled memory tasks for the projects this
    /// process has sessions of. `None` without `mc.db`.
    dreamer: Option<Arc<crate::dreamer::engine::Engine>>,
    app_dreamer: Option<Arc<crate::dreamer::engine::Engine>>,
    personal_activity: Mutex<HashMap<SessionRef, i64>>,
    personal_background: Arc<crate::personal::Background>,
    /// Once the dreamer has learned a project, its last chat can go quiet
    /// without taking the project out of maintenance.
    dreamer_folders: Mutex<DreamerFolders>,
    labs: Arc<crate::dreamer::lab::Registry>,
    dreamer_enabled: AtomicBool,
    sharing: Arc<crate::replica::sharing::Sharing>,
    #[cfg(feature = "memory-replica")]
    replica_health: std::sync::OnceLock<Arc<crate::replica::health::Health>>,
    /// Wakes the rounds that move a 0.49 store's project rows when a Setup
    /// names a project id this process hasn't seen.
    legacy_wake: Arc<crate::legacy_projects::Wake>,
    /// The publisher of the docs-upkeep proposals' bus notices, once the
    /// process set one ([`Module::publish_docs_notices_with`]).
    docs_notices: std::sync::OnceLock<Arc<crate::bus::DocsNotices>>,
    /// The publisher of the attribution facts' bus events, once the process
    /// set one ([`Module::publish_attribution_with`]).
    attribution_events: std::sync::OnceLock<Arc<crate::bus::AttributionEvents>>,
    /// Where each live chat's memory context was read, including chats that
    /// only call tools. Nightly project discovery still uses the Setup map.
    session_folders: Mutex<HashMap<SessionRef, project_packs::Folder>>,
    /// Whether the watch on Entorhinal's change markers is up.
    entorhinal_watch: Arc<crate::entorhinal_changes::WatchState>,
    pack_activation_wake: Arc<tokio::sync::Notify>,
    /// The `mc-harness-switch/v1` service's checks and moves, by switch id.
    harness_switch: crate::harness_switch::Switch,
    /// The memory packs read through Entorhinal and held in memory, and the
    /// loads in flight ([`crate::memory_profile::fetch`]).
    packs: Arc<crate::memory_profile::Loader>,
    pack_follow: project_packs::Follow,
    #[cfg(test)]
    workspace_reads: Mutex<Option<Vec<oneshot::Receiver<()>>>>,
    /// Passes of every session worker's loop, so a test can show an idle
    /// worker does not spin.
    #[cfg(test)]
    worker_passes: AtomicUsize,
    /// How many jobs of the worker that ran last wait for unreadable stores.
    #[cfg(test)]
    jobs_unread: AtomicUsize,
    /// The chats whose wrap-up retry job a worker took and ran, so a test
    /// can show a held or moved chat's deadline never ran.
    #[cfg(test)]
    wrapup_retries_run: Mutex<Vec<SessionRef>>,
    #[cfg(test)]
    worker_stretches_quiet: std::sync::atomic::AtomicBool,
    /// Gates of this module's workers only: tests that run at the same time
    /// use the same chat ids, so one list for all would stop another test's
    /// worker.
    #[cfg(test)]
    before_worker_save: Mutex<Vec<WorkerSaveGate>>,
}

#[derive(Default)]
struct DreamerFolders {
    learned: std::collections::BTreeMap<String, DreamerFolder>,
    /// Do not rediscover a rejected folder from the same Setup or registry
    /// entry. A new Setup can make it eligible again.
    forgotten: HashMap<String, String>,
}

struct DreamerFolder {
    root: String,
    from_registry: bool,
    awaiting_registry_pack: bool,
    tried: bool,
    usable: bool,
    mismatches: u8,
}

/// Why a session's worker is stopped and what the process holds for it is
/// dropped ([`Module::drop_session`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dropped {
    /// A move released it to another machine.
    Released,
    /// A move replaced its rows with another machine's copy.
    Replaced,
    /// Its agent was retired; its data is about to be deleted.
    Retired,
}

#[derive(Debug)]
struct SetUp {
    epoch: Option<String>,
    preset: crate::catalog::Preset,
    management: crate::management::Management,
    /// For a person's own chat: the folder whose settings decided how it is
    /// managed, and what they asked for. A notice compares it with the
    /// settings as they are then.
    asked: Option<(Option<String>, crate::management::Management)>,
    /// Whether the app said at that Setup that it can compact by itself.
    host_can_compact: Option<bool>,
    /// How many tools, and whether any instructions, the last logged
    /// `tool.catalog` answer held for a person's own chat.
    catalog: Option<(usize, bool)>,
    personal: bool,
    view_seen: Arc<AtomicBool>,
    live: watch::Sender<()>,
}

#[cfg(test)]
thread_local! {
    static SETUP_LOCK_ATTEMPT: std::cell::RefCell<Option<oneshot::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

enum Job {
    Command {
        request: crate::user_commands::Request,
        personal_setup: bool,
        reply: oneshot::Sender<Result<Value, subc_protocol::ErrorBody>>,
    },
    /// The harness switch's `wrapup.start` on this chat.
    SwitchWrapup(oneshot::Sender<crate::session::wrapup_switch::SwitchWrapupAnswer>),
    Setup(
        Box<Route>,
        SetupRequest,
        preset::Features,
        crate::management::Management,
        Arc<AtomicBool>,
        Option<oneshot::Sender<()>>,
    ),
    Notice(NoticeRequest),
    Ride(
        RideRequest,
        oneshot::Sender<Result<Option<View>, ModuleError>>,
    ),
    Tool {
        route: Route,
        name: String,
        input: Value,
        /// The call carries the tool-provider role's `fork_id`: a quick
        /// question a runner forked off the session, which must change
        /// nothing anyone can observe ([`Session::tool_timed`]).
        fork: bool,
        reply: oneshot::Sender<Result<String, ModuleError>>,
        /// The call's stamps from its arrival on, logged when it is slow.
        /// Boxed: the stamps are much larger than any other job's fields.
        timing: Box<crate::tool_timing::ToolTiming>,
    },
    PreUser {
        owner: Option<crate::spend::Owner>,
        text: String,
        now: u64,
        reply: oneshot::Sender<Addition>,
    },
    RunEnded,
    RetractIdleSends(oneshot::Sender<()>),
    Idle(oneshot::Sender<()>),
    /// A move's `busy`: answers whether a view offered to the runner is
    /// still unconfirmed. Changes nothing.
    Busy(oneshot::Sender<bool>),
    /// Run the jobs held while a move held the session, once it no longer
    /// does. Changes nothing by itself.
    Resume,
    /// A move's `prepare`: report whether a view offered to the runner is
    /// still unconfirmed, then take no further job until `until` resolves,
    /// so nothing of the session runs while the move freezes and reads it.
    Park {
        at: oneshot::Sender<bool>,
        until: oneshot::Receiver<()>,
    },
    /// Drop the held jobs and stop the worker. Only an agent-data move
    /// has a journal cut; a local move needs no extra discard log.
    Discard {
        cut: Option<String>,
        cause: Option<Dropped>,
    },
    /// A timer queues a checkpoint job without owning the session or writing to
    /// storage. The app-read thread queues one when it wants the session's
    /// whole projection.
    AppCheckpoint {
        flush: Option<oneshot::Sender<()>>,
    },
    WrapupRetry(crate::session::wrapup_retry::Deadline),
    RetrySummaryRoutes(summary_route_retry::Hint),
    /// Go on with a wrap-up that a restart interrupted, and say whether it has
    /// to be tried again.
    ResumeWrapup {
        reply: oneshot::Sender<crate::session::wrapup_retry::Resumed>,
        /// Go on also when the chat's memory pack can't be had.
        without_pack: bool,
    },
    WrapupStop(crate::stop_session::WrapupStop, Option<oneshot::Sender<()>>),
    /// Boxed: a summary result is much larger than any other job. The guard
    /// keeps the run counted for the session until the worker has handled
    /// the result.
    SummaryFinished(
        Box<Result<Option<run::Summarized>, run::SummaryError>>,
        crate::agent_data::busy::RunGuard,
        Option<Arc<()>>,
    ),
    Stretch(stretch_worker::Event),
    StretchOrdinaryEnded,
    /// A second turn met the runner's account wait: the session's summaries
    /// wait for the time it named, as after a first turn that met it.
    AccountWait(crate::summary::account_wait::AccountWait),
    OwnAppOpened {
        setup: bool,
    },
    /// Entorhinal's answer, read again after a Setup, for the project and
    /// workspace the session's folder is in now
    /// ([`Session::follow_workspace`]).
    Workspace {
        project: Option<String>,
        workspace: Option<String>,
    },
    ProjectPack(u64, Arc<crate::memory_profile::MemoryContext>),
    /// `context.recent`: the session's newest messages as the summarizer's
    /// lines, within `budget` tokens ([`Session::recent`]). A read: it
    /// changes no session state and is neither saved nor published. A worker
    /// with no session restores it first, as a tool call's does.
    Recent {
        budget: u64,
        reply: oneshot::Sender<Result<Value, cortexkit_role_compaction::wire::Refusal>>,
    },
    SummaryLab {
        from: u64,
        until: u64,
        reply: oneshot::Sender<Result<run::lab::SessionInput, String>>,
    },
}

#[derive(Clone, Copy)]
enum SessionDrop<'a> {
    Released(&'a str),
    Replaced(&'a str),
    Retired,
    LocalMove,
    Idle,
}

impl SessionDrop<'_> {
    fn matches(self, other: &SessionRef, session: &SessionRef) -> bool {
        if matches!(self, Self::LocalMove) {
            other.harness == session.harness && other.session == session.session
        } else {
            other == session
        }
    }
}

/// How long a session's worker waits without a job before it frees the
/// session ([`Session::quiet_carry`]). Its next job resumes it first, from
/// what the carry kept and what the stores hold.
const QUIET_AFTER: Duration = Duration::from_secs(10 * 60);
/// The same wait, once the runner reported that the run of a session
/// without a summarizer (a worker or reader) ended: such a session rarely
/// has another job after its run.
const QUIET_AFTER_RUN_END: Duration = Duration::from_secs(60);
/// After this long without a job, a quiet session keeps only its durable
/// state, and so does one that could not go quiet for a view the runner never
/// reported applying ([`Session::rests_on_saved_state`]).
const QUIET_CARRY_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const QUIET_CARRY_SWEEP: Duration = Duration::from_secs(30);

/// A session's place in the module.
enum Slot {
    /// A worker runs the session's jobs.
    Running(summary_route_retry::WorkerSlot),
    /// The session went quiet and its worker stopped; the next job starts a
    /// worker again with what it kept.
    Quiet(Box<Quiet>),
}

impl Slot {
    /// Whether the slot's worker is gone although it never gave the slot up,
    /// as after a panic.
    fn ended(&self) -> bool {
        matches!(self, Self::Running(worker) if worker.is_closed())
    }
}

/// What a worker keeps of the session it freed.
struct Quiet {
    carry: crate::session::QuietCarry,
    idle_since: tokio::time::Instant,
    /// The state last saved to `sessions.db`, so the next worker saves only a
    /// change.
    saved: Option<crate::store::Durable>,
    /// The session has no summarizer, so its worker follows the runner's
    /// run-end events ([`QUIET_AFTER_RUN_END`]).
    subagent: bool,
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Drain opt-in mc.db lock measurements for a scenario.
    #[cfg(feature = "context-db-timing")]
    pub fn take_context_lock_samples(&self) -> Vec<crate::context_db::timing::Sample> {
        self.inner
            .db
            .as_ref()
            .map(|db| db.take_lock_samples())
            .unwrap_or_default()
    }

    /// A module whose move journal lives in memory and holds nothing, and
    /// that serves no moves.
    pub fn new(
        client: C,
        config: impl Into<Config>,
        db: Option<ContextDb>,
        store: Option<Store>,
    ) -> Self {
        Self::with_journal(
            client,
            config,
            db,
            store,
            Arc::new(crate::agent_data::Journal::in_memory()),
            false,
        )
    }

    /// A module that serves no session a move in `journal` holds. The
    /// journal is read before this is called, so its gate holds from the
    /// first request on, whether or not `agent_data` is set. `agent_data`
    /// says whether this module serves moves ([`crate::agent_data::switch`]).
    pub fn with_journal(
        client: C,
        config: impl Into<Config>,
        db: Option<ContextDb>,
        store: Option<Store>,
        journal: Arc<crate::agent_data::Journal>,
        agent_data: bool,
    ) -> Self {
        Self::build_with_journal(client, config, db, store, journal, agent_data, false)
            .expect("non-serving construction does not refuse startup")
    }

    pub fn with_journal_for_start(
        client: C,
        config: impl Into<Config>,
        db: ContextDb,
        store: Store,
        journal: Arc<crate::agent_data::Journal>,
        agent_data: bool,
    ) -> Result<Self, mc_db::startup_error::StartupError> {
        Self::build_with_journal(
            client,
            config,
            Some(db),
            Some(store),
            journal,
            agent_data,
            true,
        )
    }

    fn build_with_journal(
        client: C,
        config: impl Into<Config>,
        db: Option<ContextDb>,
        mut store: Option<Store>,
        journal: Arc<crate::agent_data::Journal>,
        agent_data: bool,
        starting: bool,
    ) -> Result<Self, mc_db::startup_error::StartupError> {
        use mc_db::startup_error::{StartupError, StoreFile};
        if let Some(db) = &db {
            if let Err(error) = db.with_connection(|conn| journal.gate().load_local_moves(conn)) {
                tracing::warn!(%error, "ck-mc: could not read local move fences at startup");
            }
            match db
                .with_connection(|conn| crate::import::run::recover(conn, store.as_ref(), &journal))
            {
                Ok(failures) => {
                    for failure in failures {
                        tracing::warn!(reason = %failure.message, "ck-mc: legacy chat import remains unfinished at startup");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "ck-mc: could not recover legacy chat imports at startup")
                }
            }
            // Which chats an earlier module process left a first turn in
            // flight for, read once before any session is set up, so a
            // Setup only looks its own chat up.
            crate::summary::follow::read_at_start(db);
            if starting {
                // Load the last startup holds before the app reader opens
                // its background connections to the stores.
                if let Err(error) = Self::load_closed_chats(db, &journal) {
                    if matches!(error, StartupError::Other(_)) {
                        tracing::error!(%error, "ck-mc: retire: the module does not serve");
                    }
                    return Err(error);
                }
            }
            // From here on nothing that the stores hold can end the start.
            db.opened_for_good()
                .map_err(|error| StoreFile::Context.sqlite(error, |error| error.to_string()))?;
        }
        if let Some(store) = &store {
            store
                .opened_for_good()
                .map_err(|error| StoreFile::Sessions.sqlite(error, |error| error.to_string()))?;
        }
        // A worker that was running when a move took its chat must not save
        // over what the mover wrote: every session save asks the gate.
        if let Some(store) = &store {
            let gate = Arc::clone(journal.gate());
            store.set_save_fence(Box::new(move |key| gate.save_allowed(key)));
        }
        let client = Arc::new(client);
        // Every embedding provider these settings resolve to calls Synapse
        // through this client, and the lane each one uses is chosen once for
        // the process ([`crate::embedding::synapse`]).
        let mut config: Config = config.into();
        config.link_synapse(&crate::embedding::synapse::Link::over(Arc::clone(&client)));
        let config = Arc::new(config);
        let session_projects = Arc::new(Mutex::new(HashMap::new()));
        let packs = Arc::new(crate::memory_profile::Loader::default());
        let context_read = crate::context_read::ContextRead::new(
            db.as_ref().map(|d| d.path.clone()),
            store.as_ref().map(|s| s.path.clone()),
            config.clone(),
            session_projects.clone(),
            journal.gate().clone(),
            packs.clone(),
        );
        let sharing = Arc::default();
        let app_read = crate::app_read::AppRead::with_message_index(
            store.as_ref().map(|s| s.path.clone()),
            db.as_ref().map(|d| d.path.clone()),
            db.as_ref().map(|d| d.message_index.clone()),
            Arc::clone(&sharing),
            Arc::clone(&packs),
        );
        // An agent-data move or restore clears the `sessions.db` rows of the
        // sessions it installs, so until their first Setup only the move
        // journal names them; the app reads load every other session they
        // know from `sessions.db`.
        for key in journal.installed_sessions() {
            app_read.installed(&key);
        }
        let search = db.as_ref().map(|db| {
            crate::search::background::Background::new_observed(
                client.clone(),
                db.path.clone(),
                db.message_index.clone(),
                db.diagnostics.clone(),
            )
        });
        let dreamer = db.as_ref().map(|_| {
            // A project's dreamer run embeds text with the provider the
            // person's settings configure for its folder, read when the run
            // starts, and acts only under its owner's role lease, which it
            // asks Entorhinal for through the module's client.
            let settings = config.clone();
            let mural_settings = config.clone();
            let keeper_settings = config.clone();
            Arc::new(
                crate::dreamer::engine::Engine::for_process(crate::dreamer::tasks())
                    .with_embedding(Arc::new(move |root: &str| {
                        settings.resolve(Some(root), "", 0).embedding
                    }))
                    .with_mural_enabled(Arc::new(move |root, project| {
                        mural_settings
                            .resolve_for_project(Some(root), Some(project), "", 0)
                            .mural_enabled
                    }))
                    .with_keeper_settings(move || keeper_settings.dreamer())
                    .with_leases(client.role_leases()),
            )
        });
        // The app reads hear of every change the module's writers make to
        // the rows they show, and read the settings and the dreamer's task
        // declarations from the module.
        if let Some(db) = &db {
            let notifier = app_read.notifier();
            db.notify(move |change| notifier.changed(change));
        }
        if let Some(store) = &mut store {
            store.notify_saves(app_read.clone());
        }
        app_read.attach(crate::app_read::sessions::Attachment {
            config: config.clone(),
            dreamer: dreamer.clone(),
            gate: journal.gate().clone(),
        });
        let dreamer_enabled = dreamer.is_some() && config.initial_dreamer_enabled();
        // A person's own projects follow the person's own settings, never the
        // managed ones, as their chats do.
        let app_dreamer = dreamer.as_ref().map(|engine| {
            let settings = config.clone();
            let mural_settings = config.clone();
            Arc::new(
                engine
                    .for_personal_projects()
                    .with_embedding(Arc::new(move |root| {
                        settings.resolve_personal(Some(root), "", 0).embedding
                    }))
                    .with_mural_enabled(Arc::new(move |root, _| {
                        mural_settings
                            .resolve_personal(Some(root), "", 0)
                            .mural_enabled
                    })),
            )
        });
        let personal_background = Arc::new(db.as_ref().map_or_else(Default::default, |db| {
            db.with_connection(|conn| crate::personal::Background::load(conn))
        }));
        let (stretch_lifetime, stretch_live) = watch::channel(());
        let module = Self {
            inner: Arc::new(Inner {
                app_read,
                context_read,
                client,
                search,
                config,
                db: db.map(Arc::new),
                store: store.map(Arc::new),
                pending_delete: Default::default(),
                project_leftovers_apply: Default::default(),
                project_leftovers_wake: Default::default(),
                journal,
                workers: Mutex::new(HashMap::new()),
                set_up: Mutex::new(HashMap::new()),
                app_summary_waits: app_waits::Summaries::default(),
                setup_count: AtomicUsize::new(0),
                old_database_unreadable: std::sync::OnceLock::new(),
                given_up: Default::default(),
                refused_reads: Default::default(),
                summaries_running: Mutex::new(0),
                stretch_queue: Arc::default(),
                #[cfg(not(test))]
                stretch_clock: schedule::Clock::new(now_ms),
                #[cfg(test)]
                stretch_clock: schedule::Clock::with_tokio(now_ms()),
                stretch_live,
                runs: Arc::default(),
                stop_sessions: Arc::default(),
                agent_data: crate::agent_data::Service::new(agent_data),
                session_projects,
                project_checks: Default::default(),
                active_projects: Mutex::new(HashMap::new()),
                upkeep_wake: upkeep::WakeProjects::default(),
                app_dreamer,
                dreamer,
                personal_activity: Mutex::default(),
                personal_background,
                dreamer_folders: Mutex::default(),
                labs: Arc::default(),
                dreamer_enabled: AtomicBool::new(dreamer_enabled),
                sharing,
                #[cfg(feature = "memory-replica")]
                replica_health: std::sync::OnceLock::new(),
                legacy_wake: Arc::default(),
                docs_notices: std::sync::OnceLock::new(),
                attribution_events: std::sync::OnceLock::new(),
                session_folders: Mutex::new(HashMap::new()),
                entorhinal_watch: Arc::default(),
                pack_activation_wake: Arc::default(),
                harness_switch: Default::default(),
                packs,
                pack_follow: Default::default(),
                #[cfg(test)]
                workspace_reads: Mutex::default(),
                #[cfg(test)]
                worker_passes: AtomicUsize::new(0),
                #[cfg(test)]
                jobs_unread: AtomicUsize::new(0),
                #[cfg(test)]
                wrapup_retries_run: Mutex::new(Vec::new()),
                #[cfg(test)]
                worker_stretches_quiet: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                before_worker_save: Mutex::default(),
            }),
            stretch_lifetime: Some(Arc::new(stretch_lifetime)),
        };
        // `context.recent` reads a session's transcript index, which only
        // its worker holds. Weak, so the read service, which the module
        // owns, never keeps the module alive.
        let own = Arc::downgrade(&module.inner);
        module
            .inner
            .context_read
            .serve_recent(Box::new(move |recent| {
                let inner = own.upgrade();
                Box::pin(async move {
                    match inner {
                        Some(inner) => {
                            Module {
                                inner,
                                stretch_lifetime: None,
                            }
                            .recent(recent)
                            .await
                        }
                        None => Err(crate::context_read::transcript_pending()),
                    }
                })
            }));
        let own = Arc::downgrade(&module.inner);
        module
            .inner
            .app_read
            .on_whole_wanted(Box::new(move |session: &SessionRef| {
                let Some(inner) = own.upgrade() else { return };
                let Ok(workers) = inner.workers.lock() else {
                    return;
                };
                if let Some(Slot::Running(worker)) = workers.get(session) {
                    let _ = worker.send(Job::AppCheckpoint { flush: None });
                }
            }));
        Ok(module)
    }

    pub(crate) fn health(&self, bus: Option<&crate::bus::Bus>) -> subc_client_rs::HealthReport {
        let (bus_connected, bus_unreachable) = bus.map(crate::bus::Bus::health).unwrap_or_default();
        let mut report = crate::health::Health {
            context_found_version: self.inner.db.as_ref().map(|db| db.found_schema_version),
            sessions_found_version: self
                .inner
                .store
                .as_ref()
                .map(|store| store.found_schema_version),
            session_count: self.inner.setup_count.load(Ordering::Relaxed),
            refused_reads: self
                .inner
                .refused_reads
                .over(std::time::Duration::from_secs(10 * 60)),
            dreamer_enabled: self.inner.dreamer_enabled.load(Ordering::Relaxed),
            bus_connected,
            bus_unreachable,
            sharing: self.inner.sharing.get(),
            settings_source: self.inner.config.settings_source(),
            join_history_conflict: self
                .inner
                .db
                .as_ref()
                .and_then(|db| db.join_history.conflict()),
            #[cfg(feature = "memory-replica")]
            replica: self.inner.replica_health.get().cloned(),
        }
        .report();
        if self.old_database_is_unreadable() {
            crate::health::name_unreadable_old_database(&mut report);
        }
        report
    }

    /// Looked at once per process, and again only while it can't be read, so
    /// that the line goes when the person has repaired or removed the file.
    fn old_database_is_unreadable(&self) -> bool {
        let Some(db) = self.inner.db.as_ref() else {
            return false;
        };
        let look = || crate::context_store_startup::old_database_is_unreadable(&db.path);
        let mut first = false;
        let at_first = *self.inner.old_database_unreadable.get_or_init(|| {
            first = true;
            look()
        });
        at_first && (first || look())
    }

    /// Where the module's settings come from.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// The module's `mc.db`, when it has one.
    pub(crate) fn store_db(&self) -> Option<&ContextDb> {
        self.inner.db.as_deref()
    }

    /// Where `mc.db` and `sessions.db` live, for work that opens its
    /// own connections to them instead of using the ones that serve chats.
    pub(crate) fn store_paths(&self) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        Some((
            self.inner.db.as_ref()?.path.clone(),
            self.inner.store.as_ref()?.path.clone(),
        ))
    }

    pub(crate) fn import_context(&self) -> Option<Arc<ContextDb>> {
        self.inner.db.clone()
    }

    pub(crate) fn personal_background(&self) -> Arc<crate::personal::Background> {
        self.inner.personal_background.clone()
    }

    pub(crate) fn app_move_store(&self) -> Option<Arc<Store>> {
        self.inner.store.clone()
    }

    /// The module's settings, for a mover running off the request path.
    pub(crate) fn settings(&self) -> Arc<Config> {
        Arc::clone(&self.inner.config)
    }

    /// The store that serves chats, for a test that writes as a worker does.
    #[cfg(test)]
    pub(crate) fn serving_store(&self) -> Option<Arc<Store>> {
        self.inner.store.clone()
    }

    /// The runner client, for calls a service makes on a chat's routes.
    pub(crate) fn runner_client(&self) -> &C {
        &self.inner.client
    }

    /// Refuse a session a move holds, before any job is queued for it.
    fn admit(&self, session: &SessionRef) -> Result<(), ModuleError> {
        self.inner
            .journal
            .gate()
            .check(session)
            .map_err(ModuleError::Gated)
    }

    /// `key`'s worker slot, creating its worker when it has none. A new
    /// worker is made only after the gate is read here, under the worker-map
    /// lock the caller holds: a call admitted before a move took its hold
    /// would otherwise make a worker after the move's last collection of
    /// workers, and that worker would outlive the move. With nothing held
    /// the read is one atomic load. An existing slot is returned as it is;
    /// its jobs meet the gate in the worker. The slot of a worker that a
    /// panic ended is made anew: no job would ever leave its queue.
    fn worker_slot<'w>(
        &self,
        workers: &'w mut HashMap<SessionRef, Slot>,
        key: &SessionRef,
    ) -> Result<&'w mut Slot, crate::agent_data::gate::Gated> {
        if workers.get(key).is_some_and(Slot::ended) {
            workers.remove(key);
        }
        match workers.entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(slot) => Ok(slot.into_mut()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                self.inner.journal.gate().check(key)?;
                Ok(slot.insert(self.spawn_worker(key.clone())))
            }
        }
    }

    /// Forget a session's Setup data when it is dropped or moved away, or
    /// when the transcript and view kept while idle (its quiet carry) expire.
    /// Hold the Setup and worker locks so this cannot clear anything a newer
    /// Setup just registered.
    fn forget_setup(
        inner: &Inner<C>,
        set_up: &mut HashMap<SessionRef, SetUp>,
        session: &SessionRef,
        cause: SessionDrop<'_>,
    ) {
        let mut folders = inner.session_folders.lock().expect("session folders");
        if matches!(cause, SessionDrop::LocalMove) {
            set_up.retain(|key, _| !cause.matches(key, session));
            folders.retain(|key, _| !cause.matches(key, session));
        } else {
            set_up.remove(session);
            folders.remove(session);
        }
        drop(folders);
        inner.setup_count.store(set_up.len(), Ordering::Relaxed);
        let mut projects = inner.session_projects.lock().expect("session projects");
        if matches!(cause, SessionDrop::LocalMove | SessionDrop::Replaced(_)) {
            projects.retain(|key, _| {
                !(key.harness == session.harness && key.session == session.session)
            });
        } else {
            projects.remove(session);
        }
    }

    /// The module's `mc.db`, for tests that watch its writers.
    #[cfg(test)]
    pub(crate) fn context_store(&self) -> Option<&Arc<ContextDb>> {
        self.inner.db.as_ref()
    }

    /// Queue `job` on the session's worker, starting it again when the
    /// session went quiet.
    fn send(&self, session: &SessionRef, job: Job) -> Result<(), ModuleError> {
        let mut workers = self.inner.workers.lock().expect("worker map");
        let slot = workers
            .get_mut(session)
            .ok_or(ModuleError::UnknownSession)?;
        self.running(slot, session)
            .map_err(ModuleError::Gated)?
            .send(job)
            .map_err(|_| ModuleError::Stopped)
    }

    /// Queue `job` only on a worker that runs: a quiet session has nothing in
    /// flight to ask about, wait for or let go of, and is answered as one
    /// with no worker.
    fn send_running(&self, session: &SessionRef, job: Job) -> Result<(), ModuleError> {
        match self.inner.workers.lock().expect("worker map").get(session) {
            Some(Slot::Running(worker)) => worker.send(job).map_err(|_| ModuleError::Stopped),
            Some(Slot::Quiet(_)) | None => Err(ModuleError::UnknownSession),
        }
    }

    /// A barrier on the session's worker, answered once it handled every job
    /// queued before. A quiet session's worker stopped with its queue empty,
    /// so its barrier is passed at once.
    fn barrier(&self, session: &SessionRef) -> Result<oneshot::Receiver<()>, ModuleError> {
        let (reply, answer) = oneshot::channel();
        match self.inner.workers.lock().expect("worker map").get(session) {
            Some(Slot::Running(worker)) => worker
                .send(Job::Idle(reply))
                .map_err(|_| ModuleError::Stopped)?,
            Some(Slot::Quiet(_)) => {
                let _ = reply.send(());
            }
            None => return Err(ModuleError::UnknownSession),
        }
        Ok(answer)
    }

    /// The sender of the worker in `slot`, `key`'s, started again from what
    /// it kept when the session went quiet, or anew when a panic ended it.
    /// Called under the `workers` lock.
    fn running(
        &self,
        slot: &mut Slot,
        key: &SessionRef,
    ) -> Result<mpsc::UnboundedSender<Job>, crate::agent_data::Gated> {
        let gate = self.inner.journal.gate();
        if slot.ended() {
            gate.check(key)?;
            *slot = self.spawn_worker(key.clone());
        }
        if let Slot::Running(worker) = slot {
            return Ok(worker.jobs.clone());
        }
        // A quiet slot is not a live worker at claim time. Do not wake it
        // behind an import that now owns its rows.
        if gate.import_held(&key.harness, &key.session) {
            gate.check(key)?;
        }
        let (jobs, receiver) = mpsc::unbounded_channel();
        let Slot::Quiet(quiet) = std::mem::replace(slot, Slot::Running(jobs.clone().into())) else {
            unreachable!("a running slot returned above");
        };
        self.run_worker(key.clone(), &jobs, receiver, Some(*quiet));
        Ok(jobs)
    }

    /// A new session's place: a worker that has no session yet.
    fn spawn_worker(&self, key: SessionRef) -> Slot {
        let (jobs, receiver) = mpsc::unbounded_channel::<Job>();
        self.run_worker(key, &jobs, receiver, None);
        Slot::Running(jobs.into())
    }

    /// Run `key`'s jobs from `receiver` on a task of their own, picking the
    /// session up from what its last worker kept (`quiet`) if it went quiet.
    /// After [`QUIET_AFTER`] without a job the worker frees the session and
    /// stops ([`free_quiet`]); a job that needs the session resumes what was
    /// freed before it runs ([`Session::resume_quiet`]).
    fn run_worker(
        &self,
        key: SessionRef,
        jobs: &mpsc::UnboundedSender<Job>,
        mut receiver: mpsc::UnboundedReceiver<Job>,
        quiet: Option<Quiet>,
    ) {
        let inner = Arc::clone(&self.inner);
        // Weak, so the worker's own handle never keeps it alive.
        let own = jobs.downgrade();
        // The kind of the job the worker runs, for the line that says which
        // one panicked.
        let running = Arc::new(Mutex::new("start"));
        let watched = (
            Arc::clone(&inner),
            key.clone(),
            own.clone(),
            running.clone(),
        );
        let worker = async move {
            let held_key = key.clone();
            let mut search_guard = inner
                .search
                .as_ref()
                .map(|search| search.session_guard(key));
            let mut session: Option<Session> = None;
            let mut stretches = stretch_worker::Worker::default();
            let mut recent_restore_pending = false;
            let (mut carry, mut saved, mut subagent) = match quiet {
                Some(quiet) => (Some(quiet.carry), quiet.saved, quiet.subagent),
                None => (None, None, false),
            };
            let mut retry_save = false;
            // Jobs a move held, in the order they arrived, and the jobs to
            // run before the queue's next one once it no longer holds them.
            let mut held: VecDeque<Job> = VecDeque::new();
            let mut ready: VecDeque<Job> = VecDeque::new();
            // Setups and notices that wait for a saved state or summaries that
            // could not be read, in the order they arrived.
            let mut unread: VecDeque<Job> = VecDeque::new();
            let mut read_again = saved_state::Again::default();
            let mut fork_waiting: Option<fork::Waiting> = None;
            // Every session withdraws pending tool-result sends at run end.
            // Only a session without a summarizer is then freed sooner.
            let run_end = inner.client.run_ends().map(|ends| {
                let own = own.clone();
                ends.on_end(&held_key, move || {
                    if let Some(jobs) = own.upgrade() {
                        let _ = jobs.send(Job::RunEnded);
                    }
                })
            });
            let mut run_ended = false;
            // When each recent job started, so a slow tool call can name the
            // jobs it waited behind.
            let mut jobs_run = crate::tool_timing::WorkerJobs::default();
            let mut idle_since = None;
            // When the worker last ran out of jobs other than stretch-text
            // work: writing a text is not session activity, so it never
            // moves the quiet time.
            let mut quiet_from = None;
            let mut wrapup_timer = wrapup_timer::Timer::default();
            let mut summary_work = SummaryWork::new();
            let mut route_wait = None;
            let mut summary_stopped = false;
            loop {
                #[cfg(test)]
                inner.worker_passes.fetch_add(1, Ordering::Relaxed);
                if let Some(saved_state::GivenUp { damaged }) = read_again.take_given_up() {
                    let ended = saved_state::end_waiting(&mut unread, damaged);
                    if ended > 0 {
                        tracing::error!(
                            runner = %held_key.runner,
                            harness = %held_key.harness,
                            session = %held_key.session,
                            job_count = %ended,
                            %damaged,
                            "ck-mc: session: its stores still can't be read, so what waited for them is dropped; the runner's next notice asks it for a new Setup"
                        );
                        if session.as_ref().is_some_and(Session::compacting) {
                            if retry_save {
                                retry_checkpoint(session.as_mut(), &mut saved);
                            }
                            // The next Setup starts from the stores.
                            session = None;
                            saved = None;
                            retry_save = false;
                            recent_restore_pending = false;
                            summary_stopped = false;
                            stretches = Default::default();
                        }
                        saved_state::forget_setup(&inner, &held_key, &mut receiver, &mut ready);
                    }
                }
                #[cfg(test)]
                inner.jobs_unread.store(unread.len(), Ordering::Relaxed);
                if session.as_mut().is_some_and(Session::take_stretch_check) {
                    if session.as_ref().is_some_and(Session::personal) {
                        stretches.published();
                    } else {
                        stretches.request();
                    }
                }
                let retry = session.as_ref().and_then(Session::wrapup_retry_deadline);
                wrapup_timer.set(retry);
                summary_route_retry::mirror(
                    &inner,
                    &held_key,
                    &own,
                    &session,
                    &carry,
                    &mut route_wait,
                );
                let job = match ready.pop_front() {
                    Some(job) => job,
                    None => {
                        let now = tokio::time::Instant::now();
                        let idle_at = *idle_since.get_or_insert(now);
                        // The quiet time counts from when the worker ran out
                        // of jobs, or from the run-end event if that came later.
                        let quiet_after = if subagent && run_ended {
                            QUIET_AFTER_RUN_END
                        } else {
                            QUIET_AFTER
                        };
                        let quiet_at = *quiet_from.get_or_insert(now) + quiet_after;
                        // Past the quiet time, a text write still in flight
                        // holds the session until it ends and is stored; the
                        // write's own run limit bounds that. Wait for its end
                        // or for a job, never for a time already past.
                        let finishing_write = quiet_at <= now && stretches.in_flight();
                        if finishing_write
                            && !stretches.is_quiet()
                            && session.as_ref().is_some_and(Session::personal)
                        {
                            // Hold the worker only for the result, not for any
                            // permission earned while the app was answering.
                            stretches.go_quiet();
                            #[cfg(test)]
                            inner.worker_stretches_quiet.store(true, Ordering::Relaxed);
                        }
                        let time_to_rest = if retry.is_some() {
                            !stretches.is_quiet()
                        } else {
                            !finishing_write
                        };
                        let read_again_at = read_again.due(!unread.is_empty());
                        let fork_at = fork_waiting.as_ref().map(|waiting| waiting.next);
                        let read_at = read_again_at.into_iter().chain(fork_at).min();
                        // Biased, so a job that is waiting always runs before
                        // the session is freed.
                        tokio::select! {
                            biased;
                            job = receiver.recv() => match job {
                                Some(job) => job,
                                None => break,
                            },
                            event = stretches.next() => Job::Stretch(event),
                            deadline = wrapup_timer.next() => Job::WrapupRetry(deadline),
                            () = tokio::time::sleep_until(read_at.unwrap_or(now)), if read_at.is_some() => {
                                if let Some(waiting) = fork_waiting.as_ref().filter(|waiting| waiting.next <= tokio::time::Instant::now()) {
                                    ready.push_back(waiting.job());
                                    continue;
                                }
                                read_again.tried();
                                match saved_state::readable(&inner, &held_key, session.as_mut()) {
                                    Ok(()) => ready.extend(unread.drain(..)),
                                    Err(fault) => read_again.failed(fault.damaged),
                                }
                                continue;
                            }
                            () = tokio::time::sleep_until(quiet_at), if time_to_rest && fork_waiting.is_none() => {
                                // No further text write starts once the
                                // quiet time has passed.
                                stretches.go_quiet();
                                #[cfg(test)]
                                inner.worker_stretches_quiet.store(true, Ordering::Relaxed);
                                if retry.is_some() || stretches.in_flight() {
                                    continue;
                                }
                                if retry_save && held.is_empty() && unread.is_empty() {
                                    retry_save = !retry_checkpoint(session.as_mut(), &mut saved);
                                }
                                let freed = fork_waiting.is_none() && held.is_empty()
                                    && unread.is_empty()
                                    && !retry_save
                                    // Keep the run-end watch until it can withdraw the send,
                                    // but never keep the worker past the send's own expiry.
                                    && (run_ended || run_end.is_none() || !session.as_ref().is_some_and(Session::has_unexpired_ride_sends))
                                    && free_quiet(
                                        &inner,
                                        &held_key,
                                        &own,
                                        &mut receiver,
                                        &mut session,
                                        &mut carry,
                                        &mut search_guard,
                                        Freed {
                                            saved: &saved,
                                            subagent,
                                            quiet_for: quiet_after,
                                            idle_since: idle_at,
                                        },
                                        &mut ready,
                                    );
                                if freed {
                                    break;
                                }
                                // Not now: try again after another quiet time.
                                quiet_from = Some(tokio::time::Instant::now());
                                continue;
                            }
                        }
                    }
                };
                let mut job = match job {
                    Job::SummaryLab { from, until, reply } => {
                        // A lab run only reads the session's inputs. It is answered
                        // before the steps every other job starts with, so that it
                        // does not schedule a super-summary write, reload a session
                        // that was unloaded while idle (its quiet carry), or restart
                        // the idle clock that decides when a session is unloaded.
                        let input = match session.as_ref().filter(|session| session.compacting()) {
                            Some(session)
                                if !crate::personal::way(
                                    session.personal(),
                                    crate::personal::Work::SummaryLab,
                                )
                                .agents() =>
                            {
                                Err("the summary lab cannot run in a personal chat".into())
                            }
                            Some(session) if inner.journal.gate().check(&held_key).is_ok() => {
                                let (root, model, usable) = session.config_inputs_for(None);
                                let settings = inner.config.resolve_for_project(
                                    root,
                                    session.config_project_id(),
                                    &model,
                                    usable,
                                );
                                Ok(session.summary_lab_input(&settings, from, until))
                            }
                            Some(_) => Err("the session is being moved".into()),
                            None => Err("the worker does not hold a compacting session".into()),
                        };
                        let _ = reply.send(input);
                        continue;
                    }
                    job => job,
                };
                if !matches!(
                    job,
                    Job::Stretch(_)
                        | Job::WrapupRetry(..)
                        | Job::RetrySummaryRoutes(_)
                        | Job::ProjectPack(..)
                        | Job::RetractIdleSends(_)
                ) && (!matches!(job, Job::RunEnded) || subagent)
                {
                    quiet_from = None;
                    stretches.wake();
                    #[cfg(test)]
                    inner.worker_stretches_quiet.store(false, Ordering::Relaxed);
                }
                if !matches!(
                    job,
                    Job::RunEnded
                        | Job::RetractIdleSends(_)
                        | Job::StretchOrdinaryEnded
                        | Job::Stretch(_)
                        | Job::WrapupRetry(..)
                        | Job::RetrySummaryRoutes(_)
                        | Job::ProjectPack(..)
                ) {
                    idle_since = None;
                }
                let taken = std::time::Instant::now();
                jobs_run.started(job_kind(&job), taken);
                *running.lock().expect("running job") = job_kind(&job);
                if let Job::Tool { timing, .. } = &mut job {
                    timing.mark_at("queue", taken);
                }
                #[cfg(test)]
                worker_gate_for_test::before_check(&held_key).await;
                let worker_gate = inner.journal.gate().check(&held_key);
                #[cfg(test)]
                worker_gate_for_test::decided(&held_key, worker_gate.is_err());
                let mut job = match worker_gate {
                    Err(_) if matches!(&job, Job::Stretch(_) | Job::StretchOrdinaryEnded) => {
                        stretches.pause_for_move();
                        continue;
                    }
                    Err(gated) => match hold(job, &gated, &mut held, &held_key) {
                        Some(job) => job,
                        None => continue,
                    },
                    Ok(()) if !held.is_empty() => {
                        // The move let the session go: what it held runs
                        // first, in order, then this job and the rest.
                        tracing::info!(
                            runner = %held_key.runner,
                            harness = %held_key.harness,
                            session = %held_key.session,
                            job_count = %held.len(),
                            "ck-mc: session: running jobs held during a move"
                        );
                        let rest = std::mem::take(&mut ready);
                        ready.extend(held.drain(..));
                        ready.push_back(job);
                        ready.extend(rest);
                        continue;
                    }
                    Ok(()) => job,
                };
                if let Job::RetrySummaryRoutes(hint) = &job {
                    if !hint.can_dispatch(&inner, &held_key, &session, &carry) {
                        continue;
                    }
                }
                // A pack answer changes only which memory categories the chat may
                // save and what apps show about its pack.
                // Leave the runner's current request edits alone. Pending
                // summaries still wait for an ordinary compaction pass.
                if let Job::ProjectPack(read, outcome) = job {
                    let changed = match (&mut session, &mut carry) {
                        (Some(session), _) => session.follow_project_pack(read, &outcome),
                        (_, Some(carry)) => carry.follow_project_pack(read, &outcome),
                        _ => false,
                    };
                    if changed {
                        let projection = match (&session, &carry) {
                            (Some(session), _) => session.app_pack_projection(),
                            (_, Some(carry)) => carry.app_pack_projection(),
                            _ => None,
                        };
                        if let Some(projection) = projection {
                            inner
                                .app_read
                                .pack_projection(&held_key, projection.clone());
                        }
                        if let Some(project) = &outcome.project_id {
                            inner
                                .app_read
                                .notifier()
                                .changed(crate::app_read::Change::project_memories(project));
                        }
                    }
                    drop(outcome);
                    inner.packs.trim();
                    continue;
                }
                // The session's own activity after its run ended: it is in use
                // again, and waits its whole quiet time.
                if matches!(
                    &job,
                    Job::Setup(..)
                        | Job::Notice(_)
                        | Job::Ride(..)
                        | Job::Tool { .. }
                        | Job::PreUser { .. }
                        | Job::Command { .. }
                        | Job::SwitchWrapup(_)
                ) {
                    run_ended = false;
                }
                // A quiet session is resumed before a job that works on it.
                // The jobs that only ask about work in flight, and a
                // workspace answer, need nothing of it; the carry answers
                // `pre_user` as the resumed session would.
                let needs_session = !matches!(
                    &job,
                    Job::Idle(_)
                        | Job::Busy(_)
                        | Job::Resume
                        | Job::Park { .. }
                        | Job::Discard { .. }
                        | Job::AppCheckpoint { .. }
                        | Job::Workspace { .. }
                        | Job::PreUser { .. }
                        | Job::Stretch(_)
                        | Job::StretchOrdinaryEnded
                );
                if let Some(quiet) = carry.take_if(|_| needs_session) {
                    let resumed = resume(&inner, &held_key, quiet).await;
                    if !matches!(&job, Job::RetrySummaryRoutes(_))
                        && resumed.supports_stretch_writes()
                        && !resumed.personal()
                    {
                        stretches.request();
                    }
                    session = Some(resumed);
                    if let Job::Tool { timing, .. } = &mut job {
                        timing.mark("resume");
                    }
                }
                // Nothing runs on a saved state or summaries that could not be
                // read: each such job tries the read first. Setups and notices
                // wait for it, in order; then they run before this job.
                let on_summaries = matches!(
                    &job,
                    Job::Setup(..)
                        | Job::Notice(_)
                        | Job::Ride(..)
                        | Job::Tool { .. }
                        | Job::Command { .. }
                        | Job::SwitchWrapup(_)
                        | Job::ResumeWrapup { .. }
                        | Job::RetrySummaryRoutes(_)
                        | Job::SummaryFinished(..)
                        | Job::AccountWait(_)
                        | Job::OwnAppOpened { .. }
                );
                let starts = saved_state::needs(&job, session.as_ref(), !unread.is_empty());
                let mut stored = None;
                let mut without_state = false;
                let mut failed = None;
                if starts {
                    let waiting = !unread.is_empty();
                    match saved_state::read_for(&inner, &held_key, &job, waiting) {
                        Ok(read) => stored = Some(read),
                        Err(unreadable) => {
                            without_state = saved_state::needs_no_state(
                                &inner,
                                &held_key,
                                &job,
                                &unreadable,
                                waiting,
                            );
                            failed = (!without_state).then_some(unreadable.fault);
                        }
                    }
                }
                if on_summaries {
                    if let Some(session) = session.as_mut().filter(|held| held.compacting()) {
                        failed = session.ready_summaries().err();
                    }
                }
                if let Some(fault) = failed {
                    if let Job::Setup(_, _, _, _, _, done) = &mut job {
                        drop(done.take());
                    }
                    read_again.failed(fault.damaged);
                    let refused = saved_state::Refused::of(&inner, &held_key, fault.damaged);
                    hold_unread(job, &mut unread, refused);
                    continue;
                }
                if (starts || on_summaries) && !unread.is_empty() {
                    let rest = std::mem::take(&mut ready);
                    ready.extend(unread.drain(..));
                    ready.push_back(job);
                    ready.extend(rest);
                    continue;
                }
                // Restore before resolving settings: the first job without a
                // route uses the saved folder and project just like later jobs.
                let mut restored_from = None;
                if session.is_none()
                    && matches!(
                        &job,
                        Job::SwitchWrapup(_)
                            | Job::ResumeWrapup { .. }
                            | Job::Command { .. }
                            | Job::Recent { .. }
                    )
                {
                    if let Some(saved_state::Stored {
                        state: Some(durable),
                        summaries,
                    }) = stored.take()
                    {
                        inner.app_read.activate(&held_key).await;
                        if matches!(&job, Job::Command { .. }) {
                            restored_from = Some(durable.clone());
                        }
                        recent_restore_pending = matches!(&job, Job::Recent { .. });
                        let agent = durable
                            .setup_scope
                            .as_ref()
                            .and_then(|scope| scope.agent_id.clone());
                        let mut cold = Session::restore_cold(
                            &held_key,
                            durable,
                            summaries,
                            inner.db.clone(),
                            inner.store.clone(),
                        );
                        cold.personal_background = Some(inner.personal_background.clone());
                        project_packs::load_saved(&inner, agent.as_deref(), &mut cold);
                        cold.memory_context_not_read_yet();
                        inner.client.runner_scope(&held_key, cold.chat_scope());
                        session = Some(cold);
                    }
                }
                let mut settings: Settings = match (&job, &session) {
                    (
                        Job::Idle(_)
                        | Job::Busy(_)
                        | Job::RunEnded
                        | Job::RetractIdleSends(_)
                        | Job::Resume
                        | Job::Park { .. }
                        | Job::Discard { .. }
                        | Job::Recent { .. }
                        | Job::StretchOrdinaryEnded,
                        _,
                    ) => Settings::default(),
                    (Job::Setup(route, request, ..), _) => route_settings(
                        &inner.config,
                        route,
                        &format!("{}/{}", request.model.provider, request.model.model),
                        request
                            .context_window
                            .saturating_sub(request.output_reserve),
                    ),
                    (job, Some(session)) => {
                        let incoming = match job {
                            Job::Notice(notice) => Some(&notice.conditions),
                            Job::Ride(ride, _) => Some(&ride.conditions),
                            _ => None,
                        };
                        let (root, model_key, usable) = session.config_inputs_for(incoming);
                        let project = session.config_project_id();
                        if session.personal() {
                            inner.config.resolve_personal(root, &model_key, usable)
                        } else {
                            inner
                                .config
                                .resolve_for_project(root, project, &model_key, usable)
                        }
                    }
                    // The first tool call of a session that has no Setup: only
                    // the project's settings matter to its tools.
                    (Job::Tool { route, .. }, None) => route_settings(&inner.config, route, "", 0),
                    // A quiet session answering `pre_user` as it was freed.
                    (_, None) => match &carry {
                        Some(carry) => {
                            let (root, model_key, usable) = carry.config_inputs();
                            if carry.personal() {
                                inner.config.resolve_personal(root, &model_key, usable)
                            } else {
                                let project = carry.config_project_id();
                                inner
                                    .config
                                    .resolve_for_project(root, project, &model_key, usable)
                            }
                        }
                        None => Settings::default(),
                    },
                };
                if let Job::PreUser {
                    owner: Some(owner), ..
                } = &job
                {
                    settings = if owner.is_personal() {
                        let (root, model, usable) = session.as_ref().map_or_else(
                            || {
                                carry
                                    .as_ref()
                                    .map_or((None, String::new(), 0), |carry| carry.config_inputs())
                            },
                            Session::config_inputs,
                        );
                        inner.config.resolve_personal(root, &model, usable)
                    } else {
                        settings.with_spending_owner(owner.clone())
                    };
                }
                let settings = &settings;
                let mut wrapup_stop_reply = None;
                let mut wrapup_launch = None;
                let mut publication_settled = false;
                let mirror_app_wait = matches!(
                    &job,
                    Job::SummaryFinished(..)
                        | Job::AccountWait(_)
                        | Job::OwnAppOpened { .. }
                        | Job::Setup(..)
                        | Job::Notice(_)
                );
                if on_summaries
                    && !matches!(&job, Job::SummaryFinished(..) | Job::RetrySummaryRoutes(_))
                {
                    if let Some(session) = session.as_mut().filter(|s| s.has_pending_publication())
                    {
                        let publication = summary_work.publishing();
                        let continuation = session
                            .retry_summary_publication(
                                inner.client.as_ref(),
                                crate::summary::account_wait::now_ms(),
                            )
                            .await;
                        publication_settled = !session.has_pending_publication();
                        if publication_settled {
                            settle_summary(
                                &inner,
                                &own,
                                session,
                                settings,
                                continuation,
                                summary_work.published(publication.as_ref()),
                            )
                            .await;
                        }
                    }
                }
                let publish_app = !matches!(
                    &job,
                    Job::Idle(_)
                        | Job::Busy(_)
                        | Job::RunEnded
                        | Job::RetractIdleSends(_)
                        | Job::Resume
                        | Job::Park { .. }
                        | Job::Discard { .. }
                        | Job::PreUser { .. }
                        | Job::AppCheckpoint { .. }
                        | Job::Recent { .. }
                        | Job::Stretch(_)
                        | Job::StretchOrdinaryEnded
                );
                let search_setup = matches!(&job, Job::Setup(..));
                let refresh_search = search_setup || matches!(&job, Job::Notice(..));
                let app_checkpoint = matches!(&job, Job::Setup(..))
                    || (session.is_none() && matches!(&job, Job::Tool { .. }));
                // A quiet session's workspace answer changes nothing the apps
                // show, so its projection is neither hydrated nor published.
                if publish_app
                    && session.is_none()
                    && carry.is_none()
                    && !matches!(&job, Job::WrapupStop(..))
                {
                    // Hydrate before this worker can save a newer checkpoint;
                    // queued reads and deltas then share the same hydrated state.
                    inner.app_read.activate(&held_key).await;
                    if let Job::Tool { timing, .. } = &mut job {
                        timing.mark("activate");
                    }
                }
                if let Job::Setup(_, request, features, management, ..) = &job {
                    recent_restore_pending = false;
                    // Each Setup names the preset again.
                    subagent = !features.summarizer;
                    if *management != crate::management::Management::Nothing
                        && crate::catalog::Preset::parse(&request.preset)
                            .is_some_and(crate::catalog::Preset::clean_slate)
                    {
                        if let Some(search) = &inner.search {
                            search.context_writer().record_clean_slate(held_key.clone());
                        }
                    }
                }
                let may_unblock_stretch = matches!(
                    &job,
                    Job::Setup(..) | Job::Notice(_) | Job::Ride(..) | Job::SummaryFinished(..)
                );
                let payer_wake = matches!(
                    &job,
                    Job::Setup(_, _, _, crate::management::Management::Managed, ..)
                );
                let may_take_up_replies = payer_wake || matches!(&job, Job::Notice(_));
                if payer_wake {
                    if let Some(db) = &inner.db {
                        crate::summary::follow::release_payer_setup(db, &held_key).await;
                        crate::summary::stretch::write::store::release_payer_setup(
                            db,
                            &held_key.harness,
                            &held_key.session,
                            crate::summary::account_wait::now_ms(),
                        )
                        .await;
                    }
                }
                let mut retract_reply = None;
                let mut mark_reply = None;
                match job {
                    Job::Stretch(event) => {
                        if let Some(session) = &mut session {
                            stretches.handle(&inner, session, settings, event);
                        }
                        continue;
                    }
                    Job::StretchOrdinaryEnded => {
                        stretches.ordinary_changed();
                        continue;
                    }
                    Job::Resume => {
                        if inner.journal.gate().check(&held_key).is_ok() {
                            stretches
                                .resume_from_move(session.as_ref().is_some_and(Session::personal));
                        }
                        continue;
                    }
                    Job::RunEnded => {
                        // A later session job clears this flag, even if both
                        // jobs were queued while the worker was blocked.
                        run_ended = true;
                        if let Some(session) = &mut session {
                            let expired_keep = session.expire_legacy_keep();
                            if !session.retract_idle_sends(inner.client.as_ref()).await
                                && !expired_keep
                            {
                                continue;
                            }
                        } else {
                            continue;
                        }
                    }
                    Job::RetractIdleSends(reply) => {
                        if reply.is_closed() {
                            continue;
                        }
                        match &mut session {
                            Some(session) => {
                                if !session.retract_idle_sends(inner.client.as_ref()).await {
                                    continue;
                                }
                                retract_reply = Some(reply);
                            }
                            None => {
                                if let Some(store) = &inner.store {
                                    retract_cold_sends(store, inner.client.as_ref(), &held_key)
                                        .await;
                                }
                                let _ = reply.send(());
                                continue;
                            }
                        }
                    }
                    Job::SwitchWrapup(reply) => {
                        use crate::session::wrapup_switch::{SwitchWrapup, SwitchWrapupAnswer};
                        let answer = match &mut session {
                            None => SwitchWrapupAnswer::Unknown,
                            Some(session) => {
                                session.switch_bring_up(inner.client.as_ref()).await;
                                match session.switch_wrapup_start(settings) {
                                    Ok(done) => {
                                        if matches!(done, SwitchWrapup::NothingToDo { .. }) {
                                            // The caller asks nothing more after this answer.
                                            switch_view::hand_over(&inner, &own, session, settings)
                                                .await;
                                        } else if let Some(request) = session
                                            .payer_person_follow(settings, &inner.stop_sessions)
                                            .await
                                            .or_else(|| session.pending_wrapup_summary(settings))
                                        {
                                            start_summary(
                                                &inner,
                                                own.clone(),
                                                request,
                                                session,
                                                &mut summary_work,
                                            );
                                        }
                                        SwitchWrapupAnswer::Done(done)
                                    }
                                    Err(why) => {
                                        SwitchWrapupAnswer::Refused(why, session.suspended_reason())
                                    }
                                }
                            }
                        };
                        let _ = reply.send(answer);
                    }
                    Job::Command {
                        request,
                        personal_setup,
                        reply,
                    } => {
                        if personal_setup && !session.as_ref().is_some_and(Session::personal) {
                            let _ = reply.send(Err(crate::personal::setup_required()));
                            continue;
                        }
                        let read_only =
                            matches!(&request, crate::user_commands::Request::Preview(_));
                        let wrapup_run = matches!(
                            &request,
                            crate::user_commands::Request::Run(run) if run.id == "wrapup"
                        );
                        let cold_run = match (&request, &restored_from, session.as_mut()) {
                            (
                                crate::user_commands::Request::Run(run),
                                Some(saved),
                                Some(session),
                            ) if run.id == "wrapup" => {
                                session
                                    .cold_wrapup_command_run(
                                        inner.client.as_ref(),
                                        settings,
                                        run,
                                        saved,
                                    )
                                    .await
                            }
                            _ => None,
                        };
                        let result = match cold_run {
                            Some(reply) => crate::user_commands::run_reply_value(reply),
                            None => {
                                crate::user_commands::execute(
                                    session.as_mut(),
                                    inner.client.as_ref(),
                                    settings,
                                    request,
                                )
                                .await
                            }
                        };
                        let scheduled = wrapup_run
                            && result.as_ref().is_ok_and(|r| {
                                r.get("outcome").and_then(Value::as_str) == Some("scheduled")
                            });
                        let _ = reply.send(result);
                        if read_only && !publication_settled {
                            continue;
                        }
                        if scheduled {
                            if let Some(session) = &mut session {
                                if session.bring_up_pending_wrapup(inner.client.as_ref()).await
                                    && inner.journal.gate().check(&held_key).is_ok()
                                {
                                    if let Some(request) = session
                                        .payer_person_follow(settings, &inner.stop_sessions)
                                        .await
                                        .or_else(|| session.pending_wrapup_summary(settings))
                                    {
                                        start_summary(
                                            &inner,
                                            own.clone(),
                                            request,
                                            session,
                                            &mut summary_work,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Job::ResumeWrapup {
                        reply,
                        without_pack,
                    } => {
                        let mut resumed = crate::session::wrapup_retry::Resumed::Settled;
                        if let Some(session) = &mut session {
                            let gate = inner.journal.gate();
                            let now = crate::summary::account_wait::now_ms();
                            if !session.bring_up_pending_wrapup(inner.client.as_ref()).await {
                                resumed = session.wrapup_left_waiting(now);
                            } else if gate.check(&held_key).is_ok()
                                && !gate.switch_runs(&held_key.harness, &held_key.session)
                            {
                                // Only the chat's own memory pack tells which
                                // run is this chat's, and writes its summary.
                                // After a start its text isn't loaded yet.
                                if !project_packs::bring_text(&inner, session, &own).await
                                    && !without_pack
                                {
                                    resumed = session.wrapup_without_pack(now);
                                } else if let Some(work) =
                                    inner.stop_sessions.register_wrapup_retry(&held_key)
                                {
                                    // The run that the restart left in flight
                                    // may still end with an answer, also when
                                    // the state saved last says that the next
                                    // try is due later. No Setup comes for a
                                    // quiet chat, so it is taken up here.
                                    let request = session
                                        .resume_wrapup_follow(settings, &inner.stop_sessions)
                                        .or_else(|| session.resumed_wrapup_summary(settings, now));
                                    if let Some(request) = request {
                                        start_registered_summary(
                                            &inner,
                                            own.clone(),
                                            request,
                                            session,
                                            &mut summary_work,
                                            Some(work),
                                        );
                                    }
                                }
                            }
                        }
                        let _ = reply.send(resumed);
                    }
                    Job::Busy(reply) => {
                        let _ = reply.send(view_unconfirmed(session.as_ref()));
                        // A question changes nothing, so nothing is saved
                        // or published after it.
                        continue;
                    }
                    Job::Park { at, until } => {
                        // Wait only for a `prepare` still waiting for us; one
                        // that gave up dropped its end of `until` too.
                        let unconfirmed = view_unconfirmed(session.as_ref());
                        if at.send(unconfirmed).is_ok() {
                            if !unconfirmed && !inner.runs.running(&held_key) {
                                stretches.pause_for_move();
                            }
                            let _ = until.await;
                            if inner.journal.gate().check(&held_key).is_ok() {
                                stretches.resume_from_move(
                                    session.as_ref().is_some_and(Session::personal),
                                );
                            }
                        }
                        continue;
                    }
                    Job::Discard { cut, cause } => {
                        if cause == Some(Dropped::Retired) {
                            tracing::info!(
                                runner = %held_key.runner,
                                harness = %held_key.harness,
                                session = %held_key.session,
                                job_count = %held.len(),
                                "ck-mc: session: stopping the session's worker because its agent was retired and its data is deleted"
                            );
                        } else if let Some(cut) = cut {
                            let what = if cause == Some(Dropped::Replaced) {
                                "had its rows replaced by an installed snapshot"
                            } else {
                                "was released from this machine"
                            };
                            tracing::info!(
                                runner = %held_key.runner,
                                harness = %held_key.harness,
                                session = %held_key.session,
                                state = %what,
                                %cut,
                                job_count = %held.len(),
                                "ck-mc: session: discarding Setup, notice and summary jobs held during an agent-data cut"
                            );
                        }
                        break;
                    }
                    Job::AppCheckpoint { flush } => {
                        if let Some(session) = &mut session {
                            // A move that holds the chat owns its saved rows,
                            // which a whole projection replaces: the request
                            // then waits for the chat's next job.
                            if inner.app_read.asks_whole(&held_key)
                                && inner.journal.gate().check(&held_key).is_ok()
                            {
                                session.app_publish_update(&inner.app_read, false);
                            }
                            session.app_checkpoint_if_due(flush.is_some());
                        }
                        if let Some(reply) = flush {
                            let _ = reply.send(());
                        }
                    }
                    Job::WrapupRetry(deadline) => {
                        #[cfg(test)]
                        inner
                            .wrapup_retries_run
                            .lock()
                            .expect("wrap-up retries")
                            .push(held_key.clone());
                        if let Some(session) = &mut session {
                            if let Some(work) = inner.stop_sessions.register_wrapup_retry(&held_key)
                            {
                                wrapup_timer.delivered();
                                let now = crate::summary::account_wait::now_ms();
                                if session.fire_wrapup_publication_retry(deadline, now) {
                                    let publication = summary_work.publishing();
                                    let continuation = session
                                        .retry_summary_publication(inner.client.as_ref(), now)
                                        .await;
                                    if !session.has_pending_publication() {
                                        settle_summary(
                                            &inner,
                                            &own,
                                            session,
                                            settings,
                                            continuation,
                                            summary_work.published(publication.as_ref()),
                                        )
                                        .await;
                                    }
                                } else if let Some(request) =
                                    session.fire_wrapup_retry(settings, deadline, now)
                                {
                                    wrapup_launch = Some((request, work));
                                }
                            }
                        }
                    }
                    Job::RetrySummaryRoutes(hint) => {
                        let Some(launch) = session
                            .as_mut()
                            .and_then(|session| hint.prepare(&inner, &held_key, session, settings))
                        else {
                            continue;
                        };
                        wrapup_launch = launch;
                    }
                    Job::WrapupStop(mark, reply) => {
                        if let Some(session) = &mut session {
                            summary_stopped = session.stop_summary_route_retry();
                            session.stop_wrapup_retry();
                        } else if let (Some(store), Some(saved)) =
                            (&inner.store, stored.take().and_then(|stored| stored.state))
                        {
                            stop_saved_wrapup(store, &held_key, saved);
                        }
                        wrapup_stop_reply = Some((mark, reply));
                    }
                    Job::Setup(route, request, features, management, view_seen, mut done) => {
                        if route.personal() {
                            app_waits::opened(&inner, &held_key, true);
                        }
                        if let (Some(db), Some(project)) = (&inner.db, &route.project) {
                            if db
                                .with_connection(|conn| {
                                    crate::personal::projects::held(conn, &project.id)
                                })
                                .unwrap_or(false)
                            {
                                // Keep old project notes hidden while the registry
                                // confirms that this project now has an agent.
                                if !route.personal() {
                                    let _ = crate::personal::projects::recheck_on_managed_setup(
                                        db,
                                        &project.id,
                                    );
                                }
                                let (db, client, checks, project) = (
                                    db.clone(),
                                    inner.client.clone(),
                                    inner.project_checks.clone(),
                                    project.id.clone(),
                                );
                                tokio::spawn(async move {
                                    checks.refresh(&db, client.as_ref(), &project).await;
                                });
                            }
                        }
                        match &mut session {
                            // A session that so far only called tools starts
                            // afresh below, like any new one.
                            Some(existing) if existing.compacting() => {
                                fork_waiting = None;
                                existing.take_management(management);
                                existing.watch_setup_view(view_seen, &mut done);
                                project_packs::ensure(
                                    &inner,
                                    &route,
                                    existing,
                                    Some(features),
                                    &own,
                                )
                                .await;
                                existing
                                    .setup_with_wait(
                                        inner.client.as_ref(),
                                        settings,
                                        &route,
                                        &request,
                                        features,
                                        done,
                                    )
                                    .await;
                                let app_released = existing.release_own_app_wait(true);
                                if management != crate::management::Management::Nothing {
                                    crate::retire::record_setup(
                                        inner
                                            .search
                                            .as_ref()
                                            .map(|search| search.context_writer())
                                            .as_ref(),
                                        &route,
                                        existing,
                                    );
                                }
                                // Even if a tool call or app read loaded this session,
                                // Setup can still reattach an earlier process's
                                // summary run or resume one held by the payer.
                                if let Some(request) = existing
                                    .setup_follow(settings, &inner.stop_sessions)
                                    .await
                                    .or_else(|| existing.host_setup_summary(settings))
                                    .or_else(|| {
                                        app_released
                                            .then(|| existing.summary_due(settings))
                                            .flatten()
                                    })
                                {
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        existing,
                                        &mut summary_work,
                                    );
                                }
                            }
                            _ => {
                                let mut fresh =
                                    Session::new(&route, &request, features, inner.db.clone());
                                // Carry the tools-only chat's memory context into its
                                // first Setup in the same project.
                                if let Some(old) = session.as_ref().filter(|old| {
                                    old.config_project_id() == fresh.config_project_id()
                                }) {
                                    fresh.inherit_memory_context(old);
                                }
                                fresh.use_live_move_gate(Arc::clone(inner.journal.gate()));
                                fresh.personal_background = Some(inner.personal_background.clone());
                                fresh.set_store(inner.store.clone());
                                fresh.share_refused_reads(&inner.refused_reads);
                                let mut stored =
                                    stored.take().expect("a first Setup reads the stores");
                                let copying_fork = management.managed()
                                    && (session.is_none() || fork_waiting.is_some())
                                    && stored.state.is_none()
                                    && request.forked_from.is_some();
                                if let Some(db) = &inner.db {
                                    match fork_rows::clean(db, &held_key, stored.state.is_some()) {
                                        Ok(true) if stored.state.is_none() => {
                                            // The read before this job can have seen the staged rows.
                                            stored.summaries = None;
                                        }
                                        Err(error) if copying_fork => {
                                            tracing::debug!(session = %held_key.session, %error, "ck-mc: waiting to clear an interrupted fork copy");
                                            fork_waiting = Some(fork::Waiting::again(
                                                fork_waiting.take(),
                                                route,
                                                request,
                                                features,
                                                view_seen,
                                            ));
                                            continue;
                                        }
                                        _ => {}
                                    }
                                }
                                if fork_waiting.as_ref().is_some_and(fork::Waiting::expired) {
                                    tracing::warn!(session = %held_key.session, "ck-mc: fork copy did not finish within one hour; treating the fork as a new session");
                                } else if let Some(member) =
                                    request.forked_from.as_ref().filter(|_| copying_fork)
                                {
                                    match fork::copy(&inner, &route, member).await {
                                        Ok(state) => {
                                            stored.state = Some(state);
                                            if let Some(db) = &inner.db {
                                                stored.summaries = db
                                                    .readable_summaries(
                                                        &held_key.harness,
                                                        &held_key.session,
                                                    )
                                                    .ok();
                                            }
                                        }
                                        Err(fork::Error::New(reason)) => {
                                            tracing::info!(session = %held_key.session, %reason, "ck-mc: treating the fork as a new session")
                                        }
                                        Err(fork::Error::Wait(error)) => {
                                            tracing::debug!(session = %held_key.session, %error, "ck-mc: waiting to copy the fork's shared prefix");
                                            fork_waiting = Some(fork::Waiting::again(
                                                fork_waiting.take(),
                                                route,
                                                request,
                                                features,
                                                view_seen,
                                            ));
                                            continue;
                                        }
                                    }
                                }
                                fork_waiting = None;
                                if let Some(summaries) = stored.summaries {
                                    fresh.take_summaries(summaries);
                                }
                                match stored.state {
                                    Some(durable) => fresh.restore(durable),
                                    None => fresh.arrived_without_state(),
                                }
                                fresh.take_management(management);
                                fresh.watch_setup_view(view_seen, &mut done);
                                project_packs::ensure(
                                    &inner,
                                    &route,
                                    &mut fresh,
                                    Some(features),
                                    &own,
                                )
                                .await;
                                fresh
                                    .setup_with_wait(
                                        inner.client.as_ref(),
                                        settings,
                                        &route,
                                        &request,
                                        features,
                                        done,
                                    )
                                    .await;
                                if management != crate::management::Management::Nothing {
                                    crate::retire::record_setup(
                                        inner
                                            .search
                                            .as_ref()
                                            .map(|search| search.context_writer())
                                            .as_ref(),
                                        &route,
                                        &mut fresh,
                                    );
                                }
                                if fresh.supports_stretch_writes() && !fresh.personal() {
                                    stretches.request();
                                }
                                // A first turn an earlier module process sent for
                                // this session is followed now, before any pass
                                // could send its chunk again.
                                if let Some(request) = fresh
                                    .setup_follow(settings, &inner.stop_sessions)
                                    .await
                                    .or_else(|| fresh.host_setup_summary(settings))
                                {
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        &fresh,
                                        &mut summary_work,
                                    );
                                }
                                session = Some(fresh);
                            }
                        }
                    }
                    Job::Notice(notice) => {
                        if let Some(waiting) = &mut fork_waiting {
                            waiting.request.newest = notice.newest;
                            waiting.request.host_compacted_through = notice.host_compacted_through;
                            ready.push_back(waiting.job());
                            continue;
                        }
                        if let Some(session) = &mut session {
                            let app_released = if session.personal() {
                                app_waits::opened(&inner, &held_key, false);
                                session.release_own_app_wait(false)
                            } else {
                                false
                            };
                            if let Some(request) = session
                                .notice(inner.client.as_ref(), settings, notice)
                                .await
                                .or_else(|| {
                                    app_released
                                        .then(|| session.summary_due(settings))
                                        .flatten()
                                })
                            {
                                start_summary(
                                    &inner,
                                    own.clone(),
                                    request,
                                    session,
                                    &mut summary_work,
                                );
                            }
                        }
                    }
                    Job::SummaryFinished(result, counted, id) => {
                        let Ok(app) = summary_work.completed(id.as_ref()) else {
                            continue;
                        };
                        let progressed = matches!(&*result, Ok(Some(_)));
                        let input_deleted = (*result)
                            .as_ref()
                            .is_err_and(run::SummaryError::input_deleted);
                        if let Some(session) = &mut session {
                            let payer_override = matches!(
                                &*result,
                                Err(crate::summary::run::SummaryError::Payer(
                                    crate::summary::payer::Exit::Unreachable {
                                        by_person: true,
                                        ..
                                    }
                                ))
                            );
                            let payer_retry_now = matches!(
                                &*result,
                                Err(crate::summary::run::SummaryError::Payer(
                                    crate::summary::payer::Exit::Held {
                                        retry_now: true,
                                        ..
                                    }
                                ))
                            );
                            let continuation = session
                                .summary_finished(
                                    inner.client.as_ref(),
                                    settings,
                                    *result,
                                    crate::summary::account_wait::now_ms(),
                                )
                                .await;
                            if std::mem::take(&mut summary_stopped) {
                                // The stop job can precede the in-flight summary's refusal.
                                session.stop_summary_route_retry();
                            }
                            session
                                .offer_released_wrapup(inner.client.as_ref(), settings)
                                .await;
                            if session.has_pending_publication() {
                                if let (Some(id), Some(app)) = (id, app) {
                                    summary_work.hold_publication(id, app);
                                }
                            } else {
                                settle_summary(&inner, &own, session, settings, continuation, app)
                                    .await;
                            }
                            // A run that made progress is followed at once by
                            // the next one a numbers floor or a wrap-up still
                            // needs, not by the session's next notice.
                            let deleted_publication = session.take_deleted_summary_input();
                            if (input_deleted || deleted_publication)
                                && !session.has_pending_publication()
                            {
                                if let Some(request) = session.summary_due(settings) {
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        session,
                                        &mut summary_work,
                                    );
                                }
                            } else if payer_retry_now && !session.has_pending_publication() {
                                if let Some(mut request) = session.summary_due(settings) {
                                    request.payer_replacement = true;
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        session,
                                        &mut summary_work,
                                    );
                                }
                            } else if (progressed || payer_override)
                                && !session.has_pending_publication()
                            {
                                if let Some(request) = session
                                    .pending_numbers_summary(settings)
                                    .or_else(|| session.pending_wrapup_summary(settings))
                                {
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        session,
                                        &mut summary_work,
                                    );
                                }
                            }
                        }
                        // The run stops counting only now that its result is
                        // handled and any second turn it started counts for
                        // itself.
                        drop(counted);
                    }
                    Job::AccountWait(wait) => {
                        if let Some(session) = &mut session {
                            session.account_refused(wait);
                        }
                    }
                    Job::OwnAppOpened { setup } => {
                        if let Some(session) = &mut session {
                            if session.release_own_app_wait(setup) {
                                if let Some(request) = session.summary_due(settings) {
                                    start_summary(
                                        &inner,
                                        own.clone(),
                                        request,
                                        session,
                                        &mut summary_work,
                                    );
                                }
                            }
                        }
                    }
                    Job::Workspace { project, workspace } => {
                        if let Some(session) = &mut session {
                            session.follow_workspace(project.as_deref(), workspace);
                        } else if let Some(carry) = &mut carry {
                            carry.follow_workspace(project.as_deref(), workspace);
                        }
                    }
                    Job::ProjectPack(..) => unreachable!("pack answers bypass work dispatch"),
                    Job::Ride(ride, reply) => {
                        if fork_waiting.is_some() {
                            let _ = reply.send(Ok(None));
                            continue;
                        }
                        // A held session checks its summaries again first,
                        // and once they pass reads the transcript here.
                        if let Some(session) = session.as_mut() {
                            session.before_ride(inner.client.as_ref(), &ride).await;
                        }
                        // Past its deadline the runner already sends without
                        // a view: build none.
                        let mut view = if reply.is_closed() {
                            None
                        } else {
                            session
                                .as_mut()
                                .and_then(|session| session.ride(settings, &ride))
                        };
                        if let Some(hold) = session.as_mut().and_then(Session::take_build_move_hold)
                        {
                            let _ = reply.send(Err(ModuleError::Gated(hold)));
                            continue;
                        }
                        // Saved before the answer leaves, as for a pushed
                        // view: the runner may hold it from here on.
                        let mut save_failed = false;
                        if let (Some(_), Some(session), Some(_)) =
                            (&inner.store, session.as_mut(), view.as_ref())
                        {
                            let durable = session.durable_with_witness();
                            match session.save_state(&durable) {
                                Ok(()) => saved = Some(durable),
                                Err(error) => {
                                    tracing::warn!(
                                        %error,
                                        "ck-mc: session: saving durable state after a worker job failed"
                                    );
                                    save_failed = true;
                                }
                            }
                        }
                        if save_failed {
                            if let (Some(session), Some(view)) = (session.as_mut(), view.take()) {
                                session.ride_undelivered(view.version);
                            }
                        }
                        let delivered_version = view.as_ref().map(|v| v.version);
                        if let Err(Ok(Some(view))) = reply.send(Ok(view)) {
                            if let Some(session) = session.as_mut() {
                                session.ride_undelivered(view.version);
                            }
                        } else if let (Some(session), Some(version)) =
                            (session.as_mut(), delivered_version)
                        {
                            session.app_view_status(version, "accepted");
                        }
                        // After the answer: the runner is waiting for it, and
                        // ends the turn whether or not a summary starts.
                        if let Some(session) = &mut session {
                            if let Some(request) = session.refusal_summary(settings) {
                                start_summary(
                                    &inner,
                                    own.clone(),
                                    request,
                                    session,
                                    &mut summary_work,
                                );
                            }
                        }
                    }
                    Job::Tool {
                        route,
                        name,
                        input,
                        fork,
                        reply,
                        mut timing,
                    } => {
                        timing.mark("settings");
                        if fork_waiting.is_some()
                            && matches!(
                                name.as_str(),
                                "ctx_expand" | "ctx_note" | "ctx_reduce" | "ctx_keep"
                            )
                        {
                            let _ = reply.send(Err(saved_state::Refused::ForNow.tool()));
                            continue;
                        }
                        if session.is_none() {
                            let mut fresh = Session::tools_only(&route, inner.db.clone());
                            fresh.personal_background = Some(inner.personal_background.clone());
                            inner.client.runner_scope(&held_key, fresh.chat_scope());
                            if !without_state {
                                fresh.set_store(inner.store.clone());
                            }
                            if let Some(saved_state::Stored {
                                state: Some(durable),
                                summaries,
                            }) = stored.take()
                            {
                                // Summaries first: restoring checks the saved
                                // state against them.
                                if let Some(summaries) = summaries {
                                    fresh.take_summaries(summaries);
                                }
                                fresh.restore(durable);
                                fresh.restore_for_tools(inner.client.as_ref()).await;
                                timing.mark("restore");
                            }
                            session = Some(fresh);
                        }
                        let session = session.as_mut().expect("tool session");
                        let (root, model, usable) = session.config_inputs();
                        let project = session.config_project_id();
                        let (settings, config, personal_mode) = if route.personal() {
                            (
                                inner.config.resolve_personal(root, &model, usable),
                                inner.config.personal_catalog(root),
                                Some(crate::management::personal(&inner.config, root)),
                            )
                        } else {
                            (
                                inner
                                    .config
                                    .resolve_for_project(root, project, &model, usable)
                                    .with_spending_owner(route.spend_owner()),
                                inner.config.catalog_for_tool_call(root, project),
                                None,
                            )
                        };
                        timing.mark("config");
                        let omitted = personal_mode.is_some_and(|mode| {
                            mode == crate::management::Management::Nothing
                                || (!mode.managed()
                                    && matches!(
                                        name.as_str(),
                                        "ctx_reduce" | "ctx_expand" | "ctx_keep"
                                    ))
                        });
                        let scope_mismatch = route.personal() != session.personal()
                            || (route.personal_worker()
                                && session.preset() != crate::catalog::Preset::Worker)
                            || (route.personal()
                                && name == "ctx_memory"
                                && crate::memory_tool::writes(&input)
                                && route.project.as_ref().map(|project| project.id.as_str())
                                    != session.config_project_id());
                        let (answer, undo) = if scope_mismatch {
                            let message =
                                "The app must set up this chat again before using its tools.";
                            (Err(ModuleError::Tool(message.into())), None)
                        } else if omitted || !session.serves_tool(&name, &config) {
                            (Err(ModuleError::UnknownTool(name.clone())), None)
                        } else if name == "ctx_memory" && !settings.memory_enabled {
                            (
                                Err(ModuleError::Tool(
                                    "Cross-session memory is disabled for this project.".into(),
                                )),
                                None,
                            )
                        } else {
                            if name == "ctx_memory" {
                                project_packs::ensure(&inner, &route, session, None, &own).await;
                                timing.mark("memory_context");
                            }
                            let dreamer = (!route.personal()
                                && name == "ctx_memory"
                                && crate::memory_tool::uses_keeper(&input))
                            .then(|| inner.config.keeper_tool_settings());
                            let (answer, undo) = session
                                .tool_with_marks(
                                    inner.client.as_ref(),
                                    &settings,
                                    &name,
                                    &input,
                                    crate::config::ToolOptions {
                                        fork,
                                        dreamer: dreamer.as_ref(),
                                    },
                                    &mut timing,
                                )
                                .await;
                            (answer.map_err(ModuleError::Tool), undo)
                        };
                        if let Some(undo) = undo.filter(|_| inner.store.is_some()) {
                            mark_reply = Some((reply, answer, undo));
                        } else {
                            let _ = reply.send(answer);
                        }
                        // After the answer has left, so writing the line
                        // never delays it.
                        if matches!(name.as_str(), "ctx_search" | "ctx_memory") {
                            timing.log(&name, &held_key, &input, &jobs_run);
                        }
                    }
                    Job::PreUser {
                        owner,
                        text,
                        now,
                        mut reply,
                    } => {
                        // Whoever asked may leave while the job is queued or
                        // while it searches. Only the search ends then; the
                        // rest of the job is done as for any other message.
                        let unchanged = |personal| {
                            owner
                                .as_ref()
                                .is_none_or(|owner| owner.is_personal() == personal)
                        };
                        let answer = match (&session, &carry) {
                            (Some(session), _) if unchanged(session.personal()) => {
                                session
                                    .pre_user_unless(settings, &text, now, reply.closed())
                                    .await
                            }
                            (None, Some(carry)) if unchanged(carry.personal()) => {
                                carry
                                    .pre_user_unless(settings, &text, now, reply.closed())
                                    .await
                            }
                            _ => Addition::default(),
                        };
                        let _ = reply.send(answer);
                        // A person's message is followed by the runner's next
                        // request: resume the freed session now, while the
                        // model works, rather than making that request wait
                        // for the resume.
                        if let Some(quiet) = carry.take() {
                            let resumed = resume(&inner, &held_key, quiet).await;
                            if resumed.supports_stretch_writes() && !resumed.personal() {
                                stretches.request();
                            }
                            session = Some(resumed);
                        }
                        if let Some(session) = session.as_mut() {
                            if session
                                .record_summarizer_pre_user(i64::try_from(now).unwrap_or(i64::MAX))
                            {
                                inner
                                    .app_read
                                    .summarizer_changed(&held_key, session.summarizer_projection());
                            }
                        }
                    }
                    Job::Recent { budget, reply } => {
                        let answer = match &mut session {
                            Some(session) => {
                                if recent_restore_pending {
                                    recent_restore_pending =
                                        !session.ensure_recent_index(inner.client.as_ref()).await;
                                }
                                session.recent(budget)
                            }
                            None => Err(crate::context_read::unknown_session()),
                        };
                        let _ = reply.send(answer);
                        // A read: nothing to publish or save.
                        continue;
                    }
                    Job::SummaryLab { .. } => unreachable!("lab input reads bypass work dispatch"),
                    Job::Idle(reply) => {
                        if retry_save {
                            retry_save = !retry_checkpoint(session.as_mut(), &mut saved);
                        }
                        let _ = reply.send(());
                        // A barrier changes no session state. The preceding
                        // job already persisted its changes unless a failed
                        // write above needs retrying. Successful barriers need
                        // no extra snapshot or save.
                        continue;
                    }
                }
                if without_state {
                    // It stood in for this call only: the chat may have a
                    // saved state, and its next job has to look again.
                    session = None;
                    continue;
                }
                if let Some(session) = &mut session {
                    session.finish_revert();
                }
                if mirror_app_wait {
                    inner.app_summary_waits.record(
                        &held_key,
                        session.as_ref().and_then(Session::waits_for_own_app),
                    );
                }
                if may_take_up_replies && inner.journal.gate().check(&held_key).is_ok() {
                    if let Some(session) = &mut session {
                        if let Some(job) = session.saved_turn_two(settings, payer_wake).await {
                            start_second_turn(
                                &inner,
                                own.clone(),
                                job,
                                session,
                                SecondTurn::Saved { payer_wake },
                                None,
                            );
                        }
                    }
                }
                if may_unblock_stretch {
                    stretches.ordinary_changed();
                }
                // A switch can save and offer a view that uses the new marks.
                // Give the ordinary checkpoint the first chance to save them.
                let marks_before_switch = mark_reply.is_some()
                    && session.as_ref().is_some_and(Session::switch_view_pending);
                let mut marks_saved = false;
                if let Some(session) = session.as_mut().filter(|_| marks_before_switch) {
                    #[cfg(test)]
                    wait_before_worker_save(&inner.before_worker_save, &held_key).await;
                    session.refresh_witness();
                    marks_saved = checkpoint_after_worker_job(session, &mut saved);
                }
                if let Some(session) = session.as_mut().filter(|_| publish_app) {
                    if session.switch_view_pending() {
                        marks_saved |=
                            switch_view::hand_over(&inner, &own, session, settings).await;
                    } else if session.host_handover_due()
                        && inner.journal.gate().check(&held_key).is_ok()
                    {
                        session
                            .hand_over_host_view(inner.client.as_ref(), settings)
                            .await;
                    }
                    session.settle_wrapup_status();
                    let now = crate::summary::account_wait::now_ms();
                    session.restore_wrapup_retry_schedule(now);
                    session.wrapup_waiting_history(now);
                    session
                        .offer_released_wrapup(inner.client.as_ref(), settings)
                        .await;
                    session.app_publish_update(&inner.app_read, app_checkpoint);
                    if refresh_search && session.search_enabled() {
                        if let Some(search) = &inner.search {
                            let key = session.key().clone();
                            let mark = session.search_mark();
                            if session.personal() {
                                let background = inner.personal_background.clone();
                                let harness = key.harness.clone();
                                search.mark_when(
                                    &key,
                                    mark,
                                    search_setup,
                                    Arc::new(move || {
                                        background
                                            .way(true, &harness, crate::personal::Work::Index)
                                            .available()
                                    }),
                                );
                            } else if search_setup {
                                search.mark_setup(&key, mark);
                            } else {
                                search.mark(&key, mark);
                            }
                        }
                    }
                }
                if let Some(session) = &mut session {
                    if let Some(deadline) = session.app_snapshot_deadline() {
                        let own = own.clone();
                        let timer = tokio::spawn(async move {
                            tokio::time::sleep_until(deadline).await;
                            if let Some(worker) = own.upgrade() {
                                let _ = worker.send(Job::AppCheckpoint { flush: None });
                            }
                        });
                        session.app_arm_snapshot(timer.abort_handle());
                    }
                }
                // A tools-only session has nothing to keep across a restart.
                #[cfg(test)]
                if !marks_before_switch {
                    wait_before_worker_save(&inner.before_worker_save, &held_key).await;
                }
                if let Some(session) = session.as_mut() {
                    session.refresh_witness();
                }
                if let (Some(_), Some(session)) = (
                    &inner.store,
                    session.as_mut().filter(|session| session.compacting()),
                ) {
                    retry_save = !checkpoint_after_worker_job(session, &mut saved);
                    marks_saved |= !retry_save;
                }
                if let Some((reply, answer, undo)) = mark_reply {
                    let answer = if marks_saved {
                        answer
                    } else {
                        // Other changes may still need a later checkpoint, but
                        // it must not write marks we told the agent to retry.
                        if let Some(session) = session.as_mut() {
                            undo.apply(session);
                            session.app_publish_update(&inner.app_read, false);
                        }
                        Err(ModuleError::Tool(
                            "The marks were not saved. You can ask again.".into(),
                        ))
                    };
                    let _ = reply.send(answer);
                }
                if let Some((mark, reply)) = wrapup_stop_reply {
                    drop(mark);
                    if let Some(reply) = reply {
                        let _ = reply.send(());
                    }
                }
                if let Some(reply) = retract_reply {
                    let _ = reply.send(());
                }
                // A move took this chat while the job ran: the mover owns its
                // rows now, so the worker ends without saving anything more,
                // and without launching the wrap-up run this job prepared.
                if !inner.journal.gate().save_allowed(&held_key) {
                    tracing::info!(
                        runner = %held_key.runner,
                        harness = %held_key.harness,
                        session = %held_key.session,
                        "ck-mc: session: a move on this computer holds the chat; its worker stops without saving"
                    );
                    // Leave no dead worker behind for the chat's next job.
                    let mut workers = inner.workers.lock().expect("worker map");
                    let mine = own.upgrade();
                    if let (Some(Slot::Running(sender)), Some(mine)) =
                        (workers.get(&held_key), mine)
                    {
                        if sender.same_channel(&mine) {
                            workers.remove(&held_key);
                        }
                    }
                    break;
                }
                if let (Some((request, work)), Some(session)) = (wrapup_launch, session.as_ref()) {
                    // Save the retry state before handing the attempt to the runner.
                    start_registered_summary(
                        &inner,
                        own.clone(),
                        request,
                        session,
                        &mut summary_work,
                        Some(work),
                    );
                }
            }
        };
        tokio::spawn(wrapup_timer::inherit_clock(async move {
            if crate::job_panic::catch(worker).await.is_none() {
                let (inner, key, own, running) = watched;
                let job = *running.lock().expect("running job");
                Self::worker_panicked(&inner, &key, &own, job);
            }
        }));
    }

    /// A panic in `job` ended `key`'s worker. Give up its slot and forget the
    /// chat's Setup, as when a chat is dropped after being idle for long: the
    /// runner is asked to set the chat up again, and the next worker starts
    /// from the stored state. Without the second part, that worker would take
    /// notices for a chat it never read.
    fn worker_panicked(
        inner: &Inner<C>,
        key: &SessionRef,
        own: &mpsc::WeakUnboundedSender<Job>,
        job: &str,
    ) {
        crate::job_panic::log(job, &key.session);
        let mut set_up = inner.set_up.lock().expect("setup sessions");
        let mut workers = inner.workers.lock().expect("worker map");
        let ours = own.upgrade().is_some_and(|own| {
            matches!(workers.get(key), Some(Slot::Running(worker)) if worker.same_channel(&own))
        });
        if ours {
            workers.remove(key);
            inner.app_read.release(key);
        }
        Self::forget_setup(inner, &mut set_up, key, SessionDrop::Idle);
    }
}

/// A test's hook, run each time a move has parked the workers it found and
/// before it waits for them: it may start workers of the chats, and the
/// pause it answers stands for the time their jobs take (paused clock).
#[cfg(test)]
type QuiesceHook = Box<dyn FnMut() -> Option<Duration> + Send>;

#[cfg(test)]
pub(crate) static WHILE_QUIESCING: std::sync::Mutex<Option<QuiesceHook>> =
    std::sync::Mutex::new(None);

/// A test's gate in one chat's worker, right before its end-of-job save:
/// the worker says it got there and waits to be let go.
#[cfg(test)]
type WorkerSaveGate = (SessionRef, oneshot::Sender<()>, oneshot::Receiver<()>);

#[cfg(test)]
impl<C> Module<C> {
    /// Stop the next end-of-job save of `chat`'s worker: the receiver fires
    /// when the worker got there, the sender lets it go on.
    pub(crate) fn stop_worker_save(
        &self,
        chat: &SessionRef,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, here) = oneshot::channel();
        let (release, until) = oneshot::channel();
        self.inner
            .before_worker_save
            .lock()
            .unwrap()
            .push((chat.clone(), reached, until));
        (here, release)
    }
}

#[cfg(test)]
async fn wait_before_worker_save(gates: &Mutex<Vec<WorkerSaveGate>>, held_key: &SessionRef) {
    let hook = {
        let mut hooks = gates.lock().unwrap();
        hooks
            .iter()
            .position(|(key, ..)| key == held_key)
            .map(|at| hooks.remove(at))
    };
    if let Some((_, reached, release)) = hook {
        let _ = reached.send(());
        let _ = release.await;
    }
}

/// The store reads a cold `wrapup` preview made: its saved row, then the
/// count and newest of its summaries.
#[cfg(test)]
pub(crate) static COLD_PREVIEW_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn checkpoint_after_worker_job(
    session: &mut Session,
    saved: &mut Option<crate::store::Durable>,
) -> bool {
    let durable = session.durable();
    if saved.as_ref() == Some(&durable) {
        session.app_save_decisions();
        return true;
    }
    match session.save_state(&durable) {
        Ok(()) => {
            *saved = Some(durable);
            true
        }
        Err(error) => {
            tracing::warn!(%error, "ck-mc: session: retrying a durable state save failed");
            false
        }
    }
}

/// Retry a failed end-of-job write before releasing the live session.
fn retry_checkpoint(
    session: Option<&mut Session>,
    saved: &mut Option<crate::store::Durable>,
) -> bool {
    let Some(session) = session.filter(|s| s.compacting()) else {
        return false;
    };
    let durable = session.durable();
    match session.save_state(&durable) {
        Ok(()) => {
            *saved = Some(durable);
            true
        }
        Err(error) => {
            tracing::warn!(%error, "ck-mc: session: saving durable state failed");
            false
        }
    }
}

/// A switch can withdraw a cold chat's queued sends without reading its transcript.
async fn retract_cold_sends<C: RunnerClient>(store: &Store, client: &C, key: &SessionRef) {
    // Only the reminders' cadence is at stake, and the sends expire by
    // themselves: a state that can't be read is left as it is.
    let mut state = match store.read_state(key) {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(session = %key.session, %error, "ck-mc: session: its queued sends stay: its saved state can't be read");
            return;
        }
    };
    let changed = state
        .reminder_records
        .retract_idle_sends(
            client,
            key,
            &mut state.clock_note,
            &mut state.nudges,
            &mut state.keep_requested,
        )
        .await;
    if changed {
        if let Err(error) = store.save(key, &state) {
            tracing::warn!(session = %key.session, %error, "ck-mc: session: saving idle send withdrawals failed");
        }
    }
}

fn stop_saved_wrapup(store: &Store, key: &SessionRef, mut saved: crate::store::Durable) {
    if saved.wrapup_target.is_none() {
        return;
    }
    saved.wrapup_retry.get_or_insert_default().stop();
    let keeps_asking_for_sign_in = saved
        .wrapup_retry
        .as_ref()
        .and_then(crate::session::wrapup_retry::Retry::waiting)
        .is_some_and(|(party, _)| party == crate::summary::account_wait::Party::Person);
    // The apps can already see the saved sign-in wait, so this save needs
    // no direct update of their in-memory copy of the chat (the app-read
    // replica).
    if keeps_asking_for_sign_in {
        let _ = store.save(key, &saved);
    } else {
        let _ = store.save_cold_stop(key, &saved);
    }
}

/// What a worker does with a job it takes off its queue while a move holds
/// its session. Setup and notices were answered when they were queued, so
/// the runner believes ck-mc holds what they carry: they are held, in order,
/// and run if the move is aborted. A summary result is held with them, so it
/// never writes rows the move is reading. A ride gets no view, a tool call
/// the move's refusal, and `pre_user` nothing. `Some` hands back a job that
/// runs as usual: a barrier, a checkpoint of the app projection, or a wake.
fn hold(
    mut job: Job,
    gated: &crate::agent_data::Gated,
    held: &mut VecDeque<Job>,
    key: &SessionRef,
) -> Option<Job> {
    if let Job::WrapupStop(_, reply) = &mut job {
        if gated.code == crate::agent_data::gate::SESSION_MOVED {
            return None;
        }
        // The move owns the session state. Keep the stop mark with the job,
        // but do not make the stop reply wait for the move to settle.
        if let Some(reply) = reply.take() {
            let _ = reply.send(());
        }
    }
    match job {
        Job::RetractIdleSends(_) | Job::RetrySummaryRoutes(_) => None,
        Job::Setup(..)
        | Job::Notice(_)
        | Job::RunEnded
        | Job::SummaryFinished(..)
        | Job::WrapupRetry(..)
        | Job::WrapupStop(..)
        | Job::AccountWait(_)
        | Job::OwnAppOpened { .. }
        | Job::Workspace { .. }
        | Job::ProjectPack(..) => {
            if held.is_empty() {
                tracing::info!(
                    runner = %key.runner,
                    harness = %key.harness,
                    session = %key.session,
                    cut = %gated.cut.as_deref().unwrap_or("journal unreadable"),
                    "ck-mc: session: holding its Setup and notices while a move holds it; they run if the move is aborted"
                );
            }
            held.push_back(job);
            None
        }
        Job::Stretch(_) | Job::StretchOrdinaryEnded | Job::ResumeWrapup { .. } => None,
        Job::Ride(_, reply) => {
            let _ = reply.send(Ok(None));
            None
        }
        Job::Command { reply, .. } => {
            let _ = reply.send(Err(session_moving_command()));
            None
        }
        Job::SwitchWrapup(reply) => {
            let _ = reply.send(crate::session::wrapup_switch::SwitchWrapupAnswer::Gated(
                gated.refusal(),
            ));
            None
        }
        Job::Tool { reply, .. } => {
            let _ = reply.send(Err(ModuleError::Gated(gated.clone())));
            None
        }
        Job::PreUser { reply, .. } => {
            let _ = reply.send(Addition::default());
            None
        }
        Job::Recent { reply, .. } => {
            let _ = reply.send(Err(gated.refusal()));
            None
        }
        Job::SummaryLab { reply, .. } => {
            let _ = reply.send(Err("the session is being moved".into()));
            None
        }
        Job::Idle(_)
        | Job::Busy(_)
        | Job::Resume
        | Job::Park { .. }
        | Job::Discard { .. }
        | Job::AppCheckpoint { .. } => Some(job),
    }
}

/// The answer to a session command while a move holds the session.
pub(crate) fn session_moving_command() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new("unknown_subject", "Session is moving or unavailable.")
}

/// A job's kind, as a slow tool call's log line names the jobs it waited
/// behind ([`crate::tool_timing`]); a tool call by its tool's name.
fn job_kind(job: &Job) -> &'static str {
    match job {
        Job::Command { .. } => "command",
        Job::SwitchWrapup(_) => "switch_wrapup",
        Job::Setup(..) => "setup",
        Job::Notice(_) => "notice",
        Job::Ride(..) => "ride",
        Job::Tool { name, .. } => match name.as_str() {
            "ctx_search" => "tool:ctx_search",
            "ctx_memory" => "tool:ctx_memory",
            "ctx_note" => "tool:ctx_note",
            "ctx_expand" => "tool:ctx_expand",
            "ctx_reduce" => "tool:ctx_reduce",
            "ctx_keep" => "tool:ctx_keep",
            _ => "tool",
        },
        Job::PreUser { .. } => "pre_user",
        Job::RunEnded => "run_ended",
        Job::RetractIdleSends(_) => "retract_idle_sends",
        Job::Idle(_) => "idle",
        Job::Busy(_) => "busy",
        Job::Resume => "resume",
        Job::Park { .. } => "park",
        Job::Discard { .. } => "discard",
        Job::AppCheckpoint { .. } => "app_checkpoint",
        Job::WrapupRetry(..) => "wrapup_retry",
        Job::RetrySummaryRoutes(_) => "summary_route_retry",
        Job::ResumeWrapup { .. } => "resume_wrapup",
        Job::WrapupStop(..) => "wrapup_stop",
        Job::SummaryFinished(..) => "summary_finished",
        Job::Stretch(_) => "history_stretch",
        Job::StretchOrdinaryEnded => "history_stretch_ordinary_ended",
        Job::AccountWait(_) => "account_wait",
        Job::OwnAppOpened { .. } => "own_app_opened",
        Job::Workspace { .. } => "workspace",
        Job::ProjectPack(..) => "project_pack",
        Job::Recent { .. } => "recent",
        Job::SummaryLab { .. } => "summary_lab",
    }
}

/// Whether a view the session offered the runner is still unconfirmed.
fn view_unconfirmed(session: Option<&Session>) -> bool {
    session
        .filter(|session| session.compacting())
        .is_some_and(|session| !session.durable().unconfirmed.is_empty())
}

/// What a worker that frees its session keeps besides the session, and
/// how long the session had no job, for the log.
struct Freed<'a> {
    saved: &'a Option<crate::store::Durable>,
    subagent: bool,
    quiet_for: Duration,
    idle_since: tokio::time::Instant,
}

/// Free the session of a worker whose queue stayed empty for its quiet
/// time, and give the worker's place in the map to what is kept of it
/// ([`Quiet`]), so the next job starts a worker again with that. A session
/// that only called tools keeps nothing, and leaves the map as it was before
/// its first call. So does one that still waits for its view to be applied
/// after [`QUIET_CARRY_TTL`]: the runner sets it up again before its next
/// notice, as after a restart. True when the worker may stop now.
///
/// False while the session can't be freed: a move or a summarizer run holds
/// it, its state, its apps' rows or its search index are not saved yet, or
/// there is no store to read its summaries and decisions again from. False
/// also when a job arrived meanwhile: the job is then in `ready`, and the
/// session, freed already, is resumed before the job runs.
#[allow(clippy::too_many_arguments)]
fn free_quiet<'a, C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &'a Inner<C>,
    key: &SessionRef,
    own: &mpsc::WeakUnboundedSender<Job>,
    receiver: &mut mpsc::UnboundedReceiver<Job>,
    session: &mut Option<Session>,
    carry: &mut Option<crate::session::QuietCarry>,
    search_guard: &mut Option<crate::search::background::SessionGuard<'a>>,
    freed: Freed<'_>,
    ready: &mut VecDeque<Job>,
) -> bool {
    use futures_util::FutureExt;
    if inner.store.is_none()
        || inner.db.is_none()
        || inner.journal.gate().check(key).is_err()
        || inner.runs.running(key)
    {
        return false;
    }
    // A worker that stops drops its search guard, and the search index then
    // forgets the session, with any messages it has not indexed yet: free
    // the session only once the index is idle.
    let searched = inner
        .search
        .as_ref()
        .is_none_or(|search| matches!(search.idle(key).now_or_never(), Some(Ok(()))));
    if !searched {
        return false;
    }
    if session.is_none() && carry.is_none() {
        return give_up_place(inner, key, own, receiver, search_guard, ready, None).is_ok();
    }
    if session.as_ref().is_some_and(|live| !live.compacting()) {
        // A session that only called tools keeps nothing: its next call
        // starts a fresh one, as its first call did.
        let live = session.as_mut().expect("a session that only called tools");
        live.app_checkpoint_if_due(true);
        if live.app_snapshot_deadline().is_some()
            || give_up_place(inner, key, own, receiver, search_guard, ready, None).is_err()
        {
            return false;
        }
        *session = None;
        tracing::info!(
            session = %key.session,
            idle_secs = %freed.quiet_for.as_secs(),
            "ck-mc: session: freed after being idle without a job; its next job reads it again"
        );
        return true;
    }
    if let Some(live) = session.take() {
        // The next worker reads the session's state from the store.
        let saved = freed.saved.as_ref() == Some(&live.durable());
        let kept = if saved {
            Box::new(live).quiet_carry()
        } else {
            Err(Box::new(live))
        };
        match kept {
            Ok(kept) => *carry = Some(kept),
            Err(live) => {
                let idle_for = freed.idle_since.elapsed();
                let drop_it = saved && idle_for >= QUIET_CARRY_TTL && live.rests_on_saved_state();
                let waiting_views = live.unconfirmed_views();
                *session = Some(*live);
                if !drop_it
                    || give_up_place(inner, key, own, receiver, search_guard, ready, None).is_err()
                {
                    return false;
                }
                *session = None;
                tracing::info!(
                    session = %key.session,
                    idle_secs = %idle_for.as_secs(),
                    waiting_view_count = %waiting_views,
                    "ck-mc: session: dropped to its saved state after being idle without a job"
                );
                return true;
            }
        }
    }
    let Some(kept) = carry.take() else {
        return false;
    };
    let quiet = Box::new(Quiet {
        carry: kept,
        idle_since: freed.idle_since,
        saved: freed.saved.clone(),
        subagent: freed.subagent,
    });
    if let Err(quiet) = give_up_place(inner, key, own, receiver, search_guard, ready, Some(quiet)) {
        *carry = quiet.map(|quiet| quiet.carry);
        return false;
    }
    tracing::info!(
        session = %key.session,
        idle_secs = %freed.quiet_for.as_secs(),
        "ck-mc: session: freed after being idle without a job; its next job reads it again"
    );
    true
}

/// Give a worker's place in the map up to what is kept of its session
/// (`quiet`), or leave the session no place at all (`None`): under the map's
/// lock, only while the worker's queue is empty and the place is still the
/// worker's. Otherwise `quiet` comes back, and a job that arrived meanwhile
/// is in `ready`.
fn give_up_place<'a, C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &'a Inner<C>,
    key: &SessionRef,
    own: &mpsc::WeakUnboundedSender<Job>,
    receiver: &mut mpsc::UnboundedReceiver<Job>,
    search_guard: &mut Option<crate::search::background::SessionGuard<'a>>,
    ready: &mut VecDeque<Job>,
    quiet: Option<Box<Quiet>>,
) -> Result<(), Option<Box<Quiet>>> {
    let mut set_up = quiet
        .is_none()
        .then(|| inner.set_up.lock().expect("setup sessions"));
    let mut workers = inner.workers.lock().expect("worker map");
    if let Ok(job) = receiver.try_recv() {
        ready.push_back(job);
        return Err(quiet);
    }
    let ours = |worker: &mpsc::UnboundedSender<Job>| {
        own.upgrade().is_some_and(|own| own.same_channel(worker))
    };
    if !workers
        .get(key)
        .is_some_and(|slot| matches!(slot, Slot::Running(worker) if ours(worker)))
    {
        // A move dropped the session, and its Discard is on the way.
        return Err(quiet);
    }
    // Under the lock, so the next worker's search work and projection come
    // after this worker's guard and release.
    *search_guard = None;
    match quiet {
        Some(quiet) => {
            workers.insert(key.clone(), Slot::Quiet(quiet));
        }
        None => {
            workers.remove(key);
            Module::<C>::forget_setup(
                inner,
                set_up.as_deref_mut().expect("setup sessions"),
                key,
                SessionDrop::Idle,
            );
        }
    }
    inner.app_read.release(key);
    Ok(())
}

/// Resume a quiet session's carry for the job that needs it
/// ([`Session::resume_quiet`]).
async fn resume<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Inner<C>,
    key: &SessionRef,
    carry: crate::session::QuietCarry,
) -> Session {
    // Hydrate the apps' projection first, as for a new worker.
    inner.app_read.activate(key).await;
    let started = std::time::Instant::now();
    let session = Session::resume_quiet(carry);
    tracing::info!(
        session = %key.session,
        elapsed_ms = %started.elapsed().as_millis(),
        "ck-mc: session: resumed after a quiet free"
    );
    session
}

/// What a worker does with a job that needs a saved state or summaries that
/// could not be read ([`saved_state`], [`Session::summaries_ready`]). A Setup
/// or notice waits in `unread`, in order, for the read to succeed, as do a
/// summarizer run's result, an account wait and a stop. A ride gets no view,
/// and a tool call or a person's command is refused as `refused` says.
fn hold_unread(job: Job, unread: &mut VecDeque<Job>, refused: saved_state::Refused) {
    match job {
        Job::RetrySummaryRoutes(_) => {}
        Job::Setup(..) | Job::Notice(_) | Job::SummaryFinished(..) | Job::AccountWait(_) => {
            unread.push_back(job);
        }
        Job::Ride(_, reply) => {
            let _ = reply.send(Ok(None));
        }
        Job::Tool { reply, .. } => {
            let _ = reply.send(Err(refused.tool()));
        }
        Job::Command { reply, .. } => {
            let _ = reply.send(Err(refused.command()));
        }
        Job::Recent { reply, .. } => {
            let _ = reply.send(Err(crate::context_read::transcript_pending()));
        }
        // The stop stands: its mark waits with the job. Whoever asked is not
        // kept waiting for a store that may stay unreadable.
        Job::WrapupStop(mark, reply) => {
            if let Some(reply) = reply {
                let _ = reply.send(());
            }
            unread.push_back(Job::WrapupStop(mark, None));
        }
        Job::SwitchWrapup(reply) => {
            let _ = reply.send(crate::session::wrapup_switch::SwitchWrapupAnswer::SummariesUnread);
        }
        // Jobs that need no summaries run as usual and never come here.
        job => unread.push_back(job),
    }
}

/// Run the summarizer beside the session's worker, and hand its result back
/// as a job. The run counts for `session` until its result is handled.
fn start_summary<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: mpsc::WeakUnboundedSender<Job>,
    request: run::Request,
    session: &Session,
    work: &mut SummaryWork<C>,
) {
    start_registered_summary(inner, worker, request, session, work, None);
}

fn start_registered_summary<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: mpsc::WeakUnboundedSender<Job>,
    request: run::Request,
    session: &Session,
    work: &mut SummaryWork<C>,
    registered: Option<crate::stop_session::Work>,
) {
    let app = work.begin(&inner.client, session);
    *inner.summaries_running.lock().expect("summary count") += 1;
    let counted = inner.runs.start(session.key());
    let inner = Arc::clone(inner);
    tokio::spawn(wrapup_timer::inherit_clock(async move {
        let telemetry = inner.search.as_ref().map(|writer| {
            crate::summary::telemetry::Record::start(
                writer.historian_writer(),
                request.session.clone(),
                request.trigger,
            )
        });
        let run: std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>> = match &app {
            Some((_, app)) => Box::pin(run::run_tracked(
                app.as_ref(),
                inner.db.as_deref(),
                &request,
                telemetry,
            )),
            None => Box::pin(run::run_tracked(
                inner.client.as_ref(),
                inner.db.as_deref(),
                &request,
                telemetry,
            )),
        };
        let tracked = async {
            match registered {
                Some(work) => work.run(run).await,
                None => {
                    inner
                        .stop_sessions
                        .track(
                            &request.session,
                            crate::stop_session::Kind::Summary,
                            None,
                            run,
                        )
                        .await
                }
            }
        };
        // The chat waits for this run's end, whatever ends it.
        let result = crate::job_panic::caught("summary", &request.session.session, tracked)
            .await
            .unwrap_or_else(|| {
                Err(run::SummaryError::Failed(
                    "the summary run panicked".to_owned(),
                ))
            });
        let summarized = matches!(result, Ok(Some(_)));
        let delivered = worker.upgrade().is_some_and(|worker| {
            worker
                .send(Job::SummaryFinished(
                    Box::new(result),
                    counted,
                    app.map(|(id, _)| id),
                ))
                .is_ok()
        });
        if !delivered {
            // A worker that ended while the run went on, as after a panic, is
            // followed by one that doesn't know of the run. What it paid for
            // is lost, and the messages are summarized again.
            tracing::warn!(
                session = %request.session.session,
                from_ordinal = %request.from,
                until_ordinal = %request.until,
                %summarized,
                "ck-mc: session: a summary run's result is dropped: the worker that started it is gone"
            );
        }
        *inner.summaries_running.lock().expect("summary count") -= 1;
    }));
}

/// A durable publication can pass its adapter to the next turn. If that
/// turn cannot run, close the conversations whose replies have been read.
async fn settle_summary<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: &mpsc::WeakUnboundedSender<Job>,
    session: &Session,
    settings: &Settings,
    continuation: Option<run::Continuation>,
    app: Option<AppSummary<C>>,
) {
    let own_app = session.personal();
    if app.is_some() == own_app {
        if let Some(job) =
            continuation.and_then(|continuation| session.turn_two_job(settings, continuation))
        {
            start_second_turn(inner, worker.clone(), job, session, SecondTurn::New, app);
            return;
        }
    }
    if let Some(app) = app {
        app.finish_work().await;
    }
}

/// What a second-turn job does.
#[derive(Clone, Copy)]
enum SecondTurn {
    /// Settle the chat's open second turns, then send a new one.
    New,
    /// Only settle the open ones, a reply saved before a restart included.
    Saved { payer_wake: bool },
}

fn start_second_turn<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: mpsc::WeakUnboundedSender<Job>,
    job: crate::summary::two_pass::turn_two::Job,
    session: &Session,
    kind: SecondTurn,
    app: Option<AppSummary<C>>,
) {
    let Some(db) = inner.db.clone() else {
        return;
    };
    *inner.summaries_running.lock().expect("summary count") += 1;
    let counted = inner.runs.start(session.key());
    let authority = session.live_pack_authority();
    let app = app.or_else(|| {
        (matches!(kind, SecondTurn::Saved { .. }) && session.personal())
            .then(|| summary_work::app(&inner.client, session.key()))
    });
    let chat_sources = Module::<C>::chat_source_reader(inner, true);
    let app_harness = app.as_ref().map(|_| session.key().harness.clone());
    let inner = Arc::clone(inner);
    tokio::spawn(async move {
        async fn run<C: RunnerClient>(
            client: &C,
            db: &ContextDb,
            job: &crate::summary::two_pass::turn_two::Job,
            stops: Arc<crate::stop_session::Sessions>,
            authority: crate::summary::two_pass::pack_authority::Live,
            kind: SecondTurn,
        ) -> crate::summary::two_pass::turn_two::Outcome {
            use crate::summary::two_pass::turn_two::{recover_at_setup, recover_live, run_live};
            match kind {
                // Each is large, and starting the task would copy all of them.
                SecondTurn::New => Box::pin(run_live(client, db, job, stops, authority)).await,
                SecondTurn::Saved { payer_wake: false } => {
                    Box::pin(recover_live(client, db, job, stops, authority)).await
                }
                SecondTurn::Saved { payer_wake: true } => {
                    Box::pin(recover_at_setup(client, db, job, stops, authority)).await
                }
            }
        }
        let execute = async {
            let stops = inner.stop_sessions.clone();
            match &app {
                Some(app) => run(app.as_ref(), &db, &job, stops, authority, kind).await,
                None => run(inner.client.as_ref(), &db, &job, stops, authority, kind).await,
            }
        };
        let protected = crate::summary::two_pass::turn_two::with_chat_sources(
            chat_sources,
            app_harness,
            execute,
        );
        let outcome = crate::job_panic::caught("turn_two", &job.owner.session, protected).await;
        if let Some(app) = app {
            app.finish_work().await;
        }
        // Turn two reserves and settles the project's candidate facts and
        // writes its memories; one notice after it covers all of them.
        if let Some(project) = job.actual_project() {
            db.changed(crate::app_read::Change::project_memories(&project));
        } else if job.own_agent().is_some() {
            if let Some(workspace) = job
                .authority
                .as_ref()
                .and_then(|authority| authority.workspace_id.clone())
            {
                db.changed(crate::app_read::Change::Memories {
                    level: "workspace".into(),
                    owner: workspace,
                });
            }
        }
        if let Some(outcome) = &outcome {
            tracing::info!(
                session = %job.owner.session,
                ?outcome,
                "ck-mc: session: turn two finished"
            );
        }
        if let Some(crate::summary::two_pass::turn_two::Outcome::AccountWait(wait)) = outcome {
            if let Some(worker) = worker.upgrade() {
                let _ = worker.send(Job::AccountWait(wait));
            }
        }
        // Queue telemetry before tests or maintenance can observe that this turn has ended.
        drop(job);
        drop(counted);
        *inner.summaries_running.lock().expect("summary count") -= 1;
        if let Some(worker) = worker.upgrade() {
            let _ = worker.send(Job::StretchOrdinaryEnded);
        }
    });
}

fn route_settings(config: &Config, route: &Route, model_key: &str, usable: u64) -> Settings {
    let root = crate::route::memory_folder(route.project.as_ref(), route.workdir.as_deref());
    if route.personal() {
        return config.resolve_personal(root, model_key, usable);
    }
    config.resolve_for_project(
        root,
        route.project.as_ref().map(|project| project.id.as_str()),
        model_key,
        usable,
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
#[path = "module_health_tests.rs"]
mod health_tests;

#[cfg(test)]
#[path = "app_read/deadline_tests.rs"]
mod app_snapshot_tests;

#[cfg(test)]
#[path = "app_read/gate_tests.rs"]
mod app_gate_tests;

#[cfg(test)]
#[path = "agent_data/worker_tests.rs"]
mod agent_data_worker_tests;

#[cfg(test)]
#[path = "agent_data/source_tests.rs"]
mod agent_data_source_tests;

#[cfg(test)]
#[path = "agent_data/receiver_tests.rs"]
mod agent_data_receiver_tests;

#[cfg(test)]
#[path = "agent_data/runner_tests.rs"]
mod agent_data_runner_tests;

#[cfg(test)]
#[path = "statement_epoch_tests.rs"]
mod statement_epoch_tests;

#[cfg(test)]
#[path = "module_dreamer_tests.rs"]
mod dreamer_folder_tests;

#[cfg(test)]
#[path = "module/memory_context_retry_tests.rs"]
mod memory_context_retry_tests;

#[cfg(test)]
#[path = "module/memory_context_recording_tests.rs"]
mod memory_context_recording;

#[cfg(test)]
mod config_tests;

#[cfg(test)]
#[path = "quiet_session_tests.rs"]
mod quiet_session_tests;

#[cfg(test)]
#[path = "import/worker_tests.rs"]
mod import_worker_tests;

#[cfg(test)]
#[path = "import/app_read_tests.rs"]
mod import_app_read_tests;

/// A tool call for this chat that passed admission tells the first sender
/// and waits for the receiver before it takes the worker-map lock. Tests
/// use it to put a move's hold between admission and the insert.
#[cfg(test)]
pub(crate) static AFTER_TOOL_ADMIT: std::sync::Mutex<Option<ToolAdmitPause>> =
    std::sync::Mutex::new(None);

/// The chat whose admitted tool call stops, the sender that says it got
/// there, and the receiver it waits on.
#[cfg(test)]
pub(crate) type ToolAdmitPause = (SessionRef, oneshot::Sender<()>, oneshot::Receiver<()>);

/// Test-only, one-shot gate immediately before a session worker's move/retire
/// check. It proves the order: Setup passes the public admission check, then
/// a retire holds the chat id while it decides whether to delete it, then
/// the worker checks again.
#[cfg(test)]
pub(crate) mod worker_gate_for_test {
    use cortexkit_role_compaction::read::SessionRef;
    use std::sync::{Arc, Mutex, OnceLock};

    pub(crate) struct Gate {
        armed: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        decided: tokio::sync::Notify,
        held: Mutex<Option<bool>>,
    }

    /// The session whose worker is held, and its gate.
    type Slot = Mutex<Option<(SessionRef, Arc<Gate>)>>;

    fn slot() -> &'static Slot {
        static SLOT: OnceLock<Slot> = OnceLock::new();
        SLOT.get_or_init(Mutex::default)
    }

    pub(crate) fn install(key: SessionRef) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            armed: std::sync::atomic::AtomicBool::new(true),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            decided: tokio::sync::Notify::new(),
            held: Mutex::new(None),
        });
        *slot().lock().unwrap() = Some((key, gate.clone()));
        gate
    }

    fn get(key: &SessionRef) -> Option<Arc<Gate>> {
        slot()
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(owner, _)| owner == key)
            .map(|(_, gate)| gate.clone())
    }

    pub(crate) async fn before_check(key: &SessionRef) {
        let Some(gate) = get(key) else { return };
        if !gate.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        gate.entered.notify_one();
        gate.release.notified().await;
    }

    pub(crate) fn decided(key: &SessionRef, held: bool) {
        let Some(gate) = get(key) else { return };
        if gate.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        *gate.held.lock().unwrap() = Some(held);
        gate.decided.notify_one();
    }

    impl Gate {
        pub(crate) async fn entered(&self) {
            self.entered.notified().await;
        }

        pub(crate) fn release(&self) {
            self.release.notify_one();
        }

        pub(crate) async fn decided(&self) -> bool {
            self.decided.notified().await;
            self.held.lock().unwrap().expect("worker decided")
        }
    }
}
