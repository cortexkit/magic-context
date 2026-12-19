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

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_compaction::notice::{NoticeAnswer, NoticeRequest};
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::ride::{RideAnswer, RideRequest};
use cortexkit_role_compaction::setup::{SetupAnswer, SetupRequest};
use cortexkit_role_compaction::view::View;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::client::RunnerClient;
use crate::config::Config;
use crate::context_db::ContextDb;
pub use crate::dreamer::runtime::build as build_dreamer_runtime;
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

pub(crate) mod chat_erase;
mod project_packs;
#[cfg(test)]
mod project_packs_tests;
mod project_removal;
#[path = "summary/stretch/write/worker.rs"]
mod stretch_worker;
#[cfg(test)]
#[path = "summary/stretch/write/worker_tests.rs"]
mod stretch_worker_tests;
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
    setup_count: AtomicUsize,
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
    /// Projects with recent activity: folder and the last Setup or notice
    /// time, keyed by project id. Upkeep runs for these.
    active_projects: Mutex<HashMap<String, (String, i64)>>,
    /// The dreamer, which runs scheduled memory tasks for the projects this
    /// process has sessions of. `None` without `mc.db`.
    dreamer: Option<Arc<crate::dreamer::engine::Engine>>,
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
    /// The chats whose wrap-up retry job a worker took and ran, so a test
    /// can show a held or moved chat's deadline never ran.
    #[cfg(test)]
    wrapup_retries_run: Mutex<Vec<SessionRef>>,
    #[cfg(test)]
    worker_stretches_quiet: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct DreamerFolders {
    learned: std::collections::BTreeMap<String, DreamerFolder>,
    /// Do not rediscover a rejected folder from the same old Setup entry.
    /// A new Setup can make it eligible again.
    forgotten: HashMap<String, String>,
}

