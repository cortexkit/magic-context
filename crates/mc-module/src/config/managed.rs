//! ck-mc's settings on the daemon's managed settings (subc's config
//! gate), behind the `managed-settings` build switch.
//!
//! The daemon owns the user file once ck-mc declares it: it reviews each
//! change with ck-mc ([`super::review`]) and delivers the approved,
//! effective settings as a view. ck-mc never reads the user file directly
//! then, except through `config_files` when the daemon is too old to have a
//! config gate. Project views are kept separately, with their original tiers,
//! so each session can apply ck-mc's rules for its model and window.
//!
//! The user tier comes from, in order:
//! 1. the view the daemon delivered this run;
//! 2. before that, the last view a run applied, saved in ck-mc's data folder.
//!    It was approved, and it is what the previous run served: settings such
//!    as the memory budget and the thresholds shape the history head ck-mc
//!    renders at the start of every session's request, so serving different
//!    ones after a restart would change those bytes and cost each session a
//!    full prompt-cache rewrite;
//! 3. on the first run, with no saved view, nothing: settings resolution
//!    waits up to [`FIRST_STATE_WAIT`] for the daemon's first answer, then
//!    serves its view, the defaults when it refused the settings and none
//!    were ever approved, or the user file when it has no config gate.
//!
//! Before ck-mc connects, [`rewrite_0_49`] converts a 0.49-shaped user file
//! once ([`super::convert::convert_0_49`]), keeping its comments and saving
//! the old bytes in the data folder.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use subc_client_rs::config::{
    ConfigAvailability, ConfigDeclareRequest, ConfigError, ConfigReviewReply, ConfigReviewRequest,
    ConfigState, ConfigView,
};
use subc_config::Layer;
use tokio::time::Instant as AsyncInstant;

use super::{Loader, SettingsSource, Tiers, UserTier};

/// How long the first run's settings resolution waits for the daemon's
/// first answer before it serves the defaults.
pub const FIRST_STATE_WAIT: Duration = Duration::from_secs(5);

/// The file in ck-mc's data folder that holds the last applied view.
pub const VIEW_FILE: &str = "settings-view.json";

/// The folder in ck-mc's data folder that keeps a user file's bytes from
/// before its conversion.
pub const BACKUP_FOLDER: &str = "settings-0.49";