struct DreamerFolder {
    root: String,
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

#[derive(Debug, PartialEq, Eq)]
struct SetUp {
    epoch: Option<String>,
    preset: crate::catalog::Preset,
}

#[cfg(test)]
thread_local! {
    static SETUP_LOCK_ATTEMPT: std::cell::RefCell<Option<oneshot::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

enum Job {
    Command {
        request: crate::user_commands::Request,
        reply: oneshot::Sender<Result<Value, subc_protocol::ErrorBody>>,
    },
    /// The harness switch's `wrapup.start` on this chat.
    SwitchWrapup(oneshot::Sender<crate::session::wrapup_switch::SwitchWrapupAnswer>),
    Setup(Route, SetupRequest, preset::Features),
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
    /// A timer queues a checkpoint job without owning the session or writing to storage.
    AppCheckpoint {
        flush: Option<oneshot::Sender<()>>,
    },
    WrapupRetry(crate::session::wrapup_retry::Deadline),
    ResumeWrapup,
    WrapupStop(crate::stop_session::WrapupStop, Option<oneshot::Sender<()>>),
    /// Boxed: a summary result is much larger than any other job. The guard
    /// keeps the run counted for the session until the worker has handled
    /// the result.
    SummaryFinished(
        Box<Result<Option<run::Summarized>, run::SummaryError>>,
        crate::agent_data::busy::RunGuard,
    ),
    Stretch(stretch_worker::Event),
    StretchOrdinaryEnded,
    /// A second turn met the runner's account wait: the session's summaries
    /// wait for the time it named, as after a first turn that met it.
    AccountWait(crate::summary::account_wait::AccountWait),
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
/// After this long without a job, a quiet session keeps only its durable state.
const QUIET_CARRY_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const QUIET_CARRY_SWEEP: Duration = Duration::from_secs(30);

/// A session's place in the module.
enum Slot {
    /// A worker runs the session's jobs.
    Running(mpsc::UnboundedSender<Job>),
    /// The session went quiet and its worker stopped; the next job starts a
    /// worker again with what it kept.
    Quiet(Box<Quiet>),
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
    pub(crate) async fn stop_session(
        &self,
        key: cortexkit_role_tool_provider::stop_session::SessionKey,
        request_id: String,
    ) -> Arc<cortexkit_role_tool_provider::stop_session::StopSessionReply> {
        let session = SessionRef::new(key.principal, key.harness, key.session);
        self.inner
            .stop_sessions
            .stop_with(session.clone(), request_id, |mark| {
                let move_holds_chat = || {
                    Some(match self.inner.journal.gate().check(&session) {
                        Ok(()) => false,
                        Err(gated) if gated.code == crate::agent_data::gate::SESSION_MOVING => true,
                        Err(_) => return None,
                    })
                };
                let mut workers = self.inner.workers.lock().expect("worker map");
                let mut moving = move_holds_chat()?;
                let mut saved_target = false;
                if !moving && !workers.contains_key(&session) {
                    // SQLite may have to read a large state even to find its
                    // target. Let unrelated chats dispatch while it does so.
                    drop(workers);
                    saved_target = self
                        .inner
                        .store
                        .as_ref()
                        .is_some_and(|store| store.has_saved_wrapup_target(&session));
                    workers = self.inner.workers.lock().expect("worker map");
                    moving = move_holds_chat()?;
                }
                let slot = match workers.entry(session.clone()) {
                    std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        // A worker made to hold the stop for an agent-data
                        // move's resume; a harness switch's run discards
                        // every worker of the chat, so none is made for it.
                        if (!moving && !saved_target)
                            || self
                                .inner
                                .journal
                                .gate()
                                .switch_runs(&session.harness, &session.session)
                        {
                            return None;
                        }
                        slot.insert(self.spawn_worker(session.clone()))
                    }
                };
                let (reply, answer) = oneshot::channel();
                self.running(slot, &session)
                    .ok()?
                    .send(Job::WrapupStop(mark, Some(reply)))
                    .ok()?;
                (!moving).then_some(answer)
            })
            .await
    }

    #[cfg(test)]
    pub(crate) fn stop_sessions(&self) -> &Arc<crate::stop_session::Sessions> {
        &self.inner.stop_sessions
    }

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
        mut store: Option<Store>,
        journal: Arc<crate::agent_data::Journal>,
        agent_data: bool,
    ) -> Self {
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
            crate::search::background::Background::new(
                client.clone(),
                db.path.clone(),
                db.message_index.clone(),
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
            db.notify(app_read.notifier());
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
                journal,
                workers: Mutex::new(HashMap::new()),
                set_up: Mutex::new(HashMap::new()),
                setup_count: AtomicUsize::new(0),
                refused_reads: Default::default(),
                summaries_running: Mutex::new(0),
                stretch_queue: Arc::default(),
                stretch_clock: schedule::Clock::new(now_ms()),
                stretch_live,
                runs: Arc::default(),
                stop_sessions: Arc::default(),
                agent_data: crate::agent_data::Service::new(agent_data),
                session_projects,
                active_projects: Mutex::new(HashMap::new()),
                dreamer,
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
                wrapup_retries_run: Mutex::new(Vec::new()),
                #[cfg(test)]
                worker_stretches_quiet: std::sync::atomic::AtomicBool::new(false),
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
        module
    }

    pub(crate) fn health(&self, bus: Option<&crate::bus::Bus>) -> subc_client_rs::HealthReport {
        let (bus_connected, bus_unreachable) = bus.map(crate::bus::Bus::health).unwrap_or_default();
        crate::health::Health {
            context_open: self.inner.db.is_some(),
            sessions_open: self.inner.store.is_some(),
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
        .report()
    }

    /// App requests read an independent projection, never a session job.
    pub fn app_read(&self) -> &crate::app_read::AppRead {
        &self.inner.app_read
    }

    /// Entorhinal's `catalog_consumer.check` or `catalog_consumer.prefetch`
    /// for memory packs: `params` as sent, the answer's result or a
    /// refusal. Pack bytes are read through Entorhinal on this module's own
    /// route.
    pub(crate) async fn catalog_consumer(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        let source = Arc::new(crate::memory_profile::EntorhinalPacks::new(Arc::clone(
            &self.inner.client,
        )));
        crate::memory_profile::consumer::answer_with_active(
            &self.inner.packs,
            source,
            method,
            params,
            crate::memory_profile::activation::active_packages(self.inner.client.as_ref()),
        )
        .await
    }

    /// Observe the app reader closing its store connections after its last sender drops.
    /// The returned receiver does not keep the module or reader alive.
    /// If the reader has already exited, the receiver is immediately disconnected.
    #[doc(hidden)]
    pub fn observe_app_reader_exit(&self) -> std::sync::mpsc::Receiver<()> {
        self.inner.app_read.observe_exit()
    }

    /// The move journal and its gate.
    pub fn journal(&self) -> &Arc<crate::agent_data::Journal> {
        &self.inner.journal
    }

    /// Whether this module serves moves: its manifest declares the
    /// `agent-data` service and its requests are served.
    pub fn agent_data_enabled(&self) -> bool {
        self.inner.agent_data.enabled()
    }

    /// Where the module's settings come from.
    #[cfg(feature = "managed-settings")]
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// One `agent-data` request from `caller`, the principal the daemon
    /// stamped on its route, answered with the reply's bytes or the
    /// contract's refusal.
    pub async fn agent_data(
        &self,
        caller: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, cortexkit_role_agent_data::errors::ErrorBody> {
        self.inner.agent_data.handle(self, caller, body).await
    }

    /// The module's `mc.db`, when it has one.
    pub(crate) fn store_db(&self) -> Option<&ContextDb> {
        self.inner.db.as_deref()
    }

    /// The `mc-harness-switch/v1` service's work, by switch id.
    pub(crate) fn harness_switch(&self) -> &crate::harness_switch::Switch {
        &self.inner.harness_switch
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

    /// Keep a worker from starting between the liveness check and the
    /// journal publishing the import hold. Switch claims use this same lock
    /// order: worker map before journal.
    pub(crate) fn with_import_workers<T>(
        &self,
        admit: impl FnOnce(&dyn Fn(&crate::agent_data::gate::import_holds::ImportClaim) -> bool) -> T,
    ) -> T {
        let workers = self.inner.workers.lock().expect("worker map");
        admit(&|claim| {
            workers.iter().any(|(key, slot)| {
                claim.names_id(&key.session)
                    && matches!(slot, Slot::Running(worker) if !worker.is_closed())
            })
        })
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

    /// The chats whose wrap-up retry job a worker took and ran.
    #[cfg(test)]
    pub(crate) fn wrapup_retries_run(&self) -> Vec<SessionRef> {
        self.inner
            .wrapup_retries_run
            .lock()
            .expect("wrap-up retries")
            .clone()
    }

    /// Whether any worker (running or quiet) is kept for this chat name.
    #[cfg(test)]
    pub(crate) fn has_worker(&self, harness: &str, session: &str) -> bool {
        self.inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .any(|key| key.harness == harness && key.session == session)
    }

    /// Whether `key`'s worker gave its place up to what it keeps of the
    /// session (a quiet slot).
    #[cfg(test)]
    pub(crate) fn worker_is_quiet(&self, key: &SessionRef) -> bool {
        matches!(
            self.inner.workers.lock().expect("worker map").get(key),
            Some(Slot::Quiet(_))
        )
    }

    /// The runner client, for calls a service makes on a chat's routes.
    pub(crate) fn runner_client(&self) -> &C {
        &self.inner.client
    }

    /// A switch may find a chat that was idle before this process saw a run end.
    /// Serialize its cleanup with the worker's sends and cadence updates.
    pub(crate) async fn retract_idle_sends(&self, key: &SessionRef) {
        let Some(store) = &self.inner.store else {
            return;
        };
        if !store
            .load(key)
            .is_some_and(|state| state.reminder_records.has_ride_sends())
        {
            return;
        }
        let answer = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let Ok(slot) = self.worker_slot(&mut workers, key) else {
                return;
            };
            let Ok(worker) = self.running(slot, key) else {
                return;
            };
            let (reply, answer) = oneshot::channel();
            let _ = worker.send(Job::RetractIdleSends(reply));
            answer
        };
        // The switch should still proceed if the worker is busy. If the job
        // has not started yet it will see that nobody is waiting and skip it.
        let _ = tokio::time::timeout(Duration::from_secs(1), answer).await;
    }

    /// Hand the harness switch's `wrapup.start` to `key`'s worker, as a
    /// command run is handed over: a chat no worker holds gets one when its
    /// saved state exists. The receiver yields the worker's answer.
    pub(crate) fn switch_wrapup(
        &self,
        key: &SessionRef,
    ) -> oneshot::Receiver<crate::session::wrapup_switch::SwitchWrapupAnswer> {
        use crate::session::wrapup_switch::SwitchWrapupAnswer;
        let (reply, answer) = oneshot::channel();
        let mut workers = self.inner.workers.lock().expect("worker map");
        if !workers.contains_key(key)
            && self
                .inner
                .store
                .as_ref()
                .and_then(|store| store.load(key))
                .is_some()
        {
            if let Err(gated) = self.worker_slot(&mut workers, key) {
                let _ = reply.send(SwitchWrapupAnswer::Gated(gated.refusal()));
                return answer;
            }
        }
        match workers.get_mut(key) {
            Some(slot) => {
                let worker = match self.running(slot, key) {
                    Ok(worker) => worker,
                    Err(gated) => {
                        let _ = reply.send(SwitchWrapupAnswer::Gated(gated.refusal()));
                        return answer;
                    }
                };
                if let Err(failed) = worker.send(Job::SwitchWrapup(reply)) {
                    if let Job::SwitchWrapup(reply) = failed.0 {
                        let _ = reply.send(SwitchWrapupAnswer::Unknown);
                    }
                }
            }
            None => {
                let _ = reply.send(SwitchWrapupAnswer::Unknown);
            }
        }
        answer
    }

    /// After a mover in this process wrote a chat's move records: learn them
    /// as a Setup learns them ([`Module::setup`]), and drop the old name's
    /// worker, app projection and Setup data, so nothing goes on serving a
    /// moved or half-moved chat under its old name. `moves` was read from
    /// the destination's fence on the caller's own connection.
    pub(crate) fn learn_local_moves(&self, moves: crate::agent_data::gate::SetupMoves) {
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        for source in self.inner.journal.gate().learn_setup_moves(moves) {
            self.drop_session_locked(&mut set_up, &source, SessionDrop::LocalMove);
        }
    }

    /// Before a harness switch's mover starts on chats it already holds:
    /// wait until every worker of either name (harness and session id, any
    /// runner) is parked, then, at an instant when none is unparked, run
    /// `parked` (the caller turns its hold into the run hold that stops
    /// serving the chats) and discard every worker of either name, its
    /// in-memory session and Setup data, without a save. The wait is a park,
    /// as an agent-data freeze uses: a worker answers it only once it takes
    /// it off its queue, so the job before it has finished, its save
    /// included. The chats are still served while the move waits, so a
    /// worker can start meanwhile: after the parked workers report, the
    /// workers are collected again under the worker map lock, and newcomers
    /// are parked and waited for in the same `budget`. The parked workers
    /// are let go only after the discard is queued, so their next job is the
    /// discard. False when the budget ends first; then `parked` does not
    /// run, nothing is discarded and the parked workers go on.
    pub(crate) async fn quiesce_chats(
        &self,
        names: &[(String, String)],
        budget: Duration,
        parked: impl FnOnce(),
    ) -> bool {
        let named = |key: &SessionRef| {
            names
                .iter()
                .any(|(harness, session)| &key.harness == harness && &key.session == session)
        };
        let deadline = tokio::time::Instant::now() + budget;
        // The workers parked so far, by key, with the sender that names the
        // worker (a key's slot may be a newer worker than the one parked).
        let mut held: Vec<(SessionRef, mpsc::UnboundedSender<Job>, oneshot::Sender<()>)> =
            Vec::new();
        let mut parked = Some(parked);
        loop {
            // Checked here too: parks that answer at once must not keep the
            // loop going past the budget.
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            let mut reached = Vec::new();
            {
                let mut set_up = self.inner.set_up.lock().expect("setup sessions");
                let mut workers = self.inner.workers.lock().expect("worker map");
                let newcomers: Vec<(SessionRef, mpsc::UnboundedSender<Job>)> = workers
                    .iter()
                    .filter_map(|(key, slot)| match slot {
                        Slot::Running(jobs)
                            if named(key)
                                && !held.iter().any(|(_, parked, _)| parked.same_channel(jobs)) =>
                        {
                            Some((key.clone(), jobs.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                if newcomers.is_empty() {
                    // Every worker of either name is parked (or quiet):
                    // take the run hold and discard them, all under the
                    // worker map lock, so no worker starts in between.
                    (parked.take().expect("runs once"))();
                    let keys: Vec<SessionRef> =
                        workers.keys().filter(|key| named(key)).cloned().collect();
                    for key in &keys {
                        self.drop_session_in(
                            &mut set_up,
                            &mut workers,
                            key,
                            SessionDrop::LocalMove,
                        );
                    }
                    drop(workers);
                    drop(set_up);
                    drop(held);
                    return true;
                }
                for (key, jobs) in newcomers {
                    let (at, here) = oneshot::channel();
                    let (release, until) = oneshot::channel();
                    // A worker that ended meanwhile drops its answer: it runs
                    // nothing.
                    if jobs.send(Job::Park { at, until }).is_ok() {
                        reached.push(here);
                    }
                    held.push((key, jobs, release));
                }
            }
            #[cfg(test)]
            {
                let pause = WHILE_QUIESCING
                    .lock()
                    .unwrap()
                    .as_mut()
                    .and_then(|hook| hook());
                if let Some(pause) = pause {
                    tokio::time::sleep(pause).await;
                }
            }
            let all = tokio::time::timeout_at(deadline, async {
                for here in reached {
                    let _ = here.await;
                }
            })
            .await;
            if all.is_err() {
                // Dropping `held` lets the parked workers go on.
                return false;
            }
        }
    }

    /// An app read, refused for a session a move holds before the
    /// projection is asked.
    pub async fn app_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        self.app_gate(&params)?;
        if method == crate::app_read::docs::METHOD {
            // A proposal read stores the status the documents show, so it is
            // answered from the writable store, not the read-only replica.
            let known = match params.get("project").and_then(Value::as_str) {
                Some(project) => self.inner.app_read.knows_project(project).await,
                None => false,
            };
            return crate::app_read::docs::read(self.inner.db.as_deref(), known, &params);
        }
        if method == crate::app_read::FIT_METHOD {
            let result = self.inner.app_read.read(method, params.clone()).await?;
            // A move may begin while the fit lane is counting memories.
            self.app_gate(&params)?;
            return Ok(result);
        }
        if !matches!(method, "context.head" | "context.head_section") {
            return self.inner.app_read.read(method, params).await;
        }
        let result = self.inner.app_read.read(method, params.clone()).await;
        match result {
            Err(refusal) if refusal.code == "head_not_ready" => {
                crate::app_read::idle::fetch(
                    &self.inner.app_read,
                    self.inner.client.as_ref(),
                    method,
                    params,
                )
                .await
            }
            result => result,
        }
    }

    /// An app watch, refused when it names a session a move holds.
    pub async fn app_watch(
        &self,
        caller: String,
        params: Value,
    ) -> Result<crate::app_read::Subscription, cortexkit_role_compaction::wire::Refusal> {
        self.app_gate(&params)?;
        self.inner.app_read.watch(caller, params).await
    }

    /// Check `session` first, then `scope.session`, then each `sessions`
    /// entry in array order. The first refusal echoes the named reference;
    /// malformed names are left for the read handler to refuse. App reads serve
    /// rows every runner of a session shares, so the gate matches on harness
    /// and session id regardless of the named runner.
    fn app_gate(&self, params: &Value) -> Result<(), cortexkit_role_compaction::wire::Refusal> {
        let gate = self.inner.journal.gate();
        let named = [
            params.get("session"),
            params.get("scope").and_then(|scope| scope.get("session")),
        ];
        let listed = params
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for session in named.into_iter().flatten().chain(listed) {
            let (Some(harness), Some(id)) = (
                session.get("harness").and_then(Value::as_str),
                session.get("session").and_then(Value::as_str),
            ) else {
                continue;
            };
            gate.check_any_runner(harness, id).map_err(|gated| {
                // A chat being deleted is answered as one this module does
                // not hold.
                if gated.retired {
                    return crate::app_read::error(
                        "session_not_found",
                        "No session matches the reference.",
                    );
                }
                let mut refusal = gated.refusal();
                // The gate's detail is an object today. If that ever changes,
                // the refusal goes out as the gate made it: an app read must
                // never take the module down over a missing extra field.
                if let Some(detail) = refusal
                    .detail
                    .get_or_insert_with(|| Value::Object(Default::default()))
                    .as_object_mut()
                {
                    detail.entry("session").or_insert_with(|| session.clone());
                }
                refusal
            })?;
        }
        Ok(())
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
    /// its jobs meet the gate in the worker.
    fn worker_slot<'w>(
        &self,
        workers: &'w mut HashMap<SessionRef, Slot>,
        key: &SessionRef,
    ) -> Result<&'w mut Slot, crate::agent_data::gate::Gated> {
        match workers.entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(slot) => Ok(slot.into_mut()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                self.inner.journal.gate().check(key)?;
                Ok(slot.insert(self.spawn_worker(key.clone())))
            }
        }
    }

    /// Run the jobs the session's worker held while a move held the
    /// session. Jobs stay held while the move still holds it; a session
    /// with no worker, or a quiet one, holds nothing.
    pub fn resume(&self, session: &SessionRef) {
        let _ = self.send_running(session, Job::Resume);
    }

    /// Finish, in the background, every install of a move the journal
    /// records as started ([`crate::agent_data::Service::recover`]). It
    /// runs at every start, whether or not this build serves moves.
    pub fn spawn_move_recovery(&self) {
        let module = self.clone();
        tokio::spawn(async move { module.inner.agent_data.recover(&module).await });
    }

    /// Queue interrupted wrap-ups once the module can reach their runners.
    /// The scan does not hold the store connection that chat jobs use.
    pub async fn resume_saved_wrapups(&self) {
        let Some(store) = &self.inner.store else {
            return;
        };
        let path = store.path.clone();
        let keys = tokio::task::spawn_blocking(move || Store::saved_wrapups(&path))
            .await
            .map_err(|error| error.to_string())
            .and_then(|keys| keys.map_err(|error| error.to_string()));
        let keys = match keys {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: could not read saved wrap-ups at startup");
                return;
            }
        };
        for key in keys {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let gate = self.inner.journal.gate();
            if gate.check(&key).is_err() || gate.switch_runs(&key.harness, &key.session) {
                continue;
            }
            if let Ok(slot) = self.worker_slot(&mut workers, &key) {
                if let Ok(worker) = self.running(slot, &key) {
                    let _ = worker.send(Job::ResumeWrapup);
                }
            }
        }
    }

    /// The module installed the session's rows here (an agent-data move or
    /// restore, a legacy import, a harness switch's move): the app reads
    /// know the session from now on, before its first Setup.
    pub(crate) fn app_installed(&self, session: &SessionRef) {
        self.inner.app_read.installed(session);
    }

    /// Drop what this process keeps for a session a move took over: its
    /// worker, which discards the jobs it held, its Setup, its cached
    /// project, and what the app reads hold for it (its projection, message
    /// index and captured request heads). For a session whose rows were
    /// `replaced` by an install, the cached project and the app reads'
    /// projection of the session under any runner go too: context and app
    /// reads match a session by harness and id, and both would otherwise
    /// answer from the rows the install replaced. A retired agent's session
    /// is dropped the same way before its rows are deleted.
    fn drop_session(&self, session: &SessionRef, cut: &str, cause: Dropped) {
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        let cause = match cause {
            Dropped::Replaced => SessionDrop::Replaced(cut),
            Dropped::Released => SessionDrop::Released(cut),
            Dropped::Retired => SessionDrop::Retired,
        };
        self.drop_session_locked(&mut set_up, session, cause);
    }

    fn drop_session_locked(
        &self,
        set_up: &mut HashMap<SessionRef, SetUp>,
        session: &SessionRef,
        cause: SessionDrop<'_>,
    ) {
        let mut workers = self.inner.workers.lock().expect("worker map");
        self.drop_session_in(set_up, &mut workers, session, cause);
    }

    /// [`Module::drop_session_locked`] for a caller that already holds the
    /// worker map lock (taken after the Setup lock, as everywhere).
    fn drop_session_in(
        &self,
        set_up: &mut HashMap<SessionRef, SetUp>,
        workers: &mut HashMap<SessionRef, Slot>,
        session: &SessionRef,
        cause: SessionDrop<'_>,
    ) {
        // The app projection was built from the rows and views the move
        // took away or replaced. Do not let a later read reuse it.
        use crate::app_read::ForgetScope;
        let scope = match cause {
            SessionDrop::LocalMove => ForgetScope::MovedAway,
            SessionDrop::Replaced(_) => ForgetScope::SharedRows,
            _ => ForgetScope::Runner,
        };
        self.inner.app_read.forget_session(session, scope);
        Self::forget_setup(&self.inner, set_up, session, cause);
        let (cut, dropped) = match cause {
            SessionDrop::Released(cut) => (Some(cut), Some(Dropped::Released)),
            SessionDrop::Replaced(cut) => (Some(cut), Some(Dropped::Replaced)),
            SessionDrop::Retired => (None, Some(Dropped::Retired)),
            _ => (None, None),
        };
        let discard = |slot: &Slot| {
            // A quiet session has no worker: what it kept goes with its slot.
            if let Slot::Running(worker) = slot {
                let _ = worker.send(Job::Discard {
                    cut: cut.map(str::to_owned),
                    cause: dropped,
                });
            }
        };
        if matches!(cause, SessionDrop::LocalMove) {
            workers.retain(|key, slot| {
                let drop = cause.matches(key, session);
                if drop {
                    discard(slot);
                }
                !drop
            });
        } else if let Some(slot) = workers.remove(session) {
            discard(&slot);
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

    /// Context reads use a separate read-only worker so they cannot delay session work.
    pub fn context_read(&self) -> &crate::context_read::ContextRead {
        &self.inner.context_read
    }

    /// `context.recent`, once the context read service admitted it, asked of
    /// the session's worker: only the worker holds the session's transcript
    /// index. The request names no runner, so a live worker of the harness
    /// and session answers, the first by runner name when several do. When
    /// no worker is live but sessions.db holds the session's saved state, a
    /// worker is started for it, as for a command run, and the read restores
    /// the session from that state.
    pub(crate) async fn recent(
        &self,
        recent: crate::context_read::Recent,
    ) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
        // A quiet session's slot counts as live: sending to it resumes the
        // session from what it kept, as for any other job.
        let live = self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .filter(|key| key.harness == recent.harness && key.session == recent.session)
            .min_by(|a, b| a.runner.cmp(&b.runner))
            .cloned();
        let key = match live {
            Some(key) => key,
            None => self
                .inner
                .context_read
                .saved_runners(&recent)
                .await?
                .into_iter()
                .map(|runner| SessionRef::new(runner, &recent.harness, &recent.session))
                .find(|key| {
                    self.inner
                        .store
                        .as_ref()
                        .is_some_and(|store| store.load(key).is_some())
                })
                .ok_or_else(crate::context_read::unknown_session)?,
        };
        let worker = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, &key)
                .map_err(|gated| gated.refusal())?;
            self.running(slot, &key).map_err(|gated| gated.refusal())?
        };
        let (reply, answer) = oneshot::channel();
        // A worker that stops before answering was released by a move; the
        // caller's next read finds the session gone or held.
        worker
            .send(Job::Recent {
                budget: recent.budget,
                reply,
            })
            .map_err(|_| crate::context_read::transcript_pending())?;
        answer
            .await
            .map_err(|_| crate::context_read::transcript_pending())?
    }

    /// Wait for eventual message search indexing, outside the session worker.
    pub async fn search_idle(&self, session: &SessionRef) -> Result<(), String> {
        match &self.inner.search {
            Some(search) => search.idle(session).await,
            None => Ok(()),
        }
    }

    /// Best-effort checkpointing after the serving connection ends. Queue all
    /// sessions first, so one busy runner cannot keep the others from flushing.
    pub async fn flush_app_snapshots(&self) {
        let answers: Vec<_> = {
            let workers = self.inner.workers.lock().expect("worker map");
            // A quiet session saved everything before its worker stopped.
            workers
                .values()
                .filter_map(|slot| {
                    let Slot::Running(worker) = slot else {
                        return None;
                    };
                    let (reply, answer) = oneshot::channel();
                    worker
                        .send(Job::AppCheckpoint { flush: Some(reply) })
                        .ok()
                        .map(|()| answer)
                })
                .collect()
        };
        // The daemon may force an exit after its drain budget. A stuck session
        // must not extend process shutdown; signal termination has no flush hook.
        if tokio::time::timeout(Duration::from_secs(2), async {
            for answer in answers {
                let _ = answer.await;
            }
        })
        .await
        .is_err()
        {
            tracing::warn!("ck-mc: timed out flushing app checkpoints on shutdown");
        }
    }

    #[cfg(feature = "notice-cost-timing")]
    pub fn pause_search_measurement(&self, paused: bool) {
        if let Some(search) = &self.inner.search {
            search.pause(paused);
        }
    }

    /// `compaction.setup` for the session `route` is bound to. Answers at
    /// once; the session reads its transcript afterwards, on its worker.
    pub fn setup(&self, route: Route, request: SetupRequest) -> Result<SetupAnswer, ModuleError> {
        use crate::agent_data::gate::SetupMoves;

        let gate = self.inner.journal.gate();
        gate.check_journal(&route.session)
            .map_err(ModuleError::Gated)?;
        // The worker reads the move fence too late to refuse Setup. Read
        // the fence before taking the Setup lock or creating any live state.
        let local = self.inner.db.as_ref().and_then(|db| {
            match db.with_connection(|conn| SetupMoves::read(conn, &route.session)) {
                Ok(moves) => Some(moves),
                Err(error) => {
                    tracing::warn!(
                        session = %route.session.session,
                        %error,
                        "ck-mc: session: could not read its local move fence at Setup"
                    );
                    None
                }
            }
        });
        // Record the epoch and queue Setup under the lock that checks and
        // queues runner notices and `compaction.ride` requests for a view.
        // The same lock protects forgetting Setup data when a session is
        // dropped or moved away, or its idle transcript and view expire.
        // Register the new project and folder under that lock too.
        #[cfg(test)]
        if let Some(attempted) = SETUP_LOCK_ATTEMPT.take() {
            // Confirm contention at the lock itself, not just at thread start.
            assert!(matches!(
                self.inner.set_up.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            let _ = attempted.send(());
        }
        let mut set_up = self.inner.set_up.lock().expect("setup sessions");
        if let Some(local) = local {
            for source in gate.learn_setup_moves(local) {
                self.drop_session_locked(&mut set_up, &source, SessionDrop::LocalMove);
            }
        }
        self.admit(&route.session)?;
        let features = preset::features(&request.preset)
            .ok_or_else(|| ModuleError::UnknownPreset(request.preset.clone()))?;
        let preset = crate::catalog::Preset::parse(&request.preset).expect("validated preset");
        self.inner.client.runner_setup(&route.session.runner);
        if let Some(project) = &route.project {
            self.inner
                .dreamer_folders
                .lock()
                .expect("dreamer folders")
                .forgotten
                .remove(&project.id);
            self.inner
                .session_projects
                .lock()
                .expect("session projects")
                .insert(route.session.clone(), project.clone());
            self.inner
                .app_read
                .session_seen(&route.session, project, &request.preset);
            self.touch(&route.session);
            self.inner.legacy_wake.saw(&project.id);
        }
        project_packs::remember_folder(&self.inner, &route, true);
        let key = route.session.clone();
        let epoch = request.statement_epoch.clone();
        {
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, &key)
                .map_err(ModuleError::Gated)?;
            self.running(slot, &key)
                .map_err(ModuleError::Gated)?
                .send(Job::Setup(route, request, features))
                .map_err(|_| ModuleError::Stopped)?;
        }
        set_up.insert(key, SetUp { epoch, preset });
        self.inner
            .setup_count
            .store(set_up.len(), Ordering::Relaxed);
        Ok(SetupAnswer::Ready)
    }

    /// Whether a notice or ride (`kind`) with `conditions` belongs to the
    /// statement epoch of the session's newest Setup, as `set_up` records
    /// it, checked as the statement arrives, before anything else (see the
    /// `statement_order` module). `None` when the session was not set up in
    /// this process. A statement that does not belong is logged here, once.
    /// The caller holds the `set_up` lock and keeps holding it while it
    /// queues an admitted statement.
    fn epoch_verdict(
        set_up: &HashMap<SessionRef, SetUp>,
        session: &SessionRef,
        kind: &str,
        conditions: &cortexkit_role_compaction::notice::Conditions,
    ) -> Option<bool> {
        let held = set_up.get(session)?;
        let admitted = crate::session::epoch_admits(held.epoch.as_deref(), conditions);
        if !admitted {
            tracing::info!(
                session = %session.session,
                %kind,
                statement_epoch = ?conditions.statement_epoch,
                statement_seq = ?conditions.statement_seq,
                setup_epoch = ?held.epoch,
                "ck-mc: session: dropped a statement from a different epoch; asking the runner to set the session up again"
            );
        }
        Some(admitted)
    }

    /// [`Self::epoch_verdict`] under its own lock, for tests that check a
    /// statement and queue it in two steps.
    #[cfg(test)]
    fn statement_admitted(
        &self,
        session: &SessionRef,
        kind: &str,
        conditions: &cortexkit_role_compaction::notice::Conditions,
    ) -> Option<bool> {
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        Self::epoch_verdict(&set_up, session, kind, conditions)
    }

    /// `compaction.notice`. Answers at once; the work runs afterwards. A
    /// session ck-mc does not know (it restarted since the runner's Setup)
    /// asks the runner to call Setup again.
    pub fn notice(
        &self,
        session: &SessionRef,
        request: NoticeRequest,
    ) -> Result<NoticeAnswer, ModuleError> {
        self.admit(session)?;
        // The epoch comes first: a notice from another Setup's epoch is
        // dropped before it can advance anything, its notice number
        // included. A session not set up in this process asks for Setup too.
        // Checked and queued under the lock a Setup is recorded and queued
        // under (see `setup`).
        let set_up = self.inner.set_up.lock().expect("setup sessions");
        match Self::epoch_verdict(&set_up, session, "notice", &request.conditions) {
            Some(true) => {}
            None | Some(false) => return Ok(NoticeAnswer::SetupRequired),
        }
        let sent = self.send(session, Job::Notice(request));
        drop(set_up);
        match sent {
            Ok(()) => {
                self.touch(session);
                Ok(NoticeAnswer::Received)
            }
            Err(ModuleError::UnknownSession) => Ok(NoticeAnswer::SetupRequired),
            Err(error) => Err(error),
        }
    }

    /// `compaction.ride`: a view for the coming request, or nothing, within
    /// the runner's deadline. A ride that misses its deadline answers
    /// nothing; the runner then sends with the view it has.
    pub async fn ride(
        &self,
        session: &SessionRef,
        request: RideRequest,
    ) -> Result<RideAnswer, ModuleError> {
        self.admit(session)?;
        let deadline = Duration::from_millis(request.deadline_ms);
        let (reply, answer) = oneshot::channel();
        {
            // A ride from another Setup's epoch is refused as for a session
            // ck-mc does not hold, which makes a live runner set it up
            // again. For a session not set up in this process, a ride
            // naming an epoch or a stamp is refused the same way; one naming
            // neither goes to the session's worker, if there is one, as it
            // always did. Checked and queued under the lock a Setup is
            // recorded and queued under (see `setup`), released before the
            // answer is awaited.
            let unordered = request.conditions.statement_epoch.is_none()
                && request.conditions.statement_seq.is_none();
            let set_up = self.inner.set_up.lock().expect("setup sessions");
            match Self::epoch_verdict(&set_up, session, "ride", &request.conditions) {
                Some(true) => {}
                None if unordered => {}
                None | Some(false) => return Err(ModuleError::UnknownSession),
            }
            self.send(session, Job::Ride(request, reply))?;
        }
        match tokio::time::timeout(deadline, answer).await {
            Ok(Ok(Ok(Some(view)))) => Ok(RideAnswer::View { view }),
            Ok(Ok(Ok(None))) | Err(_) => Ok(RideAnswer::Nothing),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(ModuleError::Stopped),
        }
    }

    /// The `tool.catalog` answer for a plan item, as RFC 8785 canonical
    /// JSON: the tools a preset gets and their guidance text, from the
    /// project's configuration when the route's scope names a project, else
    /// the user's alone. It depends on no session, so it never waits on one.
    pub fn catalog(
        &self,
        project_root: Option<&str>,
        arguments: &Value,
    ) -> Result<Vec<u8>, crate::catalog::CatalogError> {
        self.catalog_for_project(project_root, None, arguments)
    }

    pub(crate) fn catalog_for_project(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
        arguments: &Value,
    ) -> Result<Vec<u8>, crate::catalog::CatalogError> {
        let config = self
            .inner
            .config
            .catalog_for_project(project_root, project_id);
        crate::catalog::catalog_answer_bytes(arguments, &config)
    }

    /// The preset and compacting state a tool call on the chat's own route is
    /// served with, read without starting or waking the chat's worker. A
    /// Setup in this process names the preset, and a set-up chat compacts.
    /// Otherwise the saved row decides, as it does when a tool call restores
    /// the chat before its next Setup: a saved chat compacts with its saved
    /// preset (`head` when the row names none), and a chat with no row only
    /// uses tools, under the `head` preset a tools-only session gets.
    pub(crate) fn chat_tool_selection(
        &self,
        session: &SessionRef,
    ) -> (crate::catalog::Preset, bool) {
        if let Some(held) = self
            .inner
            .set_up
            .lock()
            .expect("setup sessions")
            .get(session)
        {
            return (held.preset, true);
        }
        match self
            .inner
            .store
            .as_ref()
            .and_then(|store| store.load(session))
        {
            Some(durable) => (
                durable
                    .preset
                    .as_deref()
                    .and_then(crate::catalog::Preset::parse)
                    .unwrap_or(crate::catalog::Preset::Head),
                true,
            ),
            None => (crate::catalog::Preset::Head, false),
        }
    }

    /// A `ctx_*` tool call from a session's model, on the session's tool
    /// route. A session that never had a Setup is one Magic Context only
    /// serves tools to ([`Session::tools_only`]); its first call starts its
    /// worker.
    pub async fn tool(
        &self,
        route: &Route,
        name: &str,
        input: Value,
    ) -> Result<String, ModuleError> {
        self.tool_at(route, name, input, false, std::time::Instant::now())
            .await
    }

    /// [`Module::tool`] for a call the transport received at `arrived`. A
    /// `ctx_search` or `ctx_memory` call that took
    /// [`crate::tool_timing::SLOW`] or longer from then is logged with the
    /// time each of its steps took, the wait for the session's worker
    /// included ([`crate::tool_timing`]). `fork` marks a call carrying the
    /// tool-provider role's `fork_id`, which the transport admits only for
    /// the tools the catalog marks read-only.
    pub async fn tool_at(
        &self,
        route: &Route,
        name: &str,
        input: Value,
        fork: bool,
        arrived: std::time::Instant,
    ) -> Result<String, ModuleError> {
        self.admit(&route.session)?;
        // Tests stop an admitted call here, before the worker-map lock, to
        // force a move's hold in between.
        #[cfg(test)]
        {
            let hook = {
                let mut hook = AFTER_TOOL_ADMIT.lock().unwrap();
                if hook.as_ref().is_some_and(|(key, ..)| key == &route.session) {
                    hook.take()
                } else {
                    None
                }
            };
            if let Some((_, reached, release)) = hook {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        let (reply, answer) = oneshot::channel();
        if name == "ctx_memory" {
            project_packs::remember_folder(&self.inner, route, false);
        }
        {
            let key = &route.session;
            let mut workers = self.inner.workers.lock().expect("worker map");
            let slot = self
                .worker_slot(&mut workers, key)
                .map_err(ModuleError::Gated)?;
            let worker = self.running(slot, key).map_err(ModuleError::Gated)?;
            let mut timing = Box::new(crate::tool_timing::ToolTiming::new(arrived));
            timing.mark("route");
            worker
                .send(Job::Tool {
                    route: route.clone(),
                    name: name.to_owned(),
                    input,
                    fork,
                    reply,
                    timing,
                })
                .map_err(|_| ModuleError::Stopped)?;
        }
        answer.await.map_err(|_| ModuleError::Stopped)?
    }

    /// The `pre_user` hook: what to add to a person's message, within
    /// [`PRE_USER_BUDGET`]. A session ck-mc does not know, or an answer that
    /// misses the budget, adds nothing: the message is never held up. The
    /// hook cannot refuse, so a session a move holds gets nothing added.
    pub async fn pre_user(&self, session: &SessionRef, text: &str, now: u64) -> Addition {
        if self.admit(session).is_err() {
            return Addition::default();
        }
        let (reply, answer) = oneshot::channel();
        let job = Job::PreUser {
            text: text.to_owned(),
            now,
            reply,
        };
        if self.send(session, job).is_err() {
            return Addition::default();
        }
        tokio::time::timeout(PRE_USER_BUDGET, answer)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    /// Wait until the session's worker has handled every job sent before,
    /// and every summarizer run has ended and been handled. Tests use it to
    /// make a run deterministic, the way a real runner's model time gives
    /// ck-mc time to finish.
    pub async fn idle(&self, session: &SessionRef) -> Result<(), ModuleError> {
        self.idle_foreground(session).await?;
        self.search_idle(session).await.map_err(ModuleError::Tool)
    }

    #[cfg(test)]
    pub(crate) async fn historian_idle(&self) -> Option<Result<(), String>> {
        self.inner.search.as_ref().unwrap().historian_idle().await
    }

    /// Drain foreground work only. Background indexing is fenced separately
    /// when a test needs search results rather than an applied compaction view.
    pub async fn idle_foreground(&self, session: &SessionRef) -> Result<(), ModuleError> {
        loop {
            self.barrier(session)?
                .await
                .map_err(|_| ModuleError::Stopped)?;
            if *self.inner.summaries_running.lock().expect("summary count") == 0 {
                // A run that just ended queued its result before the count
                // dropped; one more round handles it.
                return self
                    .barrier(session)?
                    .await
                    .map_err(|_| ModuleError::Stopped);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn retry_test_barrier(&self, session: &SessionRef) -> bool {
        self.barrier(session).unwrap().await.unwrap();
        self.inner.runs.running(session)
    }

    #[cfg(test)]
    pub(crate) fn stretches_quiet_for_test(&self) -> bool {
        self.inner.worker_stretches_quiet.load(Ordering::Relaxed)
    }

    /// One upkeep round: workspace embedding, then each project with a Setup
    /// or notice in the last hour. Returns only the project reports.
    pub async fn run_upkeep(&self) -> Vec<(String, crate::upkeep::Report)> {
        let Some(db) = self.inner.db.clone() else {
            return Vec::new();
        };
        // Workspace facts can outlive every session in their source project.
        // Use only the user's settings; a project overlay can tune its own
        // embedding requests, but must not apply to other projects' facts.
        let user = self.inner.config.resolve(None, "", 0);
        let workspace_embedded = crate::upkeep::run_workspace(&db, &user).await;
        if workspace_embedded > 0 {
            tracing::info!(
                embedded_count = %workspace_embedded,
                "ck-mc: upkeep embedded workspace memories"
            );
        }
        let now = now_ms();
        let projects: Vec<(String, String)> = {
            let mut active = self.inner.active_projects.lock().expect("active projects");
            active.retain(|_, (_, seen)| now - *seen <= crate::upkeep::PROJECT_TTL_MS);
            let mut projects: Vec<_> = active
                .iter()
                .map(|(id, (root, _))| (id.clone(), root.clone()))
                .collect();
            projects.sort();
            projects
        };
        let mut reports = Vec::new();
        for (id, root) in projects {
            // Upkeep reads no per-model setting, so no model is named.
            let settings = self
                .inner
                .config
                .resolve_for_project(Some(&root), Some(&id), "", 0);
            let plan = crate::upkeep::Plan::from_settings(&settings);
            // Only sessions registered in this process belong to this upkeep
            // scope. After a restart their persisted summaries wait until the
            // session registers again; a harness name alone never proves ownership.
            // A session a move holds is skipped: its rows are being moved.
            let owned = || {
                self.inner
                    .session_projects
                    .lock()
                    .expect("session projects")
                    .iter()
                    .filter(|(key, project)| {
                        project.id == id
                            && self
                                .inner
                                .journal
                                .gate()
                                .check_any_runner(&key.harness, &key.session)
                                .is_ok()
                    })
                    .map(|(key, _)| (key.harness.clone(), key.session.clone()))
                    .collect()
            };
            let report = crate::upkeep::run_project_scoped(
                &db,
                &id,
                Path::new(&root),
                &plan,
                &now_ms,
                &owned,
            )
            .await;
            if report != crate::upkeep::Report::default() {
                tracing::info!(project = %id, ?report, "ck-mc: upkeep finished for a project");
            }
            reports.push((id, report));
        }
        reports
    }

    /// Run upkeep every [`crate::upkeep::INTERVAL`], the first time after a
    /// short quiet period. Without `mc.db` there is nothing to keep up.
    pub fn spawn_upkeep(&self) {
        let Some(path) = self.inner.db.as_ref().map(|db| db.path.clone()) else {
            return;
        };
        crate::upkeep::cjk_reindex::spawn(path.clone());
        let module = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(crate::upkeep::BOOT_QUIET).await;
            let mut stalled = crate::move_in::stalled::Warnings::default();
            loop {
                stalled
                    .check(path.clone(), now_ms(), std::time::Instant::now)
                    .await;
                if let Some(db) = module.inner.db.clone() {
                    // Idle stores must forget expired reviews even when no
                    // operator asks for another review or for status.
                    let _ = tokio::task::spawn_blocking(move || {
                        db.with_connection(|conn| {
                            crate::app_read::project_removal::sweep(conn, now_ms())
                        })
                    })
                    .await;
                }
                module.run_upkeep().await;
                tokio::time::sleep(crate::upkeep::INTERVAL).await;
            }
        });
    }

    /// Drop the in-memory state kept for quiet sessions (their transcript
    /// index and last view) once it has gone unused too long, even when no
    /// new operation arrives to trigger the check.
    pub fn spawn_quiet_carry_sweep(&self) {
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(QUIET_CARRY_SWEEP).await;
                let Some(inner) = inner.upgrade() else { break };
                Self::expire_quiet(&inner, tokio::time::Instant::now());
            }
        });
    }

    fn expire_quiet(inner: &Inner<C>, now: tokio::time::Instant) {
        let expired = {
            let mut set_up = inner.set_up.lock().expect("setup sessions");
            let mut workers = inner.workers.lock().expect("worker map");
            let keys: Vec<_> = workers
                .iter()
                .filter_map(|(key, slot)| match slot {
                    Slot::Quiet(quiet)
                        if now.duration_since(quiet.idle_since) >= QUIET_CARRY_TTL =>
                    {
                        Some(key.clone())
                    }
                    _ => None,
                })
                .collect();
            keys.into_iter()
                .map(|key| {
                    let slot = workers.remove(&key).expect("expired worker");
                    Self::forget_setup(inner, &mut set_up, &key, SessionDrop::Idle);
                    (key, slot)
                })
                .collect::<Vec<_>>()
        };
        // Drop the transcript and view outside the worker lock.
        for (key, slot) in expired {
            let Slot::Quiet(quiet) = slot else {
                unreachable!("only parked carries expire")
            };
            tracing::info!(
                runner = %key.runner,
                harness = %key.harness,
                session = %key.session,
                idle_secs = %now.duration_since(quiet.idle_since).as_secs(),
                "ck-mc: session: dropped its quiet carry after being idle without a job"
            );
        }
    }

    /// Publish the docs-upkeep proposals' bus notices through `notices` in
    /// the dreamer's rounds ([`crate::bus`]). Only the first call takes
    /// effect; a module without one publishes none.
    pub fn publish_docs_notices_with(&self, notices: crate::bus::DocsNotices) {
        let _ = self.inner.docs_notices.set(Arc::new(notices));
    }

    /// Publish the attribution facts' bus events through `events`: right
    /// after each commit that stores a fact, and every unsent one again in
    /// the dreamer's rounds ([`crate::attribution`]). Only the first call
    /// takes effect. Without `mc.db` there are no facts to publish.
    pub fn publish_attribution_with(&self, events: crate::bus::AttributionEvents) {
        let events = Arc::new(events);
        if self
            .inner
            .attribution_events
            .set(Arc::clone(&events))
            .is_err()
        {
            return;
        }
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let wake = Arc::new(tokio::sync::Notify::new());
        db.wake_on_attribution_facts(Arc::clone(&wake));
        tokio::spawn(crate::bus::run_attribution_events(events, db, wake));
    }

    /// Wake other modules on `bus` after each committed change to memories a
    /// session's head can show ([`crate::memory_changed`]). Without
    /// `mc.db` nothing changes.
    pub fn spawn_memory_wakes(&self, bus: Arc<crate::bus::Bus>) {
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let wakes = Arc::new(crate::memory_changed::MemoryWakes::default());
        let publisher = crate::memory_changed::publisher_for(&db, bus, &wakes);
        tokio::spawn(crate::memory_changed::run(publisher, db, wakes));
    }

    /// Share memories with the user's other computers through the hub, in
    /// a build with the `memory-replica` feature ([`crate::replica::live`]):
    /// the hub connection comes from ck-bus over `consumer`, and the box id
    /// from `bus`. `None` in a build without the feature, or without
    /// `mc.db`; stop the task with the module.
    pub fn spawn_replica(
        &self,
        consumer: crate::transport::SharedConsumer,
        bus: Arc<crate::bus::Bus>,
    ) -> Option<crate::replica::live::ReplicaTask> {
        let db = self.inner.db.clone()?;
        let task = crate::replica::live::start(db, consumer, bus, self.inner.sharing.clone())?;
        #[cfg(feature = "memory-replica")]
        let _ = self.inner.replica_health.set(Arc::clone(&task.health));
        Some(task)
    }

    /// Follow Entorhinal's change markers on `bus`
    /// ([`crate::entorhinal_changes`]): each change reads every live
    /// session's workspace again and wakes a legacy project round.
    /// Keep the returned handle until shutdown to keep following the registry.
    pub fn spawn_entorhinal_follow(&self, bus: Arc<crate::bus::Bus>) -> MarkerTask {
        let module = self.clone();
        let state = Arc::clone(&self.inner.entorhinal_watch);
        entorhinal_changes::spawn_marker(bus, state, entorhinal_changes::KEY, move || {
            module.registry_changed();
        })
    }

    /// Apply ready catalog installs on startup and on Entorhinal marker
    /// changes. Keep the handle until shutdown; chat setup never waits for it.
    pub fn spawn_memory_pack_activation(
        &self,
        bus: Arc<crate::bus::Bus>,
    ) -> crate::memory_profile::ActivationTask {
        let module = self.clone();
        crate::memory_profile::activation::spawn(
            Arc::clone(&self.inner.client),
            Arc::clone(&self.inner.packs),
            Arc::clone(&self.inner.pack_activation_wake),
            bus,
            self.inner.db.clone(),
            move || project_packs::wake(&module),
        )
    }

    /// Delete retired agents' chat data ([`crate::retire`]): a round at
    /// start and whenever Entorhinal's agent-identity marker on `bus`
    /// changes. Without `mc.db` nothing runs. Keep the returned handle
    /// until shutdown to keep following the marker.
    pub fn spawn_retire(&self, bus: Arc<crate::bus::Bus>) -> Option<MarkerTask> {
        let retire = self.retire()?;
        tokio::spawn(Arc::clone(&retire).run());
        Some(entorhinal_changes::spawn_marker(
            bus,
            Arc::new(entorhinal_changes::WatchState::for_marker(
                "retired agents' chat data is looked for again",
            )),
            crate::retire::AGENTS_MARKER,
            move || retire.marker_changed(),
        ))
    }

    /// Hold in the move Gate every chat id a retire closed (being deleted
    /// or deleted), so none is served. Read at start, before any request is
    /// served; `Err` when the list can't be read, and then the module must
    /// not serve, since an unread list may name any chat.
    pub fn hold_closed_chats(&self) -> Result<usize, String> {
        let Some(db) = self.inner.db.as_deref() else {
            return Ok(0);
        };
        let closed = db
            .with_connection(|conn| crate::retire::rows::closed(conn))
            .map_err(|error| format!("the chats a retire closed could not be read: {error}"))?;
        let gate = self.inner.journal.gate();
        for (session, state) in &closed {
            let state = if state == "deleting" {
                crate::agent_data::gate::Retired::Deleting
            } else {
                crate::agent_data::gate::Retired::Deleted
            };
            gate.hold_retired(session, state);
        }
        let project_started = db
            .with_connection(|conn| {
                conn.prepare("SELECT session FROM project_removal_chats WHERE state = 'started'")?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| {
                format!("the project removal's started chats could not be read: {error}")
            })?;
        for session in &project_started {
            if !gate.try_hold_erasing(session) {
                return Err("a started project removal conflicts with another chat hold".into());
            }
        }
        Ok(closed.len() + project_started.len())
    }

    /// Stop every loaded chat with id `session` whose data a retire may
    /// delete: drop it from memory, stop its worker and wait until the
    /// worker and every summary or filing run it started have ended, and
    /// drop its pending search work.
    fn stop_retired(&self, session: &str) -> crate::retire::Stopped {
        let mut keys: Vec<SessionRef> = self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .filter(|key| key.session == session)
            .cloned()
            .collect();
        keys.extend(
            self.inner
                .set_up
                .lock()
                .expect("setup sessions")
                .keys()
                .filter(|key| key.session == session)
                .cloned(),
        );
        keys.sort_by(|a, b| (&a.runner, &a.harness).cmp(&(&b.runner, &b.harness)));
        keys.dedup();
        let workers: Vec<_> = {
            let map = self.inner.workers.lock().expect("worker map");
            keys.iter()
                .filter_map(|key| match map.get(key) {
                    Some(Slot::Running(worker)) => Some(worker.clone()),
                    _ => None,
                })
                .collect()
        };
        for key in &keys {
            self.drop_session(key, "", Dropped::Retired);
            if let Some(search) = &self.inner.search {
                search.forget(key);
            }
        }
        let runs = Arc::clone(&self.inner.runs);
        let module = self.clone();
        Box::pin(async move {
            for worker in workers {
                worker.closed().await;
            }
            // A summary or filing run keeps its own guard until it ends; its
            // late writes meet the store's fence meanwhile.
            while keys.iter().any(|key| runs.running(key)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // A job that was running when the chat was dropped may have
            // published it to the app reads or queued search work again.
            for key in &keys {
                module.drop_session(key, "", Dropped::Retired);
                if let Some(search) = &module.inner.search {
                    search.forget(key);
                }
            }
        })
    }

    /// What a retire reaches of this module: its background writer, its
    /// `sessions.db`, the move Gate and its workers.
    pub(crate) fn retire_host(&self) -> Option<crate::retire::ModuleHost> {
        let writer = self.inner.search.as_ref()?.context_writer();
        let module = self.clone();
        Some(crate::retire::ModuleHost {
            writer,
            store: self.inner.store.clone(),
            gate: Arc::clone(self.inner.journal.gate()),
            stop: Box::new(move |session| module.stop_retired(session)),
            journal: Arc::clone(&self.inner.journal),
            discard: {
                let client = Arc::clone(&self.inner.client);
                Box::new(move |session_ref| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        client
                            .door_call(
                                "session.discard",
                                serde_json::json!({"sessionRef": session_ref}),
                                Duration::from_secs(10),
                            )
                            .await
                    })
                })
            },
        })
    }

    /// The retire over this module's stores and workers.
    pub(crate) fn retire(
        &self,
    ) -> Option<
        Arc<crate::retire::Retire<crate::retire::wire::Entorhinal<C>, crate::retire::ModuleHost>>,
    > {
        let host = self.retire_host()?;
        Some(crate::retire::Retire::new(
            crate::retire::wire::Entorhinal {
                client: Arc::clone(&self.inner.client),
            },
            host,
        ))
    }

    /// Whether the watch on Entorhinal's change markers is up.
    #[cfg(test)]
    pub(crate) fn entorhinal_watch_up(&self) -> bool {
        self.inner.entorhinal_watch.is_up()
    }

    #[cfg(test)]
    pub(crate) fn observe_workspace_reads(&self) {
        *self.inner.workspace_reads.lock().unwrap() = Some(Vec::new());
    }

    /// Once the marker is processed, all reads it dispatched have registered
    /// completion receivers, even the ones that have not yet started.
    #[cfg(test)]
    pub(crate) async fn registry_marker_processed(&self) {
        self.inner.entorhinal_watch.observed.notified().await;
        self.pack_follow_reads_finished().await;
    }

    #[cfg(test)]
    async fn pack_follow_reads_finished(&self) {
        let reads = std::mem::take(self.inner.workspace_reads.lock().unwrap().as_mut().unwrap());
        for read in reads {
            read.await.expect("the project context read must finish");
        }
    }

    /// The module's `mc.db`, for tests that watch its writers.
    #[cfg(test)]
    pub(crate) fn context_store(&self) -> Option<&Arc<ContextDb>> {
        self.inner.db.as_ref()
    }

    /// A registry change wakes folder reads for live sessions, the legacy
    /// project round, and the memory pack activation worker.
    pub(crate) fn registry_changed(&self) {
        self.inner.pack_activation_wake.notify_one();
        self.inner.legacy_wake.registry_changed();
        project_packs::wake(self);
    }

    /// Run the dreamer once a minute, the first time after upkeep's quiet
    /// period. Each round reads the pack and workspace of the projects this
    /// process already knows about, then starts the tasks that are due. The
    /// person's `dreamer.disable` stops new runs from the next round.
    pub async fn spawn_dreamer(
        &self,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(), tokio::task::JoinError> {
        let (Some(db), Some(engine)) = (self.inner.db.clone(), self.inner.dreamer.clone()) else {
            return Ok(());
        };
        engine.bind_runtime(runtime);
        let (start_engine, start_db) = (engine.clone(), db.clone());
        // Recover interrupted runs before any request can start another one.
        engine
            .spawn(async move { start_engine.start(&start_db, now_ms()) })
            .await?;
        let module = self.clone();
        let round_engine = engine.clone();
        engine.spawn(async move {
            let engine = round_engine;
            tokio::time::sleep(crate::upkeep::BOOT_QUIET).await;
            loop {
                let settings = module.inner.config.dreamer();
                module
                    .inner
                    .dreamer_enabled
                    .store(settings.is_some(), Ordering::Relaxed);
                let now = now_ms();
                let recovered = engine.start(&db, now);
                if let Some(settings) = settings.filter(|_| recovered) {
                    let checked = module
                        .learn_dreamer_projects(&db, &engine, &settings, now)
                        .await;
                    engine.tick_checked(&db, &module.inner.client, &settings, now, Some(&checked));
                }
                // Unsent proposal notices are retried every round, also
                // after the person switched the dreamer off.
                if let Some(notices) = module.inner.docs_notices.get() {
                    notices.publish(&db, module.inner.client.as_ref()).await;
                }
                // So are unsent attribution facts' events: the wake after a
                // fact's commit finds the bus down, or a fact was stored
                // before a restart.
                if let Some(events) = module.inner.attribution_events.get() {
                    events.publish(&db).await;
                }
                tokio::time::sleep(crate::dreamer::engine::TICK).await;
            }
        });
        Ok(())
    }

    async fn learn_dreamer_projects(
        &self,
        db: &ContextDb,
        engine: &crate::dreamer::engine::Engine,
        settings: &crate::dreamer::engine::Settings,
        now: i64,
    ) -> std::collections::BTreeSet<String> {
        engine
            .refresh_registry_roots(self.inner.client.as_ref())
            .await;
        engine.retain_projects(settings);
        let due = match engine.due_packs(db, settings, now) {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "ck-mc: dreamer: reading due tasks failed");
                return Default::default();
            }
        };
        // Finding the pack lookup folder can run git, so keep it off the async threads.
        let module = self.clone();
        let projects = tokio::task::spawn_blocking(move || module.pack_folders_for_sessions())
            .await
            .expect("finding the dreamer's pack lookup folders");
        let projects: Vec<_> = {
            let mut folders = self.inner.dreamer_folders.lock().expect("dreamer folders");
            folders
                .learned
                .retain(|project, _| settings.runs_for(project));
            for (project, root) in projects
                .into_iter()
                .filter(|(project, _)| settings.runs_for(project))
            {
                if folders.forgotten.get(&project) == Some(&root) {
                    continue;
                }
                if folders
                    .learned
                    .get(&project)
                    .is_none_or(|old| old.root != root)
                {
                    folders.learned.insert(
                        project,
                        DreamerFolder {
                            root,
                            tried: false,
                            usable: false,
                            mismatches: 0,
                        },
                    );
                }
            }
            folders
                .learned
                .iter()
                .filter(|(project, folder)| {
                    !folder.tried
                        || (!folder.usable && !due.scheduled.contains(*project))
                        || due.projects.contains(*project)
                })
                .map(|(project, folder)| (project.clone(), folder.root.clone()))
                .collect()
        };
        let mut checked = std::collections::BTreeSet::new();
        for (project, root) in projects {
            let answer = project_packs::nightly(&self.inner, &project, &root).await;
            let wrong = matches!(&answer, project_packs::Nightly::WrongProject);
            let usable = match answer {
                project_packs::Nightly::Answer(context) => {
                    engine.see_project_context(db, &project, &root, Some(&context), settings, now);
                    engine.see_workspace(&project, context.workspace_id.as_deref());
                    checked.insert(project.clone());
                    crate::memory_categories::pack_state(Some(&context))
                        .reason
                        .is_none()
                }
                project_packs::Nightly::WrongProject | project_packs::Nightly::Unanswered => {
                    engine.see_workspace(&project, None);
                    engine.see_refused_project(
                        &project,
                        "Entorhinal did not answer for the project's memory pack",
                    );
                    false
                }
            };
            let mut folders = self.inner.dreamer_folders.lock().expect("dreamer folders");
            let Some(folder) = folders
                .learned
                .get_mut(&project)
                .filter(|folder| folder.root == root)
            else {
                continue;
            };
            folder.tried = true;
            folder.usable = usable;
            folder.mismatches = if wrong { folder.mismatches + 1 } else { 0 };
            if folder.mismatches == 3 {
                folders.learned.remove(&project);
                folders.forgotten.insert(project.clone(), root);
                drop(folders);
                engine.forget_pack_folder(&project);
            }
        }
        checked
    }

    /// Each project with a session set up in this process, with a folder to
    /// look up its memory pack and workspace and host tasks that read no code.
    /// Prefer a main checkout to a chat's temporary worktree. This folder does
    /// not authorize any task to read a checkout.
    fn pack_folders_for_sessions(&self) -> Vec<(String, String)> {
        let mut projects: std::collections::BTreeMap<String, Vec<(SessionRef, String)>> =
            std::collections::BTreeMap::new();
        for (session, project) in self
            .inner
            .session_projects
            .lock()
            .expect("session projects")
            .iter()
        {
            projects
                .entry(project.id.clone())
                .or_default()
                .push((session.clone(), project.root.clone()));
        }
        projects
            .into_iter()
            .filter_map(|(id, mut sessions)| {
                sessions.sort_by(|(a, _), (b, _)| {
                    (&a.runner, &a.harness, &a.session).cmp(&(&b.runner, &b.harness, &b.session))
                });
                let mut roots: Vec<String> = Vec::new();
                for (_, root) in &sessions {
                    if !roots.contains(root) {
                        roots.push(root.clone());
                    }
                }
                crate::dreamer::branches::project_folder(&roots).map(|folder| (id, folder))
            })
            .collect()
    }

    /// Move keys left by the 0.49 plugin or by a confirmed fleet join, in the
    /// background ([`crate::legacy_projects`]).
    pub fn spawn_legacy_projects(&self, consumer: crate::transport::SharedConsumer) {
        let Some(db) = self.inner.db.clone() else {
            return;
        };
        let client = Arc::clone(&self.inner.client);
        let wake = Arc::clone(&self.inner.legacy_wake);
        tokio::spawn(async move {
            let join_reader = crate::replica::join_history::EntorhinalJoinHistory(consumer);
            tokio::join!(
                crate::legacy_projects::run_for_installs(
                    client.as_ref(),
                    Arc::clone(&db),
                    Arc::clone(&wake)
                ),
                crate::legacy_projects::joins::run(&join_reader, db, wake),
            );
        });
    }

    /// What wakes the legacy project rounds, for the tests.
    #[cfg(test)]
    pub(crate) fn legacy_wake(&self) -> &Arc<crate::legacy_projects::Wake> {
        &self.inner.legacy_wake
    }

    /// Mark the session's project active now.
    fn touch(&self, session: &SessionRef) {
        let project = self
            .inner
            .session_projects
            .lock()
            .expect("session projects")
            .get(session)
            .cloned();
        if let Some(project) = project {
            self.inner
                .active_projects
                .lock()
                .expect("active projects")
                .insert(project.id, (project.root, now_ms()));
        }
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
    /// it kept when the session went quiet. Called under the `workers` lock.
    fn running(
        &self,
        slot: &mut Slot,
        key: &SessionRef,
    ) -> Result<mpsc::UnboundedSender<Job>, crate::agent_data::Gated> {
        if let Slot::Running(worker) = slot {
            return Ok(worker.clone());
        }
        // A quiet slot is not a live worker at claim time. Do not wake it
        // behind an import that now owns its rows.
        let gate = self.inner.journal.gate();
        if gate.import_held(&key.harness, &key.session) {
            gate.check(key)?;
        }
        let (jobs, receiver) = mpsc::unbounded_channel();
        let Slot::Quiet(quiet) = std::mem::replace(slot, Slot::Running(jobs.clone())) else {
            unreachable!("a running slot returned above");
        };
        self.run_worker(key.clone(), &jobs, receiver, Some(*quiet));
        Ok(jobs)
    }

    pub(crate) fn lab_child(
        &self,
        route: &Route,
    ) -> Result<Arc<crate::dreamer::lab::Lab>, crate::dreamer::ChildRouteMiss> {
        self.inner.labs.get(route)
    }

    pub(crate) async fn lab_command(&self, body: &[u8]) -> Result<Value, subc_protocol::ErrorBody> {
        let path = crate::user_commands::dreamer::lab_path(body)?;
        let (Some(live), Some(engine)) = (&self.inner.db, &self.inner.dreamer) else {
            return Err(subc_protocol::ErrorBody::new(
                "unavailable",
                "the dreamer runtime is unavailable",
            ));
        };
        let start =
            crate::dreamer::lab::CommandStart::load(&path, &live.path, self.inner.labs.clone())
                .await
                .map_err(|error| subc_protocol::ErrorBody::new("invalid_params", error))?;
        let config = self.inner.config.clone();
        let reply = serde_json::json!({"outcome": "started", "out_dir": start.out_dir()});
        engine.spawn(start.execute_with(
            self.inner.client.clone(),
            self.inner.labs.clone(),
            live.clone(),
            move |root, project| {
                let settings = config.resolve_for_project(root.to_str(), Some(project), "", 0);
                (settings.embedding, settings.rerank)
            },
        ));
        Ok(reply)
    }

    pub(crate) async fn summary_lab_command(
        &self,
        body: &[u8],
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let path = crate::user_commands::dreamer::lab_path(body)?;
        let source = self
            .inner
            .db
            .as_ref()
            .map(|db| db.path.clone())
            .ok_or_else(|| subc_protocol::ErrorBody::new("unavailable", "mc.db is unavailable"))?;
        let spec = tokio::task::spawn_blocking(move || run::lab::Spec::load(&path))
            .await
            .map_err(|error| subc_protocol::ErrorBody::new("unavailable", error.to_string()))?
            .map_err(|error| subc_protocol::ErrorBody::new("invalid_params", error))?;
        let reply = serde_json::json!({"outcome":"started", "out_dir":spec.out_dir});
        let module = self.clone();
        tokio::spawn(async move {
            run::lab::execute(module.inner.client.as_ref(), &module, &source, spec).await;
        });
        Ok(reply)
    }

    pub(crate) async fn summary_lab_session(
        &self,
        case: &run::lab::Case,
    ) -> Result<run::lab::SessionInput, String> {
        let key = {
            let workers = self.inner.workers.lock().expect("worker map");
            let mut matching = workers.iter().filter(|(key, slot)| {
                key.session == case.session
                    && key.harness == case.harness
                    && matches!(slot, Slot::Running(_))
            });
            let (key, _) = matching
                .next()
                .ok_or("the module does not hold a running worker for this session")?;
            if matching.next().is_some() {
                return Err("the session matches more than one runner".into());
            }
            key.clone()
        };
        let (reply, answer) = oneshot::channel();
        self.send_running(
            &key,
            Job::SummaryLab {
                from: case.from,
                until: case.until,
                reply,
            },
        )
        .map_err(|error| format!("{error:?}"))?;
        tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .map_err(|_| "worker did not answer")?
            .map_err(|_| "worker stopped")?
    }

    #[cfg(test)]
    pub(crate) async fn command_request(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
    ) -> Result<Value, subc_protocol::ErrorBody> {
        self.command_request_with_check(
            principal,
            body,
            crate::user_commands::delete_approval::Check::NoRoute,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) fn stop_delete_at(&self, point: crate::user_commands::owner::DeleteCrash) {
        *self.inner.pending_delete.crash.lock().unwrap() = Some(point);
    }

    #[cfg(test)]
    pub(crate) fn observe_delete_joins(&self) -> mpsc::UnboundedReceiver<()> {
        let (joined, receiver) = mpsc::unbounded_channel();
        *self.inner.pending_delete.joins.lock().unwrap() = Some(joined);
        receiver
    }

    pub(crate) async fn command_request_with_check(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        let result = self.command_request_inner(principal, body, check).await;
        crate::user_commands::audit(body, &result);
        result
    }

    async fn command_request_inner(
        &self,
        principal: &subc_protocol::Principal,
        body: &[u8],
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        use crate::user_commands as commands;
        cortexkit_role_user_commands::check_admission(principal, false, false)?;
        let Some(request) = commands::decode(body)? else {
            return serde_json::to_value(commands::describe())
                .map_err(|_| commands::invalid("reply"));
        };
        let Some(key) = request.key() else {
            return self.owner_command(request, check).await;
        };
        // "Summarize history" previewed for a chat that is not in memory:
        // answered from its saved state, with no worker and no read of the
        // chat's transcript from its runner,
        // because a preview is a local, bounded read.
        if let commands::Request::Preview(preview) = &request {
            if preview.id == "wrapup" {
                if let Some(answer) = self.cold_wrapup_preview(&key, preview) {
                    return answer;
                }
            }
        }
        // A Run restores, from its saved state, a session no worker holds;
        // other commands answer such a session as one ck-mc doesn't hold.
        // A session a move holds is never restored: its worker would only
        // refuse the command, and would then keep the session counted as
        // running in this process until the move ends.
        let restores = matches!(&request, commands::Request::Run(_))
            && !self
                .inner
                .workers
                .lock()
                .expect("worker map")
                .contains_key(&key)
            && self
                .inner
                .store
                .as_ref()
                .and_then(|store| store.load(&key))
                .is_some();
        if restores && self.admit(&key).is_err() {
            return Err(session_moving_command());
        }
        let (reply, answer) = oneshot::channel();
        let unsent = {
            let mut workers = self.inner.workers.lock().expect("worker map");
            if restores && self.worker_slot(&mut workers, &key).is_err() {
                return Err(session_moving_command());
            }
            match workers.get_mut(&key) {
                Some(slot) => {
                    self.running(slot, &key)
                        .map_err(|_| session_moving_command())?
                        .send(Job::Command { request, reply })
                        .map_err(|_| commands::invalid("subject"))?;
                    None
                }
                None => Some(request),
            }
        };
        if let Some(request) = unsent {
            return commands::execute(
                None,
                self.inner.client.as_ref(),
                &Settings::default(),
                request,
            )
            .await;
        }
        answer.await.map_err(|_| commands::invalid("subject"))?
    }

    /// The `wrapup` preview of `key` when no worker holds it and the store
    /// has its saved state: one keyed read of that row and one indexed read
    /// of how many summaries it has and its newest one. `None` (the ordinary
    /// preview answers) for a chat with a worker or without saved state, or
    /// when the summaries could not be read.
    fn cold_wrapup_preview(
        &self,
        key: &SessionRef,
        request: &cortexkit_role_user_commands::ModulePreviewRequest,
    ) -> Option<Result<Value, subc_protocol::ErrorBody>> {
        if self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .contains_key(key)
        {
            return None;
        }
        let keep = match crate::user_commands::messages_to_keep(&request.args) {
            Ok(keep) => keep,
            Err(error) => return Some(Err(error)),
        };
        #[cfg(test)]
        COLD_PREVIEW_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let saved = self.inner.store.as_ref()?.load(key)?;
        // A chat that a move holds closed gets the same refusal as when it
        // is in memory.
        if self.admit(key).is_err() {
            return Some(Err(session_moving_command()));
        }
        #[cfg(test)]
        COLD_PREVIEW_READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let summaries = match self
            .inner
            .db
            .as_ref()?
            .newest_compartment(&key.harness, &key.session)
        {
            Ok(summaries) => summaries,
            Err(error) => {
                tracing::warn!(
                    session = %key.session,
                    %error,
                    "ck-mc: session: reading the summary count for a cold wrap-up preview failed"
                );
                return None;
            }
        };
        Some(crate::user_commands::preview_value(
            crate::session::wrapup_cold::cold_wrapup_preview(&saved, summaries, keep),
        ))
    }

    /// The module's dreamer, for tests that show it a project.
    #[cfg(test)]
    pub(crate) fn dreamer_engine(&self) -> Option<&Arc<crate::dreamer::engine::Engine>> {
        self.inner.dreamer.as_ref()
    }

    /// A command on memories, observations, the dreamer or notes. It runs on
    /// the calling task: each is a few short transactions on `mc.db`,
    /// and its answer is kept in `sessions.db`, not in a session.
    async fn owner_command(
        &self,
        request: crate::user_commands::Request,
        check: crate::user_commands::delete_approval::Check<'_>,
    ) -> Result<Value, subc_protocol::ErrorBody> {
        use crate::user_commands::{self as commands, owner, Request};
        let subject = match &request {
            Request::Preview(request) => &request.subject,
            Request::Run(request) => &request.subject,
        };
        let project_known = match subject {
            cortexkit_role_user_commands::Subject::Project { project_id } => {
                self.inner.app_read.knows_project(project_id).await
            }
            _ => true,
        };
        let context = owner::Context {
            db: self.inner.db.as_ref(),
            store: self.inner.store.as_deref(),
            dreamer: self.inner.dreamer.as_ref(),
            dreamer_settings: self.inner.config.dreamer(),
            client: &self.inner.client,
            project_known,
            gate: Some(self.inner.journal.gate().as_ref()),
        };
        match request {
            Request::Preview(request) => {
                let preview = owner::preview(&context, &request)?;
                preview.check().map_err(|e| e.refusal())?;
                serde_json::to_value(preview).map_err(|_| commands::invalid("reply"))
            }
            Request::Run(request) => {
                let reply =
                    owner::run(&context, &request, &self.inner.pending_delete, check).await?;
                reply.check().map_err(|e| e.refusal())?;
                serde_json::to_value(reply).map_err(|_| commands::invalid("reply"))
            }
        }
    }

    /// A new session's place: a worker that has no session yet.
    fn spawn_worker(&self, key: SessionRef) -> Slot {
        let (jobs, receiver) = mpsc::unbounded_channel::<Job>();
        self.run_worker(key, &jobs, receiver, None);
        Slot::Running(jobs)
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
        tokio::spawn(wrapup_timer::inherit_clock(async move {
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
            // Setups and notices that wait for summaries a resume could not
            // read again, in the order they arrived.
            let mut unread: VecDeque<Job> = VecDeque::new();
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
            loop {
                #[cfg(test)]
                inner.worker_passes.fetch_add(1, Ordering::Relaxed);
                if session.as_mut().is_some_and(Session::take_stretch_check) {
                    stretches.request();
                }
                let retry = session.as_ref().and_then(Session::wrapup_retry_deadline);
                wrapup_timer.set(retry);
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
                        let time_to_rest = if retry.is_some() {
                            !stretches.is_quiet()
                        } else {
                            !finishing_write
                        };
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
                            () = tokio::time::sleep_until(quiet_at), if time_to_rest => {
                                // No further text write starts once the
                                // quiet time has passed.
                                stretches.go_quiet();
                                #[cfg(test)]
                                inner.worker_stretches_quiet.store(true, Ordering::Relaxed);
                                if retry.is_some() || stretches.in_flight() {
                                    continue;
                                }
                                if retry_save && held.is_empty() && unread.is_empty() {
                                    retry_save = !retry_checkpoint(inner.store.as_deref(), session.as_ref(), &mut saved);
                                }
                                let freed = held.is_empty()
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
                        | Job::ProjectPack(..)
                ) {
                    idle_since = None;
                }
                let taken = std::time::Instant::now();
                jobs_run.started(job_kind(&job), taken);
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
                    if resumed.supports_stretch_writes() {
                        stretches.request();
                    }
                    session = Some(resumed);
                    if let Job::Tool { timing, .. } = &mut job {
                        timing.mark("resume");
                    }
                }
                // Nothing runs on summaries a resume could not read again:
                // each such job tries the read first. Setups and notices wait
                // for it, in order; then they run before this job.
                let on_summaries = matches!(
                    &job,
                    Job::Setup(..)
                        | Job::Notice(_)
                        | Job::Ride(..)
                        | Job::Tool { .. }
                        | Job::Command { .. }
                        | Job::SwitchWrapup(_)
                        | Job::ResumeWrapup
                        | Job::SummaryFinished(..)
                        | Job::AccountWait(_)
                );
                if on_summaries {
                    if session
                        .as_mut()
                        .is_some_and(|session| !session.summaries_ready())
                    {
                        hold_unread(job, &mut unread);
                        continue;
                    }
                    if !unread.is_empty() {
                        let rest = std::mem::take(&mut ready);
                        ready.extend(unread.drain(..));
                        ready.push_back(job);
                        ready.extend(rest);
                        continue;
                    }
                }
                // Restore before resolving settings: the first job without a
                // route uses the saved folder and project just like later jobs.
                let mut restored_from = None;
                if session.is_none()
                    && matches!(
                        &job,
                        Job::SwitchWrapup(_)
                            | Job::ResumeWrapup
                            | Job::Command { .. }
                            | Job::Recent { .. }
                    )
                {
                    if let Some(durable) =
                        inner.store.as_ref().and_then(|store| store.load(&held_key))
                    {
                        inner.app_read.activate(&held_key).await;
                        if matches!(&job, Job::Command { .. }) {
                            restored_from = Some(durable.clone());
                        }
                        recent_restore_pending = matches!(&job, Job::Recent { .. });
                        session = Some(Session::restore_cold(
                            &held_key,
                            durable,
                            inner.db.clone(),
                            inner.store.clone(),
                        ));
                    }
                }
                let settings: Settings = match (&job, &session) {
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
                        inner
                            .config
                            .resolve_for_project(root, project, &model_key, usable)
                    }
                    // The first tool call of a session that has no Setup: only
                    // the project's settings matter to its tools.
                    (Job::Tool { route, .. }, None) => route_settings(&inner.config, route, "", 0),
                    // A quiet session answering `pre_user` as it was freed.
                    (_, None) => match &carry {
                        Some(carry) => {
                            let (root, model_key, usable) = carry.config_inputs();
                            let project = carry.config_project_id();
                            inner
                                .config
                                .resolve_for_project(root, project, &model_key, usable)
                        }
                        None => Settings::default(),
                    },
                };
                let settings = &settings;
                let mut wrapup_stop_reply = None;
                let mut wrapup_launch = None;
                let mut publication_settled = false;
                if on_summaries && !matches!(&job, Job::SummaryFinished(..)) {
                    if let Some(session) = session.as_mut().filter(|s| s.has_pending_publication())
                    {
                        if let Some(continuation) = session
                            .retry_summary_publication(
                                inner.client.as_ref(),
                                crate::summary::account_wait::now_ms(),
                            )
                            .await
                        {
                            if let Some(job) = session.turn_two_job(settings, continuation) {
                                start_turn_two(&inner, own.clone(), job, session);
                            }
                        }
                        publication_settled = !session.has_pending_publication();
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
                let refresh_search = matches!(&job, Job::Setup(..) | Job::Notice(..));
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
                if let Job::Setup(_, request, features) = &job {
                    recent_restore_pending = false;
                    // Each Setup names the preset again.
                    subagent = !features.summarizer;
                    if crate::catalog::Preset::parse(&request.preset)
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
                let mut retract_reply = None;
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
                            stretches.resume_from_move();
                        }
                        continue;
                    }
                    Job::RunEnded => {
                        // A later session job clears this flag, even if both
                        // jobs were queued while the worker was blocked.
                        run_ended = true;
                        if let Some(session) = &mut session {
                            if !session.retract_idle_sends(inner.client.as_ref()).await {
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
                                        if matches!(done, SwitchWrapup::Scheduled { .. }) {
                                            if let Some(request) =
                                                session.pending_wrapup_summary(settings)
                                            {
                                                start_summary(
                                                    &inner,
                                                    own.clone(),
                                                    request,
                                                    &held_key,
                                                );
                                            }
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
                    Job::Command { request, reply } => {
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
                                    if let Some(request) = session.pending_wrapup_summary(settings)
                                    {
                                        start_summary(&inner, own.clone(), request, &held_key);
                                    }
                                }
                            }
                        }
                    }
                    Job::ResumeWrapup => {
                        if let Some(session) = &mut session {
                            let gate = inner.journal.gate();
                            if session.bring_up_pending_wrapup(inner.client.as_ref()).await
                                && session.wrapup_retry_deadline().is_none()
                                && gate.check(&held_key).is_ok()
                                && !gate.switch_runs(&held_key.harness, &held_key.session)
                            {
                                if let Some(work) =
                                    inner.stop_sessions.register_wrapup_retry(&held_key)
                                {
                                    if let Some(request) = session.pending_wrapup_summary(settings)
                                    {
                                        start_registered_summary(
                                            &inner,
                                            own.clone(),
                                            request,
                                            &held_key,
                                            Some(work),
                                        );
                                    }
                                }
                            }
                        }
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
                                stretches.resume_from_move();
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
                                    if let Some(job) = session
                                        .retry_summary_publication(inner.client.as_ref(), now)
                                        .await
                                        .and_then(|continuation| {
                                            session.turn_two_job(settings, continuation)
                                        })
                                    {
                                        start_turn_two(&inner, own.clone(), job, session);
                                    }
                                } else if let Some(request) =
                                    session.fire_wrapup_retry(settings, deadline, now)
                                {
                                    wrapup_launch = Some((request, work));
                                }
                            }
                        }
                    }
                    Job::WrapupStop(mark, reply) => {
                        if let Some(session) = &mut session {
                            session.stop_wrapup_retry();
                        } else if let Some(store) = &inner.store {
                            stop_saved_wrapup(store, &held_key);
                        }
                        wrapup_stop_reply = Some((mark, reply));
                    }
                    Job::Setup(route, request, features) => match &mut session {
                        // A session that so far only called tools starts
                        // afresh below, like any new one.
                        Some(existing) if existing.compacting() => {
                            project_packs::ensure(&inner, &route, existing, Some(features), &own)
                                .await;
                            existing
                                .setup(inner.client.as_ref(), settings, &route, &request, features)
                                .await;
                            crate::retire::record_setup(
                                inner
                                    .search
                                    .as_ref()
                                    .map(|search| search.context_writer())
                                    .as_ref(),
                                &route,
                                existing,
                            );
                            // A session a tool call or app read restored before
                            // its first Setup in this process follows an earlier
                            // process's first turn too. One this process set up
                            // before finds none: its own records are never
                            // followed.
                            if let Some(request) =
                                existing.restart_follow(settings, &inner.stop_sessions)
                            {
                                start_summary(&inner, own.clone(), request, &held_key);
                            }
                        }
                        _ => {
                            let mut fresh =
                                Session::new(&route, &request, features, inner.db.clone());
                            // A tools-only chat still has live memory authority
                            // when it gets its first full Setup in the same project.
                            if let Some(old) = session
                                .as_ref()
                                .filter(|old| old.config_project_id() == fresh.config_project_id())
                            {
                                fresh.inherit_memory_context(old);
                            }
                            fresh.use_live_move_gate(Arc::clone(inner.journal.gate()));
                            fresh.set_store(inner.store.clone());
                            fresh.share_refused_reads(&inner.refused_reads);
                            fresh.load_summaries();
                            if let Some(durable) = inner
                                .store
                                .as_ref()
                                .and_then(|store| store.load(&route.session))
                            {
                                fresh.restore(durable);
                            }
                            project_packs::ensure(&inner, &route, &mut fresh, Some(features), &own)
                                .await;
                            fresh
                                .setup(inner.client.as_ref(), settings, &route, &request, features)
                                .await;
                            crate::retire::record_setup(
                                inner
                                    .search
                                    .as_ref()
                                    .map(|search| search.context_writer())
                                    .as_ref(),
                                &route,
                                &mut fresh,
                            );
                            if fresh.supports_stretch_writes() {
                                stretches.request();
                            }
                            // A first turn an earlier module process sent for
                            // this session is followed now, before any pass
                            // could send its chunk again.
                            if let Some(request) =
                                fresh.restart_follow(settings, &inner.stop_sessions)
                            {
                                start_summary(&inner, own.clone(), request, &held_key);
                            }
                            session = Some(fresh);
                        }
                    },
                    Job::Notice(notice) => {
                        if let Some(session) = &mut session {
                            if let Some(request) = session
                                .notice(inner.client.as_ref(), settings, notice)
                                .await
                            {
                                start_summary(&inner, own.clone(), request, &held_key);
                            }
                        }
                    }
                    Job::SummaryFinished(result, counted) => {
                        let progressed = matches!(&*result, Ok(Some(_)));
                        if let Some(session) = &mut session {
                            let continuation = session
                                .summary_finished(
                                    inner.client.as_ref(),
                                    settings,
                                    *result,
                                    crate::summary::account_wait::now_ms(),
                                )
                                .await;
                            if let Some(job) = continuation.and_then(|continuation| {
                                session.turn_two_job(settings, continuation)
                            }) {
                                start_turn_two(&inner, own.clone(), job, session);
                            }
                            // A run that made progress is followed at once by
                            // the next one a numbers floor or a wrap-up still
                            // needs, not by the session's next notice.
                            if progressed && !session.has_pending_publication() {
                                if let Some(request) = session
                                    .pending_numbers_summary(settings)
                                    .or_else(|| session.pending_wrapup_summary(settings))
                                {
                                    start_summary(&inner, own.clone(), request, &held_key);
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
                    Job::Workspace { project, workspace } => {
                        if let Some(session) = &mut session {
                            session.follow_workspace(project.as_deref(), workspace);
                        } else if let Some(carry) = &mut carry {
                            carry.follow_workspace(project.as_deref(), workspace);
                        }
                    }
                    Job::ProjectPack(..) => unreachable!("pack answers bypass work dispatch"),
                    Job::Ride(ride, reply) => {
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
                        if let (Some(store), Some(session), Some(_)) =
                            (&inner.store, session.as_mut(), view.as_ref())
                        {
                            let durable = session.durable_with_witness();
                            match store.save(session.key(), &durable) {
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
                        if session.is_none() {
                            let mut fresh = Session::tools_only(&route, inner.db.clone());
                            fresh.set_store(inner.store.clone());
                            if let Some(durable) = inner
                                .store
                                .as_ref()
                                .and_then(|store| store.load(&route.session))
                            {
                                // Summaries first: restoring checks the saved
                                // state against them.
                                fresh.load_summaries();
                                fresh.restore(durable);
                                fresh.restore_for_tools(inner.client.as_ref()).await;
                                timing.mark("restore");
                            }
                            session = Some(fresh);
                        }
                        let session = session.as_mut().expect("tool session");
                        let (root, model, usable) = session.config_inputs();
                        let project = session.config_project_id();
                        let settings = inner
                            .config
                            .resolve_for_project(root, project, &model, usable);
                        let config = inner.config.catalog_for_tool_call(root, project);
                        timing.mark("config");
                        let answer = if !session.serves_tool(&name, &config) {
                            Err(ModuleError::UnknownTool(name.clone()))
                        } else if name == "ctx_memory" && !settings.memory_enabled {
                            Err(ModuleError::Tool(
                                "Cross-session memory is disabled for this project.".into(),
                            ))
                        } else {
                            if name == "ctx_memory" {
                                project_packs::ensure(&inner, &route, session, None, &own).await;
                                timing.mark("memory_context");
                            }
                            let dreamer = (name == "ctx_memory"
                                && matches!(input["action"].as_str(), Some("accept" | "keep")))
                            .then(|| inner.config.keeper_tool_settings());
                            session
                                .tool_timed(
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
                                .await
                                .map_err(ModuleError::Tool)
                        };
                        let _ = reply.send(answer);
                        // After the answer has left, so writing the line
                        // never delays it.
                        if matches!(name.as_str(), "ctx_search" | "ctx_memory") {
                            timing.log(&name, &held_key, &input, &jobs_run);
                        }
                    }
                    Job::PreUser { text, now, reply } => {
                        let answer = match (&session, &carry) {
                            (Some(session), _) => session.pre_user(settings, &text, now).await,
                            (None, Some(carry)) => carry.pre_user(settings, &text, now).await,
                            (None, None) => Addition::default(),
                        };
                        let _ = reply.send(answer);
                        // A person's message is followed by the runner's next
                        // request: resume the freed session now, while the
                        // model works, rather than making that request wait
                        // for the resume.
                        if let Some(quiet) = carry.take() {
                            let resumed = resume(&inner, &held_key, quiet).await;
                            if resumed.supports_stretch_writes() {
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
                            retry_save = !retry_checkpoint(
                                inner.store.as_deref(),
                                session.as_ref(),
                                &mut saved,
                            );
                        }
                        let _ = reply.send(());
                        // A barrier changes no session state. The preceding
                        // job already persisted its changes unless a failed
                        // write above needs retrying. Successful barriers need
                        // no extra snapshot or save.
                        continue;
                    }
                }
                if may_unblock_stretch {
                    stretches.ordinary_changed();
                }
                if let Some(session) = session.as_mut().filter(|_| publish_app) {
                    session.settle_wrapup_status();
                    session.restore_wrapup_retry_schedule(crate::summary::account_wait::now_ms());
                    session.publish_app(&inner.app_read, app_checkpoint);
                    if refresh_search && session.search_enabled() {
                        if let Some(search) = &inner.search {
                            let key = session.key().clone();
                            search.mark(&key, session.search_mark());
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
                {
                    let hook = {
                        let mut hook = BEFORE_WORKER_SAVE.lock().unwrap();
                        if hook.as_ref().is_some_and(|(key, ..)| key == &held_key) {
                            hook.take()
                        } else {
                            None
                        }
                    };
                    if let Some((_, reached, release)) = hook {
                        let _ = reached.send(());
                        let _ = release.await;
                    }
                }
                if let Some(session) = session.as_mut() {
                    session.refresh_witness();
                }
                if let (Some(store), Some(session)) = (
                    &inner.store,
                    session.as_ref().filter(|session| session.compacting()),
                ) {
                    let durable = session.durable();
                    if saved.as_ref() != Some(&durable) {
                        match store.save(session.key(), &durable) {
                            Ok(()) => {
                                saved = Some(durable);
                                retry_save = false;
                            }
                            Err(error) => {
                                retry_save = true;
                                tracing::warn!(
                                    %error,
                                    "ck-mc: session: retrying a durable state save failed"
                                );
                            }
                        }
                    }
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
                if let Some((request, work)) = wrapup_launch {
                    // Save the consumed step before handing the attempt to the
                    // runner so Setup can resume the remaining budget.
                    start_registered_summary(&inner, own.clone(), request, &held_key, Some(work));
                }
            }
        }));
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
pub(crate) static BEFORE_WORKER_SAVE: std::sync::Mutex<Option<WorkerSaveGate>> =
    std::sync::Mutex::new(None);

/// The store reads a cold `wrapup` preview made: its saved row, then the
/// count and newest of its summaries.
#[cfg(test)]
pub(crate) static COLD_PREVIEW_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Retry a failed end-of-job write before releasing the live session.
fn retry_checkpoint(
    store: Option<&Store>,
    session: Option<&Session>,
    saved: &mut Option<crate::store::Durable>,
) -> bool {
    let (Some(store), Some(session)) = (store, session.filter(|s| s.compacting())) else {
        return false;
    };
    let durable = session.durable();
    match store.save(session.key(), &durable) {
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
    let Some(mut state) = store.load(key) else {
        return;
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

fn stop_saved_wrapup(store: &Store, key: &SessionRef) {
    let Some(mut saved) = store
        .load(key)
        .filter(|saved| saved.wrapup_target.is_some())
    else {
        return;
    };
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

/// The module as the `agent-data` service's host: its journal, its
/// sessions' workers and summarizer work, its `mc.db`, and the
/// daemon's catalog and Entorhinal through its client.
impl<C: RunnerClient + Router + Send + Sync + 'static> crate::agent_data::Host for Module<C> {
    fn journal(&self) -> &crate::agent_data::Journal {
        &self.inner.journal
    }

    fn historian_running(&self, session: &SessionRef) -> bool {
        self.inner.runs.running(session)
    }

    async fn probe(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Probe {
        use crate::agent_data::Probe;
        let (reply, answer) = oneshot::channel();
        match self.send_running(session, Job::Busy(reply)) {
            Err(ModuleError::UnknownSession) => return Probe::NoWorker,
            // A worker that stopped cannot say what it was doing.
            Err(_) => return Probe::NoAnswer,
            Ok(()) => {}
        }
        match tokio::time::timeout(budget, answer).await {
            Ok(Ok(view_unconfirmed)) => Probe::Answered { view_unconfirmed },
            Ok(Err(_)) | Err(_) => Probe::NoAnswer,
        }
    }

    fn context_db(&self) -> Option<std::path::PathBuf> {
        self.inner.db.as_ref().map(|db| db.path.clone())
    }

    async fn ready_participants(&self, capability: &str) -> Result<Vec<String>, String> {
        self.inner.client.ready_participants(capability).await
    }

    async fn entorhinal(
        &self,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        self.inner
            .client
            .entorhinal_call(&crate::agent_data::resolve::lookup_identity(), body)
            .await
    }

    async fn park(&self, session: &SessionRef, budget: Duration) -> crate::agent_data::Park {
        use crate::agent_data::{Park, Parked};
        let (at, reached) = oneshot::channel();
        let (release, until) = oneshot::channel();
        match self.send_running(session, Job::Park { at, until }) {
            Err(ModuleError::UnknownSession) => return Park::NoWorker,
            Err(_) => return Park::NoAnswer,
            Ok(()) => {}
        }
        match tokio::time::timeout(budget, reached).await {
            Ok(Ok(view_unconfirmed)) => Park::Parked(Parked {
                view_unconfirmed,
                release,
            }),
            Ok(Err(_)) | Err(_) => Park::NoAnswer,
        }
    }

    fn resume(&self, session: &SessionRef) {
        let _ = self.send_running(session, Job::Resume);
    }

    fn forget(&self, session: &SessionRef, cut: &str) {
        self.drop_session(session, cut, Dropped::Released);
    }

    fn reset(&self, session: &SessionRef, cut: &str) {
        self.drop_session(session, cut, Dropped::Replaced);
    }

    fn active(&self, session: &SessionRef) -> bool {
        // A quiet session still runs here: its next job starts its worker
        // again.
        self.inner
            .workers
            .lock()
            .expect("worker map")
            .contains_key(session)
    }

    fn state_rows(&self, session: &SessionRef) -> Result<Value, String> {
        match &self.inner.store {
            Some(store) => store.session_rows(session),
            None => Ok(Value::Object(Default::default())),
        }
    }

    fn clear_state(&self, session: &SessionRef) -> Result<(), String> {
        match &self.inner.store {
            Some(store) => store.clear_session(session),
            None => Ok(()),
        }
    }

    fn wake_legacy_projects(&self) {
        self.inner.legacy_wake.installed_legacy_rows();
    }

    fn activated(&self, session: &SessionRef) {
        self.app_installed(session);
    }

    async fn door(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, crate::client::DoorRefusal> {
        self.inner.client.door_call(method, params, deadline).await
    }

    fn stream(&self) -> String {
        self.inner.client.door_stream()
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
        Job::RetractIdleSends(_) => None,
        Job::Setup(..)
        | Job::Notice(_)
        | Job::RunEnded
        | Job::SummaryFinished(..)
        | Job::WrapupRetry(..)
        | Job::WrapupStop(..)
        | Job::AccountWait(_)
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
        Job::Stretch(_) | Job::StretchOrdinaryEnded | Job::ResumeWrapup => None,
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
        Job::ResumeWrapup => "resume_wrapup",
        Job::WrapupStop(..) => "wrapup_stop",
        Job::SummaryFinished(..) => "summary_finished",
        Job::Stretch(_) => "history_stretch",
        Job::StretchOrdinaryEnded => "history_stretch_ordinary_ended",
        Job::AccountWait(_) => "account_wait",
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
/// its first call. True when the worker may stop now.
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
        let kept = if freed.saved.as_ref() == Some(&live.durable()) {
            Box::new(live).quiet_carry()
        } else {
            Err(Box::new(live))
        };
        match kept {
            Ok(kept) => *carry = Some(kept),
            Err(live) => {
                *session = Some(*live);
                return false;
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

/// What a worker does with a job that needs a session whose summaries a
/// resume could not read again ([`Session::summaries_ready`]). A Setup or
/// notice waits in `unread`, in order, for the read to succeed, as do a
/// summarizer run's result and an account wait. A ride gets no view, and a
/// tool call or a person's command is refused for now.
fn hold_unread(job: Job, unread: &mut VecDeque<Job>) {
    match job {
        Job::Setup(..) | Job::Notice(_) | Job::SummaryFinished(..) | Job::AccountWait(_) => {
            unread.push_back(job);
        }
        Job::Ride(_, reply) => {
            let _ = reply.send(Ok(None));
        }
        Job::Tool { reply, .. } => {
            let _ = reply.send(Err(ModuleError::Tool(
                "Magic Context can't read this session's history right now; try again shortly."
                    .into(),
            )));
        }
        Job::Command { reply, .. } => {
            let _ = reply.send(Err(subc_protocol::ErrorBody::new(
                "store_unavailable",
                "The session's history can't be read right now; try again shortly.",
            )));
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
    session: &SessionRef,
) {
    start_registered_summary(inner, worker, request, session, None);
}

fn start_registered_summary<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: mpsc::WeakUnboundedSender<Job>,
    request: run::Request,
    session: &SessionRef,
    registered: Option<crate::stop_session::Work>,
) {
    *inner.summaries_running.lock().expect("summary count") += 1;
    let counted = inner.runs.start(session);
    let inner = Arc::clone(inner);
    tokio::spawn(wrapup_timer::inherit_clock(async move {
        let telemetry = inner.search.as_ref().map(|writer| {
            crate::summary::telemetry::Record::start(
                writer.historian_writer(),
                request.session.clone(),
                request.trigger,
            )
        });
        let run = run::run_tracked(
            inner.client.as_ref(),
            inner.db.as_deref(),
            &request,
            telemetry,
        );
        let result = match registered {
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
        };
        if let Some(worker) = worker.upgrade() {
            let _ = worker.send(Job::SummaryFinished(Box::new(result), counted));
        }
        *inner.summaries_running.lock().expect("summary count") -= 1;
    }));
}

/// Run the two-pass historian's second turn beside the session's worker.
/// It writes only memories and candidate rows, never the session's state,
/// so only account waits and a stretch wake come back to the worker;
/// [`Module::idle`] waits for it as for a summary, and it counts for
/// `session` until it ends.
fn start_turn_two<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Arc<Inner<C>>,
    worker: mpsc::WeakUnboundedSender<Job>,
    job: crate::summary::two_pass::turn_two::Job,
    session: &Session,
) {
    let Some(db) = inner.db.clone() else {
        return;
    };
    *inner.summaries_running.lock().expect("summary count") += 1;
    let counted = inner.runs.start(session.key());
    let authority = session.live_pack_authority();
    let inner = Arc::clone(inner);
    tokio::spawn(async move {
        let outcome = crate::summary::two_pass::turn_two::run_live(
            inner.client.as_ref(),
            &db,
            &job,
            inner.stop_sessions.clone(),
            authority,
        )
        .await;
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
        tracing::info!(
            session = %job.owner.session,
            ?outcome,
            "ck-mc: session: turn two finished"
        );
        if let crate::summary::two_pass::turn_two::Outcome::AccountWait(wait) = outcome {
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
    config.resolve_for_project(
        route
            .project
            .as_ref()
            .map(|project| project.root.as_str())
            .or(route.workdir.as_deref()),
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
mod config_tests {
    use super::*;
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::ModelRef;

    #[cfg(feature = "managed-settings")]
    #[test]
    fn managed_setup_in_an_unregistered_folder_uses_only_the_user_view() {
        use subc_client_rs::config::{ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".cortexkit")).unwrap();
        std::fs::write(
            root.join(".cortexkit/magic-context.jsonc"),
            r#"{"execute_threshold_percentage":90}"#,
        )
        .unwrap();
        let loader =
            crate::config::Loader::with_user_path(root.join("user.jsonc")).managed_offline(root);
        let user = serde_json::json!({"execute_threshold_percentage":{"default":70}});
        loader
            .config_apply(&ConfigView::new(
                1,
                user.clone(),
                Default::default(),
                vec![],
                ConfigStatus::Active,
            ))
            .unwrap();
        let mut project = ConfigView::new(
            0,
            user,
            Default::default(),
            vec![ConfigLayerSnapshot::file(
                crate::MODULE_ID,
                ConfigLayer::Project,
                root.join(".cortexkit/magic-context.jsonc")
                    .to_string_lossy(),
                Some(br#"{"execute_threshold_percentage":{"default":85}}"#.to_vec()),
            )],
            ConfigStatus::Unstamped,
        );
        project.project_id = Some("pj-registered".to_owned());
        loader.config_apply(&project).unwrap();
        let config = Config::Files(loader);
        let mut route = Route {
            session: SessionRef::new("runner", "test", "folder-config"),
            project: None,
            workdir: Some(root.to_string_lossy().into_owned()),
            agent_id: None,
        };
        assert_eq!(
            route_settings(&config, &route, "test/model", 100_000).execute_threshold_percentage,
            70.0
        );
        route.project = Some(crate::route::Project {
            id: "pj-registered".to_owned(),
            root: root.to_string_lossy().into_owned(),
        });
        assert_eq!(
            route_settings(&config, &route, "test/model", 100_000).execute_threshold_percentage,
            85.0
        );
    }

    #[test]
    fn folder_only_setup_and_first_tool_match_later_passes() {
        let root = std::env::temp_dir().join(format!("ck-mc-folder-config-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
        std::fs::write(root.join("user.jsonc"), "{}").unwrap();
        std::fs::write(root.join(".cortexkit/magic-context.jsonc"), r#"{"execute_threshold_percentage":85,"history_budget_percentage":0.2,"memory":{"injection_budget_tokens":5000}}"#).unwrap();
        let config = Config::Files(crate::config::Loader::with_user_path(
            root.join("user.jsonc"),
        ));
        let route = Route {
            session: SessionRef::new("runner", "test", "folder-config"),
            project: None,
            workdir: Some(root.to_string_lossy().into_owned()),
            agent_id: None,
        };
        let request = SetupRequest::new(
            "config-test",
            ModelRef::new("test", "model"),
            200_000,
            32_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            Vec::new(),
            0,
        );
        let session = Session::new(&route, &request, preset::Features::NONE, None);
        let (folder, model, usable) = session.config_inputs();
        let later = config.resolve_for_project(folder, session.config_project_id(), &model, usable);
        let setup = route_settings(&config, &route, &model, usable);
        let first_tool = route_settings(&config, &route, "", 0);
        assert_eq!(later.execute_threshold_percentage, 85.0);
        assert_eq!(
            setup.execute_threshold_percentage,
            later.execute_threshold_percentage
        );
        assert_eq!(
            setup.history_budget_percentage,
            later.history_budget_percentage
        );
        assert_eq!(first_tool.memory_budget_tokens, later.memory_budget_tokens);
        std::fs::remove_dir_all(root).unwrap();
    }
}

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