/// Where the user tier comes from now.
enum State {
    /// The first run's start: no view yet, nothing saved, no answer from
    /// the daemon. `since` is when a resolution first waited for one.
    Waiting { since: Option<Instant> },
    /// An approved view. `delivered` when this run's daemon delivered it;
    /// otherwise it is the one a previous run saved.
    View {
        tier: UserTier,
        generation: u64,
        delivered: bool,
    },
    /// The defaults, and why.
    Defaults { why: &'static str },
    /// The user file: the daemon has no config gate.
    Files,
}

impl State {
    fn source(&self) -> SettingsSource {
        match self {
            Self::Waiting { .. } => SettingsSource::Waiting,
            Self::View {
                delivered: true, ..
            } => SettingsSource::View,
            Self::View {
                delivered: false, ..
            } => SettingsSource::SavedView,
            Self::Defaults { .. } => SettingsSource::Defaults,
            Self::Files => SettingsSource::File,
        }
    }
}

enum ProjectState {
    Missing,
    /// The first catalog to find the project missing starts its fallback clock.
    Waiting {
        fallback_at: AsyncInstant,
    },
    View(Tiers),
    Refused {
        code: String,
        message: String,
    },
}

struct ProjectEntry {
    state: ProjectState,
    refresh: ProjectRefresh,
}

impl Default for ProjectEntry {
    fn default() -> Self {
        Self {
            state: ProjectState::Missing,
            refresh: ProjectRefresh::Idle,
        }
    }
}

enum ProjectRefresh {
    Idle,
    Queued { fit_waiting: bool },
    Refused { retry_at: AsyncInstant },
}

type QueueProject = dyn Fn(&str) -> bool + Send + Sync;

struct FitProjectRefresh {
    runtime: tokio::runtime::Handle,
    queue: Box<QueueProject>,
}

const FIT_PROJECT_RETRY: Duration = Duration::from_secs(60);

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum FirstWait {
    Entered(Duration),
    Expired,
    Skipped,
}

/// A synchronous waiter cannot use Tokio's paused clock. Drive it from
/// the same condition variable as a daemon answer instead.
#[cfg(test)]
struct FirstWaitClock {
    now: Mutex<Instant>,
    steps: std::sync::mpsc::Sender<FirstWait>,
}

/// The user tier's source under managed settings.
pub struct Managed {
    state: Mutex<State>,
    projects: Mutex<HashMap<String, ProjectEntry>>,
    fit_refresh: OnceLock<FitProjectRefresh>,
    fit_warned: Mutex<HashSet<String>>,
    projects_unsupported: AtomicBool,
    projects_advertised: AtomicBool,
    // Health probes cannot wait for settings resolution or view delivery.
    source: AtomicU8,
    changed: Condvar,
    project_changed: tokio::sync::Notify,
    /// Where an applied view is saved.
    view_path: PathBuf,
    /// Whether a resolution may wait for the daemon: never for a command
    /// that runs without one.
    wait: bool,
    logged: AtomicBool,
    warned_nightly_tasks: Mutex<HashSet<String>>,
    #[cfg(test)]
    first_wait_clock: Option<FirstWaitClock>,
}

impl Managed {
    fn new(view_path: PathBuf, wait: bool) -> Self {
        let mut warned_nightly_tasks = HashSet::new();
        let state = match load_view(&view_path) {
            Ok(Some((mut tier, generation))) => {
                Self::ignore_unknown_nightly_tasks(&mut tier, &mut warned_nightly_tasks);
                State::View {
                    tier,
                    generation,
                    delivered: false,
                }
            }
            Ok(None) => State::Waiting { since: None },
            Err(why) => {
                tracing::warn!(
                    path = %view_path.display(),
                    reason = %why,
                    "ck-mc: the saved settings view cannot be read; waiting for the daemon's settings view"
                );
                State::Waiting { since: None }
            }
        };
        Self {
            source: AtomicU8::new(state.source() as u8),
            state: Mutex::new(state),
            projects: Mutex::new(HashMap::new()),
            fit_refresh: OnceLock::new(),
            fit_warned: Mutex::new(HashSet::new()),
            projects_unsupported: AtomicBool::new(false),
            projects_advertised: AtomicBool::new(false),
            changed: Condvar::new(),
            project_changed: tokio::sync::Notify::new(),
            view_path,
            wait,
            logged: AtomicBool::new(false),
            warned_nightly_tasks: Mutex::new(warned_nightly_tasks),
            #[cfg(test)]
            first_wait_clock: None,
        }
    }

    fn ignore_unknown_nightly_tasks(tier: &mut UserTier, warned: &mut HashSet<String>) {
        tier.remove_unknown_nightly_tasks(|kind| {
            if warned.insert(kind.to_owned()) {
                let warning = super::nightly_tasks::note(kind);
                tracing::info!(%warning, "ck-mc: configuration warning");
            }
        });
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_state(&self, current: &mut State, next: State) {
        *current = next;
        self.source.store(current.source() as u8, Ordering::Relaxed);
        self.changed.notify_all();
    }

    fn source(&self) -> SettingsSource {
        match self.source.load(Ordering::Relaxed) {
            value if value == SettingsSource::Waiting as u8 => SettingsSource::Waiting,
            value if value == SettingsSource::View as u8 => SettingsSource::View,
            value if value == SettingsSource::SavedView as u8 => SettingsSource::SavedView,
            value if value == SettingsSource::Defaults as u8 => SettingsSource::Defaults,
            value if value == SettingsSource::File as u8 => SettingsSource::File,
            _ => unreachable!("only a managed settings state can publish its source"),
        }
    }

    /// The user tier for a resolution, waiting first if this is the first
    /// run and the daemon has not answered yet. `read_file` reads the user
    /// file, only for a daemon without a config gate.
    pub(super) fn user_tier(
        &self,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<UserTier> {
        let mut state = self.lock();
        #[cfg(test)]
        let mut last_wait = None;
        #[cfg(test)]
        let now_for_test = || {
            self.first_wait_clock
                .as_ref()
                .map_or_else(Instant::now, |clock| *clock.now.lock().unwrap())
        };
        loop {
            let deadline = match &mut *state {
                State::Waiting { since } if self.wait => {
                    #[cfg(test)]
                    let now = now_for_test;
                    #[cfg(not(test))]
                    let now = Instant::now;
                    *since.get_or_insert_with(now) + FIRST_STATE_WAIT
                }
                _ => {
                    #[cfg(test)]
                    if let Some(clock) = self
                        .first_wait_clock
                        .as_ref()
                        .filter(|_| last_wait.is_none())
                    {
                        let _ = clock.steps.send(FirstWait::Skipped);
                    }
                    break;
                }
            };
            #[cfg(test)]
            let now = now_for_test();
            #[cfg(not(test))]
            let now = Instant::now();
            if now >= deadline {
                #[cfg(test)]
                if let Some(clock) = &self.first_wait_clock {
                    let _ = clock.steps.send(FirstWait::Expired);
                }
                self.set_state(
                    &mut state,
                    State::Defaults {
                        why: "the daemon gave no answer within 5 s",
                    },
                );
                break;
            }
            state = blocking(|| {
                #[cfg(test)]
                if let Some(clock) = &self.first_wait_clock {
                    let remaining = deadline - now;
                    if last_wait.replace(remaining) != Some(remaining) {
                        let _ = clock.steps.send(FirstWait::Entered(remaining));
                    }
                    let (state, watchdog) = self
                        .changed
                        .wait_timeout(state, Duration::from_secs(10))
                        .unwrap_or_else(PoisonError::into_inner);
                    assert!(
                        !watchdog.timed_out(),
                        "fixture did not advance the first-view wait"
                    );
                    return state;
                }
                self.changed
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            });
        }
        if matches!(*state, State::Files) {
            drop(state);
            self.log_first("the user file: the daemon has no config gate");
            return read_file();
        }
        let (tier, from) = match &*state {
            State::View {
                tier,
                generation,
                delivered: true,
            } => (
                Some(tier.clone()),
                format!("the view the daemon delivered (generation {generation})"),
            ),
            State::View {
                tier, generation, ..
            } => (
                Some(tier.clone()),
                format!("the view a previous run applied (generation {generation}), until the daemon delivers this run's"),
            ),
            State::Defaults { why } => (None, format!("the defaults: {why}")),
            State::Waiting { .. } | State::Files => (
                None,
                "the defaults: no view is saved, and this command runs without the daemon".to_owned(),
            ),
        };
        drop(state);
        self.log_first(&from);
        tier
    }

    /// Say, once, where the first resolution's user tier came from.
    fn log_first(&self, from: &str) {
        if !self.logged.swap(true, Ordering::Relaxed) {
            tracing::info!(
                source = %from,
                "ck-mc: the first settings resolution selected a source"
            );
        }
    }

    /// The user tier as it stands, without waiting.
    pub(super) fn user_tier_now(
        &self,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<UserTier> {
        self.user_tier_if_ready(read_file).flatten()
    }

    /// Outer `None` means still waiting; inner `None` means no user tier.
    pub(super) fn user_tier_if_ready(
        &self,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<Option<UserTier>> {
        let state = self.lock();
        match &*state {
            State::Files => {
                drop(state);
                Some(read_file())
            }
            State::View { tier, .. } => Some(Some(tier.clone())),
            State::Waiting { .. } => None,
            State::Defaults { .. } => Some(None),
        }
    }

    /// Take `view` as the user tier, saving it first so the next run starts
    /// from it. When it can't be saved, nothing changes and the reason is
    /// the daemon's to hear.
    fn apply(&self, view: &ConfigView) -> Result<UserTier, Vec<String>> {
        let mut tier = UserTier::from_view(&view.effective, &view.sources);
        let record = json!({
            "format": 1,
            "generation": view.generation,
            "effective": view.effective,
            "sources": view.sources,
        });
        let bytes = serde_json::to_vec_pretty(&record).map_err(|error| vec![error.to_string()])?;
        write_atomically(&self.view_path, &bytes, None).map_err(|error| {
            vec![format!(
                "ck-mc could not save the settings view to {}: {error}",
                self.view_path.display()
            )]
        })?;
        Self::ignore_unknown_nightly_tasks(
            &mut tier,
            &mut self
                .warned_nightly_tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.set_state(
            &mut self.lock(),
            State::View {
                tier: tier.clone(),
                generation: view.generation,
                delivered: true,
            },
        );
        Ok(tier)
    }

    pub(super) fn project_tiers(&self, id: &str) -> Option<Tiers> {
        if self.projects_unsupported.load(Ordering::Relaxed) {
            return None;
        }
        match self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .map(|entry| &entry.state)
        {
            Some(ProjectState::View(tiers)) => Some(tiers.clone()),
            _ => None,
        }
    }

    /// Use the user tier only when the daemon has ruled out a project view.
    pub(super) fn project_tiers_if_ready(
        &self,
        id: &str,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<Tiers> {
        if self.source() != SettingsSource::File
            && !self.projects_unsupported.load(Ordering::Relaxed)
        {
            let projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            match projects.get(id).map(|entry| &entry.state) {
                Some(ProjectState::View(tiers)) => return Some(tiers.clone()),
                Some(ProjectState::Refused { .. }) => {}
                Some(ProjectState::Missing | ProjectState::Waiting { .. }) | None => return None,
            }
        }
        Some(Tiers {
            user: self.user_tier_if_ready(read_file)?,
            overlays: [None, None],
        })
    }

    fn project_answered(&self, id: &str) -> bool {
        matches!(
            self.projects
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(id)
                .map(|entry| &entry.state),
            Some(ProjectState::View(_) | ProjectState::Refused { .. })
        )
    }

    fn project_fallback_deadline(&self, id: &str, now: AsyncInstant) -> Option<AsyncInstant> {
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = projects.entry(id.to_owned()).or_default();
        match entry.state {
            ProjectState::View(_) => None,
            // Use the user settings for now, but still queue another project read.
            ProjectState::Refused { .. } => Some(now),
            ProjectState::Waiting { fallback_at } => Some(fallback_at),
            ProjectState::Missing => {
                let fallback_at = now + FIRST_STATE_WAIT;
                entry.state = ProjectState::Waiting { fallback_at };
                Some(fallback_at)
            }
        }
    }

    fn queue_project(&self, id: &str, queue: impl FnOnce(&str) -> bool) -> bool {
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = projects.entry(id.to_owned()).or_default();
        if matches!(entry.refresh, ProjectRefresh::Queued { .. }) {
            return true;
        }
        if !queue(id) {
            return false;
        }
        if !matches!(entry.state, ProjectState::View(_)) {
            entry.refresh = ProjectRefresh::Queued { fit_waiting: false };
        }
        true
    }

    async fn await_fit_project(
        &self,
        id: &str,
        refresh: &FitProjectRefresh,
        bound: Duration,
    ) -> bool {
        let deadline = AsyncInstant::now() + bound;
        {
            let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = projects.entry(id.to_owned()).or_default();
            if matches!(entry.state, ProjectState::View(_))
                || matches!(entry.refresh, ProjectRefresh::Refused { retry_at } if AsyncInstant::now() < retry_at)
            {
                return true;
            }
            if !matches!(entry.refresh, ProjectRefresh::Queued { .. }) {
                // The SDK's serial worker also handles refreshes queued by
                // runner Setup. A slow answer delays later refreshes; a chat's
                // catalog can still wait up to five seconds for its own view.
                if !(refresh.queue)(id) {
                    return false;
                }
            }
            entry.refresh = ProjectRefresh::Queued { fit_waiting: true };
        }
        let wait = async {
            loop {
                let changed = self.project_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
                    let entry = &projects[id];
                    if matches!(entry.state, ProjectState::View(_))
                        || matches!(entry.refresh, ProjectRefresh::Refused { .. })
                    {
                        return true;
                    }
                    if matches!(entry.refresh, ProjectRefresh::Idle) {
                        return false;
                    }
                }
                changed.await;
            }
        };
        tokio::time::timeout_at(deadline, wait)
            .await
            .unwrap_or(false)
    }

    fn apply_project(&self, id: &str, view: &ConfigView) -> Result<(), Vec<String>> {
        let mut tiers = Tiers::default();
        for snapshot in &view.layers {
            let Some(bytes) = &snapshot.bytes else {
                continue;
            };
            let tier =
                UserTier::from_managed(super::review::parse_layer(bytes).map_err(|why| {
                    vec![format!(
                        "ck-mc could not decode the settings layer for {id}: {why}"
                    )]
                })?);
            match snapshot.layer.known_layer() {
                Some(Layer::User) => tiers.user = Some(tier),
                Some(Layer::Workspace) => tiers.overlays[0] = Some(tier.into_value()),
                Some(Layer::Project) => tiers.overlays[1] = Some(tier.into_value()),
                _ => {
                    return Err(vec![format!(
                        "ck-mc received an unknown settings layer for {id}"
                    )])
                }
            }
        }
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = projects.entry(id.to_owned()).or_default();
        if matches!(entry.refresh, ProjectRefresh::Queued { fit_waiting: true }) {
            self.projects_unsupported.store(false, Ordering::Relaxed);
        }
        entry.refresh = ProjectRefresh::Idle;
        let previous = std::mem::replace(&mut entry.state, ProjectState::View(tiers));
        drop(projects);
        if matches!(previous, ProjectState::Refused { .. }) {
            tracing::info!(project_id = %id, "ck-mc: the project's settings apply again");
        }
        self.project_changed.notify_waiters();
        Ok(())
    }

    fn config_error(&self, error: &ConfigError) -> bool {
        // Remove the refusal fallback once every supported daemon advertises
        // project settings in HELLO_ACK. File refusals don't signal support.
        let unsupported = !self.projects_advertised.load(Ordering::Relaxed)
            && matches!(error, ConfigError::Refused(body) if matches!(body.code.as_str(),
                "unknown_control_op" | "capability_not_advertised"));
        if unsupported && !self.projects_unsupported.swap(true, Ordering::Relaxed) {
            tracing::info!("ck-mc: daemon does not serve project settings; using the user view");
            self.project_changed.notify_waiters();
        }
        unsupported
    }

    fn project_config_error(&self, id: String, error: ConfigError) {
        let unsupported = self.config_error(&error);
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = projects.entry(id.clone()).or_default();
        if let ConfigError::Refused(body) = error {
            let fit_waiting = self.refuse_project_refresh(entry, &body);
            if !fit_waiting
                && !unsupported
                && !matches!(&entry.state, ProjectState::Refused { code, message }
                if code == &body.code && message == &body.message)
            {
                tracing::warn!(
                    project_id = %id,
                    code = %body.code,
                    daemon_message = %body.message,
                    "ck-mc: the project's settings file is ignored until it is fixed"
                );
            }
            if !unsupported {
                entry.state = ProjectState::Refused {
                    code: body.code,
                    message: body.message,
                };
            }
        } else if matches!(entry.refresh, ProjectRefresh::Queued { .. }) {
            entry.refresh = ProjectRefresh::Idle;
        }
        drop(projects);
        self.project_changed.notify_waiters();
    }

    fn project_config_state(&self, id: &str, state: &ConfigState) {
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = projects.get_mut(id) else {
            return;
        };
        if !matches!(entry.refresh, ProjectRefresh::Queued { .. }) {
            return;
        }
        match state {
            ConfigState::ConfigGated { refusal, .. }
            | ConfigState::NotDeliveryTarget { refusal, .. }
            | ConfigState::AnchorPending { refusal, .. } => {
                self.refuse_project_refresh(entry, refusal);
            }
            // A view could not be applied. Let the app retry rather than
            // present the user limit as if the daemon had refused the project.
            ConfigState::Failed { .. } => entry.refresh = ProjectRefresh::Idle,
            _ => return,
        }
        drop(projects);
        self.project_changed.notify_waiters();
    }

    fn refuse_project_refresh(
        &self,
        entry: &mut ProjectEntry,
        body: &subc_protocol::ErrorBody,
    ) -> bool {
        let fit_waiting = matches!(entry.refresh, ProjectRefresh::Queued { fit_waiting: true });
        let delay = body
            .detail
            .as_ref()
            .and_then(|detail| detail["retry_after_ms"].as_u64())
            .map_or(FIT_PROJECT_RETRY, Duration::from_millis);
        entry.refresh = ProjectRefresh::Refused {
            retry_at: AsyncInstant::now() + delay,
        };
        if fit_waiting {
            self.warn_fit_refusal(&body.code);
        }
        fit_waiting
    }

    fn warn_fit_refusal(&self, code: &str) {
        if self
            .fit_warned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(code.to_owned())
        {
            tracing::warn!(%code, "ck-mc: memory fit could not read project settings; using the user settings");
        }
    }

    /// The daemon has no config gate: read the user file.
    fn use_files(&self) {
        self.set_state(&mut self.lock(), State::Files);
    }

    /// A refusal that leaves no approved view ends the first run's wait with
    /// the defaults. A saved view stays in force: it was approved.
    fn state_arrived(&self, state: &ConfigState) {
        let refused = matches!(
            state,
            ConfigState::Failed {
                view: ConfigAvailability::NoApprovedConfig,
                ..
            } | ConfigState::ConfigGated {
                view: ConfigAvailability::NoApprovedConfig,
                ..
            } | ConfigState::NotDeliveryTarget {
                view: ConfigAvailability::NoApprovedConfig,
                ..
            } | ConfigState::AnchorPending {
                view: ConfigAvailability::NoApprovedConfig,
                ..
            }
        );
        let mut current = self.lock();
        if refused && matches!(*current, State::Waiting { .. }) {
            self.set_state(
                &mut current,
                State::Defaults {
                    why: "the daemon refused the settings and none were approved",
                },
            );
        }
    }
}

/// Run `wait` without holding up the other tasks of a multi-threaded tokio
/// runtime, so the task that delivers the daemon's answer keeps running.
fn blocking<R>(wait: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(wait)
        }
        _ => wait(),
    }
}

/// The view a previous run saved, when there is one.
fn load_view(path: &Path) -> Result<Option<(UserTier, u64)>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let record: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if record["format"] != 1 || !record["effective"].is_object() {
        return Err("not a saved view".into());
    }
    let sources: std::collections::BTreeMap<String, Layer> =
        serde_json::from_value(record["sources"].clone()).map_err(|error| error.to_string())?;
    let generation = record["generation"].as_u64().ok_or("no generation")?;
    Ok(Some((
        UserTier::from_view(&record["effective"], &sources),
        generation,
    )))
}

/// Write `bytes` to `path` through a temporary file beside it and a rename,
/// so a reader sees the old file or the new one, never part of one.
fn write_atomically(
    path: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(folder)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(permissions) = permissions {
            fs::set_permissions(&temporary, permissions)?;
        }
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// What [`rewrite_0_49`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Rewrite {
    /// No user file.
    Missing,
    /// Nothing to convert; the file is untouched.
    Unchanged,
    /// The file was left as it is, for this reason (already logged).
    Refused(String),
    /// The file was rewritten; the old bytes are at this path.
    Rewritten(PathBuf),
}

/// Convert a 0.49-shaped user file once, before ck-mc connects: apply the
/// conversion's edits to its text, keeping its comments, after saving the
/// old bytes in `data_dir`. A file with nothing to convert is left
/// untouched, so this runs once in effect. A file the JSONC reader finds an
/// issue in is never rewritten; the issue is logged so the person can fix
/// it.
pub fn rewrite_0_49(user_path: &Path, data_dir: &Path) -> Rewrite {
    let rewrite = rewrite_file(user_path, data_dir);
    match &rewrite {
        Rewrite::Rewritten(saved) => tracing::info!(
            path = %user_path.display(),
            backup_path = %saved.display(),
            "ck-mc: rewrote the user file in the shape of the daemon's managed settings and saved a copy of the original"
        ),
        Rewrite::Refused(why) => tracing::warn!(
            path = %user_path.display(),
            reason = %why,
            "ck-mc: the user file was not converted to the managed settings' shape"
        ),
        Rewrite::Missing | Rewrite::Unchanged => {}
    }
    rewrite
}

fn rewrite_file(user_path: &Path, data_dir: &Path) -> Rewrite {
    // A user file that is a link (a dotfiles checkout) is rewritten where
    // it points, so the link stays a link.
    let target = match fs::canonicalize(user_path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Rewrite::Missing,
        Err(error) => return Rewrite::Refused(format!("it can't be resolved ({error})")),
    };
    let bytes = match fs::read(&target) {
        Ok(bytes) => bytes,
        Err(error) => return Rewrite::Refused(format!("it can't be read ({error})")),
    };
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        return Rewrite::Refused("it is not UTF-8 text".into());
    };
    let parsed = super::jsonc::parse(&text);
    if let Some(issue) = parsed.issue {
        return Rewrite::Refused(format!(
            "the file has a syntax issue at {issue}; fix it and ck-mc converts it on its next start"
        ));
    }
    let (edits, notes) = super::convert::convert_0_49(&parsed.value);
    for note in &notes {
        tracing::info!(
            path = %user_path.display(),
            %note,
            "ck-mc: managed settings: user file conversion notice"
        );
    }
    if edits.is_empty() {
        return Rewrite::Unchanged;
    }
    let converted = match super::edit::apply(&text, &edits) {
        Ok(converted) => converted,
        Err(why) => return Rewrite::Refused(why),
    };
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "magic-context.jsonc".into());
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let saved = data_dir
        .join(BACKUP_FOLDER)
        .join(format!("{name}.{seconds}.{}", std::process::id()));
    if let Err(error) = write_atomically(&saved, &bytes, None) {
        return Rewrite::Refused(format!(
            "the old file could not be saved at {} ({error})",
            saved.display()
        ));
    }
    let permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());
    match write_atomically(&target, converted.as_bytes(), permissions) {
        Ok(()) => Rewrite::Rewritten(saved),
        Err(error) => Rewrite::Refused(format!("it could not be written ({error})")),
    }
}

impl Loader {
    pub(super) fn settings_source(&self) -> SettingsSource {
        self.managed
            .as_ref()
            .map_or(SettingsSource::File, |managed| managed.source())
    }

    /// Take the user tier from the daemon's managed settings, saving each
    /// applied view in `data_dir`.
    pub fn managed(mut self, data_dir: &Path) -> Self {
        self.managed = Some(Arc::new(Managed::new(data_dir.join(VIEW_FILE), true)));
        self
    }

    /// [`Self::managed`] for a command that runs without the daemon: the
    /// saved view, or the defaults when none is saved. It never waits.
    pub fn managed_offline(mut self, data_dir: &Path) -> Self {
        self.managed = Some(Arc::new(Managed::new(data_dir.join(VIEW_FILE), false)));
        self
    }

    /// The schema and user file ck-mc declares; `None` when this loader
    /// reads files.
    pub fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        self.managed.as_ref()?;
        Some(ConfigDeclareRequest::new(
            super::review::schema_value().clone(),
            self.user_path.to_string_lossy(),
            vec![],
        ))
    }

    /// Review a proposal ([`super::review::review`]).
    pub fn config_review(&self, request: &ConfigReviewRequest) -> ConfigReviewReply {
        super::review::review(request, &self.user_path)
    }

    /// Take a delivered user or project view. The SDK acknowledges delivery
    /// attempts with the same project ID after this callback succeeds.
    pub fn config_apply(&self, view: &ConfigView) -> Result<(), Vec<String>> {
        let managed = self
            .managed
            .as_ref()
            .ok_or_else(|| vec!["ck-mc reads these settings from its files".to_owned()])?;
        if let Some(id) = &view.project_id {
            return managed.apply_project(id, view);
        }
        let tier = managed.apply(view)?;
        super::register_vault_keys(&tier, &self.vault);
        Ok(())
    }

    /// Let the fit worker request a missing view over ck-mc's own daemon
    /// connection. No app or runner request route is needed.
    pub fn link_fit_project_settings(&self, handle: subc_client_rs::ModuleHandle) {
        if handle.daemon_supports("config.gate") {
            if let Some(managed) = &self.managed {
                if handle.daemon_supports("config.settings.projects/v1") {
                    managed.projects_advertised.store(true, Ordering::Relaxed);
                }
            }
            self.link_fit_project_queue(move |id| handle.refresh_project_config(id));
        }
    }

    pub(crate) fn link_fit_project_queue(
        &self,
        queue: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) {
        if let Some(managed) = &self.managed {
            let _ = managed.fit_refresh.set(FitProjectRefresh {
                runtime: tokio::runtime::Handle::current(),
                queue: Box::new(queue),
            });
        }
    }

    /// Called only from the fit input worker, which is not a Tokio thread.
    pub(crate) fn prepare_fit_project_settings(&self, id: &str, bound: Duration) -> bool {
        let Some(managed) = &self.managed else {
            return true;
        };
        let Some(link) = managed.fit_refresh.get() else {
            return true;
        };
        link.runtime
            .block_on(managed.await_fit_project(id, link, bound))
    }

    #[cfg(test)]
    pub(crate) fn queue_fit_test_setup(&self, id: &str) -> bool {
        let managed = self.managed.as_ref().unwrap();
        managed.queue_project(id, &*managed.fit_refresh.get().unwrap().queue)
    }

    pub(crate) fn refresh_project_config(
        &self,
        handle: &subc_client_rs::ModuleHandle,
        id: &str,
    ) -> bool {
        if let Some(managed) = &self.managed {
            let advertised = handle.daemon_supports("config.settings.projects/v1");
            if advertised {
                managed.projects_advertised.store(true, Ordering::Relaxed);
            }
            if advertised || self.project_settings_available() {
                return managed.queue_project(id, |id| handle.refresh_project_config(id));
            }
        }
        false
    }

    /// Wait inside the catalog request: callers that don't retry would turn
    /// a catalog refusal into a failed session start. Waiting on a notification
    /// yields the Tokio worker, though the request keeps its in-flight permit in
    /// the SDK's shared 64-slot pool. Use one deadline per project so none of
    /// its requests waits past five seconds from the first wait, even if the
    /// daemon never sends a view.
    pub(crate) async fn await_catalog_project_config(
        &self,
        handle: &subc_client_rs::ModuleHandle,
        id: &str,
    ) {
        let Some(managed) = self.managed.as_ref().filter(|managed| managed.wait) else {
            return;
        };
        if !self.project_settings_available() || !handle.daemon_supports("config.gate") {
            return;
        }
        let now = AsyncInstant::now();
        let Some(fallback_at) = managed.project_fallback_deadline(id, now) else {
            return;
        };
        // Keep asking on later calls even after the fallback, so a late view
        // can replace it. Being unable to queue a refresh isn't a known view.
        self.refresh_project_config(handle, id);
        if now >= fallback_at {
            return;
        }
        let wait = async {
            loop {
                // Register before checking the cache so a delivery between
                // the check and the await can't leave this request asleep.
                let changed = managed.project_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if managed.project_answered(id) || !self.project_settings_available() {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout_at(fallback_at, wait).await;
    }

    fn project_settings_available(&self) -> bool {
        self.managed
            .as_ref()
            .is_some_and(|managed| !managed.projects_unsupported.load(Ordering::Relaxed))
    }

    pub(crate) fn on_config_error(&self, error: &ConfigError) {
        if let Some(managed) = &self.managed {
            managed.config_error(error);
        }
    }

    pub(crate) fn on_project_config_error(&self, id: String, error: ConfigError) {
        if let Some(managed) = &self.managed {
            managed.project_config_error(id, error);
        }
    }

    pub(crate) fn on_project_config_state(&self, id: &str, state: &ConfigState) {
        if let Some(managed) = &self.managed {
            managed.project_config_state(id, state);
        }
        self.on_config_state(state);
    }

    /// The daemon has no config gate: read the user file as before.
    pub fn config_files(&self) {
        if let Some(managed) = &self.managed {
            managed.use_files();
        }
        if let Some(tier) = self.user_file_tier() {
            super::register_vault_keys(&tier, &self.vault);
        }
    }

    /// Log the daemon's word on the settings, and end a first run's wait
    /// on a refusal.
    pub fn on_config_state(&self, state: &ConfigState) {
        let view = match state {
            ConfigState::Unstamped(view)
            | ConfigState::Pending(view)
            | ConfigState::Active(view) => Some(view),
            ConfigState::Failed { view, .. }
            | ConfigState::ConfigGated { view, .. }
            | ConfigState::NotDeliveryTarget { view, .. }
            | ConfigState::AnchorPending { view, .. } => match view {
                ConfigAvailability::LastView(view) => Some(view),
                _ => None,
            },
            _ => None,
        };
        if view.is_some_and(|view| view.project_id.is_some()) {
            return;
        }
        match state {
            ConfigState::Failed { reasons, .. } => {
                tracing::warn!(
                    reasons = %reasons.join("; "),
                    "ck-mc: managed settings: failed"
                )
            }
            ConfigState::ConfigGated { refusal, .. }
            | ConfigState::NotDeliveryTarget { refusal, .. }
            | ConfigState::AnchorPending { refusal, .. } => tracing::warn!(
                state = %state.as_str(),
                code = %refusal.code,
                error = %refusal.message,
                "ck-mc: managed settings: request was refused"
            ),
            _ => tracing::info!(state = %state.as_str(), "ck-mc: managed settings: state changed"),
        }
        if let Some(managed) = &self.managed {
            managed.state_arrived(state);
        }
    }
}

#[cfg(test)]
#[path = "managed_tests.rs"]
mod tests;
