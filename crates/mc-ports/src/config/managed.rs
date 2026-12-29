//! ck-mc's settings on the daemon's managed settings (subc's config
//! gate), behind the `managed-settings` build switch.
//!
//! The daemon owns the user file once ck-mc declares it: it reviews each
//! change with ck-mc ([`super::review`]) and delivers the approved,
//! effective settings as a view. ck-mc never reads the user file directly
//! then, except through `config_files` when the daemon is too old to have a
//! config gate. Project views are kept separately, with their original tiers,
//! so each session can apply ck-mc's rules for its model and window. Each
//! project's last good view is saved too and stays in force while the daemon
//! refuses a newer one or hasn't answered: a setting such as memory switched
//! off for one project must not turn into the person's general setting
//! because of a typing mistake or a restart.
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
//! the old bytes in the data folder. The file of a person who has the 0.49
//! plugin stays as it is, because the plugin reads it too. The daemon would
//! refuse that shape and name the plugin's settings as mistakes, so ck-mc
//! then declares no settings ([`Loader::beside_the_plugin`]).

use std::collections::{BTreeMap, HashMap, HashSet};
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

/// The file beside [`VIEW_FILE`] that holds each project's last good view. A
/// file of its own, so that an older build still reads the one it knows.
pub const PROJECT_VIEWS_FILE: &str = "settings-project-views.json";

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
    /// The first catalog to find the project missing starts its fallback clock.
    Waiting { fallback_at: AsyncInstant },
    /// The project's last good view.
    View {
        tiers: Tiers,
        /// Whether this run's daemon delivered it; otherwise a previous run
        /// saved it.
        delivered: bool,
        /// The daemon's refusal of the settings since then.
        refused: Option<ProjectRefusal>,
    },
    /// The daemon refused the settings, and no good view of them is known.
    Refused(ProjectRefusal),
}

#[derive(PartialEq)]
struct ProjectRefusal {
    code: String,
    message: String,
}

impl ProjectState {
    fn tiers(&self) -> Option<&Tiers> {
        match self {
            Self::View { tiers, .. } => Some(tiers),
            _ => None,
        }
    }

    fn refusal(&self) -> Option<&ProjectRefusal> {
        match self {
            Self::View { refused, .. } => refused.as_ref(),
            Self::Refused(refusal) => Some(refusal),
            Self::Waiting { .. } => None,
        }
    }

    /// Whether the daemon still has to be asked for the project's settings
    /// as they are now.
    fn out_of_date(&self) -> bool {
        !matches!(
            self,
            Self::View {
                delivered: true,
                refused: None,
                ..
            }
        )
    }
}

/// The layers of a project view as the daemon delivered them, by the name of
/// each layer: what [`PROJECT_VIEWS_FILE`] keeps of a project.
type SavedLayers = BTreeMap<String, Value>;

/// The tiers of a project's layers. A layer this build doesn't know is an
/// error.
fn project_layers(layers: &SavedLayers) -> Result<Tiers, String> {
    let mut tiers = Tiers::default();
    for (name, value) in layers {
        let tier = UserTier::from_managed(value.clone());
        match name.as_str() {
            "user" => tiers.user = Some(tier),
            "workspace" => tiers.overlays[0] = Some(tier.into_value()),
            "project" => tiers.overlays[1] = Some(tier.into_value()),
            _ => return Err(format!("an unknown settings layer {name}")),
        }
    }
    Ok(tiers)
}

type QueueProject = dyn Fn(&str) -> bool + Send + Sync;

#[derive(Default)]
struct FitRefresh {
    queue: OnceLock<Box<QueueProject>>,
    projects: Mutex<HashMap<String, FitProject>>,
}

#[derive(Default)]
struct FitProject {
    outstanding_since: Option<Instant>,
    retry_at: Option<Instant>,
}

const FIT_PROJECT_RETRY: Duration = Duration::from_secs(60);

impl FitRefresh {
    /// Called for a memory-fit request whose project settings are not
    /// loaded. Returns true when the request should answer from the person's
    /// user settings: an earlier ask to the daemon for this project failed or
    /// was refused, or the daemon cannot serve project settings at all.
    /// Returns false while no ask has failed yet; the caller then tells the
    /// app to ask again. Either way it starts an ask when none is outstanding
    /// and the last failure is more than a minute old.
    ///
    /// The map gains a project only here, so only a memory-fit request can
    /// add one. Settings answers for other projects leave the map alone.
    fn use_fallback(&self, id: &str, now: Instant, refused: bool) -> bool {
        let Some(queue) = self.queue.get() else {
            return true;
        };
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = projects.entry(id.into()).or_insert_with(|| FitProject {
            retry_at: refused.then(|| now + FIT_PROJECT_RETRY),
            ..Default::default()
        });
        let had_failure = entry.retry_at.is_some();
        if entry.outstanding_since.is_none() && entry.retry_at.is_none_or(|retry| now >= retry) {
            // This schedules work on the SDK's serial config worker, shared
            // with runner Setup; a slow answer delays refreshes behind it.
            if queue(id) {
                entry.outstanding_since = Some(now);
            } else {
                entry.retry_at = Some(now + FIT_PROJECT_RETRY);
                tracing::debug!(
                    target: "mc_module::config::managed",
                    project_id = id,
                    "ck-mc: memory fit project settings refresh was not queued"
                );
            }
        }
        had_failure
    }

    fn view(&self, id: &str) {
        if self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
            .is_some()
        {
            tracing::debug!(
                target: "mc_module::config::managed",
                project_id = id,
                "ck-mc: memory fit received project settings"
            );
        }
    }

    fn failure(&self, id: &str, outcome: &str, code: Option<&str>) {
        let now = AsyncInstant::now().into_std();
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = projects.get_mut(id) {
            entry.outstanding_since = None;
            entry.retry_at = Some(now + FIT_PROJECT_RETRY);
            tracing::debug!(
                target: "mc_module::config::managed",
                project_id = id,
                outcome,
                code,
                "ck-mc: memory fit could not read project settings"
            );
        }
    }
}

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
    projects: Mutex<HashMap<String, ProjectState>>,
    /// What `project_views_path` holds.
    saved_projects: Mutex<BTreeMap<String, SavedLayers>>,
    fit_refresh: FitRefresh,
    projects_unsupported: AtomicBool,
    own_path_refusal_logged: AtomicBool,
    projects_advertised: AtomicBool,
    // Health probes cannot wait for settings resolution or view delivery.
    source: AtomicU8,
    changed: Condvar,
    project_changed: tokio::sync::Notify,
    /// Where an applied view is saved.
    view_path: PathBuf,
    /// Where each project's last good view is saved.
    project_views_path: PathBuf,
    /// Whether a resolution may wait for the daemon: never for a command
    /// that runs without one.
    wait: bool,
    /// Whether the user file is the 0.49 plugin's, so ck-mc declares nothing.
    plugins_file: bool,
    logged: AtomicBool,
    warned_nightly_tasks: Mutex<HashSet<String>>,
    #[cfg(test)]
    first_wait_clock: Option<FirstWaitClock>,
}

impl Managed {
    fn new(data_dir: &Path, wait: bool) -> Self {
        let view_path = data_dir.join(VIEW_FILE);
        let project_views_path = data_dir.join(PROJECT_VIEWS_FILE);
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
                    target: "mc_module::config::managed",
                    path = %view_path.display(),
                    reason = %why,
                    "ck-mc: the saved settings view cannot be read; waiting for the daemon's settings view"
                );
                State::Waiting { since: None }
            }
        };
        let (saved_projects, projects) =
            load_project_views(&project_views_path).unwrap_or_else(|why| {
                tracing::warn!(
                    target: "mc_module::config::managed",
                    path = %project_views_path.display(),
                    reason = %why,
                    "ck-mc: the saved settings of the projects cannot be read; each project's settings apply once the daemon delivers them"
                );
                Default::default()
            });
        Self {
            source: AtomicU8::new(state.source() as u8),
            state: Mutex::new(state),
            projects: Mutex::new(projects),
            saved_projects: Mutex::new(saved_projects),
            fit_refresh: FitRefresh::default(),
            projects_unsupported: AtomicBool::new(false),
            own_path_refusal_logged: AtomicBool::new(false),
            projects_advertised: AtomicBool::new(false),
            changed: Condvar::new(),
            project_changed: tokio::sync::Notify::new(),
            view_path,
            project_views_path,
            wait,
            plugins_file: false,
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
                tracing::info!(target: "mc_module::config::managed", %warning, "ck-mc: configuration warning");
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
            value if value == SettingsSource::BesidePlugin as u8 => SettingsSource::BesidePlugin,
            value if value == SettingsSource::SavedBesidePlugin as u8 => {
                SettingsSource::SavedBesidePlugin
            }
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
                target: "mc_module::config::managed",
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
            State::Files => Some(read_file()),
            State::View { tier, .. } => Some(Some(tier.clone())),
            State::Waiting { .. } => None,
            State::Defaults { .. } => Some(None),
        }
    }

    fn fit_user_tier(
        &self,
        now: Instant,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<Option<UserTier>> {
        // Share the first resolution's deadline with the blocking resolver,
        // but only check it when a fit is asked; the fit worker never waits.
        let mut state = self.lock();
        if let State::Waiting { since } = &mut *state {
            if !self.wait {
                return Some(None);
            }
            let deadline = *since.get_or_insert(now) + FIRST_STATE_WAIT;
            if now >= deadline {
                self.set_state(
                    &mut state,
                    State::Defaults {
                        why: "the daemon gave no answer within 5 s",
                    },
                );
            }
        }
        drop(state);
        self.user_tier_if_ready(read_file)
    }

    /// The observed view or the same user fallback as the blocking resolver.
    /// Outer `None` means the app should ask again.
    fn fit_tiers(
        &self,
        id: &str,
        now: Instant,
        project_settings_available: bool,
        read_file: impl FnOnce() -> Option<UserTier>,
    ) -> Option<(Tiers, bool)> {
        let project_pending = if project_settings_available {
            let projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            let state = projects.get(id);
            if let Some(ProjectState::View { tiers, .. }) =
                state.filter(|state| !state.out_of_date())
            {
                return Some((tiers.clone(), true));
            }
            // Hold the view map until the enqueue decision is made so a
            // just-delivered view cannot leave a redundant request behind.
            let fallback = self.fit_refresh.use_fallback(
                id,
                now,
                state.is_some_and(|state| state.refusal().is_some()),
            );
            if let Some(tiers) = state.and_then(|state| self.last_good(state)) {
                return Some((tiers, true));
            }
            !fallback
        } else {
            false
        };
        let user = self.fit_user_tier(now, read_file)?;
        (!project_pending).then_some((
            Tiers {
                user,
                overlays: [None, None],
            },
            false,
        ))
    }

    /// Take `view` as the user tier, saving it first so the next run starts
    /// from it. When it can't be saved, nothing changes and the reason is
    /// the daemon's to hear.
    fn apply(&self, view: &ConfigView, vault: &crate::vault::Vault) -> Result<(), Vec<String>> {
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
        // Publish the tier and its eligibility under the same lock used by
        // file fallback; a file read must not leave the view with its old keys.
        let mut current = self.lock();
        super::register_vault_keys(Some(&tier), vault);
        self.set_state(
            &mut current,
            State::View {
                tier,
                generation: view.generation,
                delivered: true,
            },
        );
        Ok(())
    }

    pub(super) fn project_tiers(&self, id: &str) -> Option<Tiers> {
        if self.projects_unsupported.load(Ordering::Relaxed) {
            return None;
        }
        let projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        self.last_good(projects.get(id)?)
    }

    /// The tiers of a project's last good view. One that this run's daemon
    /// didn't deliver, or refused to renew, can be older than the person's
    /// own approved settings, so those come from the user view: a feature
    /// that the person switched off since then stays off.
    fn last_good(&self, project: &ProjectState) -> Option<Tiers> {
        let mut tiers = project.tiers()?.clone();
        if project.out_of_date() {
            if let State::View { tier, .. } = &*self.lock() {
                tiers.user = Some(tier.clone());
            }
        }
        Some(tiers)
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
            match projects.get(id) {
                Some(view @ ProjectState::View { .. }) => return self.last_good(view),
                Some(ProjectState::Refused(_)) => {}
                Some(ProjectState::Waiting { .. }) | None => return None,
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
                .get(id),
            Some(ProjectState::View { .. } | ProjectState::Refused(_))
        )
    }

    fn project_fallback_deadline(&self, id: &str, now: AsyncInstant) -> Option<AsyncInstant> {
        match self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.to_owned())
            .or_insert_with(|| ProjectState::Waiting {
                fallback_at: now + FIRST_STATE_WAIT,
            }) {
            ProjectState::Waiting { fallback_at } => Some(*fallback_at),
            // Use the last good view, or the user settings without one, for
            // now, but still queue another project read.
            state => state.out_of_date().then_some(now),
        }
    }

    fn apply_project(&self, id: &str, view: &ConfigView) -> Result<(), Vec<String>> {
        let mut layers = SavedLayers::new();
        for snapshot in &view.layers {
            let Some(bytes) = &snapshot.bytes else {
                continue;
            };
            let value = super::review::parse_layer(bytes).map_err(|why| {
                vec![format!(
                    "ck-mc could not decode the settings layer for {id}: {why}"
                )]
            })?;
            let name = match snapshot.layer.known_layer() {
                Some(Layer::User) => "user",
                Some(Layer::Workspace) => "workspace",
                Some(Layer::Project) => "project",
                _ => {
                    return Err(vec![format!(
                        "ck-mc received an unknown settings layer for {id}"
                    )])
                }
            };
            layers.insert(name.to_owned(), value);
        }
        let tiers = project_layers(&layers).map_err(|why| vec![format!("{id}: {why}")])?;
        self.save_project(id, Some(layers));
        let previous = self
            .projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id.to_owned(),
                ProjectState::View {
                    tiers,
                    delivered: true,
                    refused: None,
                },
            );
        if previous.is_some_and(|previous| previous.refusal().is_some()) {
            tracing::info!(target: "mc_module::config::managed", project_id = %id, "ck-mc: the project's settings apply again");
        }
        self.project_changed.notify_waiters();
        self.fit_refresh.view(id);
        Ok(())
    }

    /// Keep `layers` as the project's last good view for the next run, or
    /// forget the project. Settings that can't be saved still apply in this
    /// run: they can be what keeps a project's memory switched off.
    fn save_project(&self, id: &str, layers: Option<SavedLayers>) {
        let mut saved = self
            .saved_projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if saved.get(id) == layers.as_ref() {
            return;
        }
        let mut next = saved.clone();
        match layers {
            Some(layers) => next.insert(id.to_owned(), layers),
            None => next.remove(id),
        };
        let record = json!({"format": 1, "projects": next});
        let written = serde_json::to_vec_pretty(&record)
            .map_err(std::io::Error::from)
            .and_then(|bytes| write_atomically(&self.project_views_path, &bytes, None));
        match written {
            Ok(()) => *saved = next,
            Err(error) => tracing::warn!(
                target: "mc_module::config::managed",
                path = %self.project_views_path.display(),
                project_id = %id,
                %error,
                "ck-mc: a project's settings could not be saved for the next start; they apply until then"
            ),
        }
    }

    fn config_error(&self, error: &ConfigError) -> bool {
        // Remove the refusal fallback once every supported daemon advertises
        // project settings in HELLO_ACK. File refusals don't signal support.
        let unsupported = !self.projects_advertised.load(Ordering::Relaxed)
            && matches!(error, ConfigError::Refused(body) if matches!(body.code.as_str(),
                "unknown_control_op" | "capability_not_advertised"));
        if unsupported && !self.projects_unsupported.swap(true, Ordering::Relaxed) {
            tracing::info!(target: "mc_module::config::managed", "ck-mc: daemon does not serve project settings; using the user view");
            self.project_changed.notify_waiters();
        }
        unsupported
    }

    fn project_config_error(&self, id: String, error: ConfigError) {
        if self.config_error(&error) {
            return;
        }
        let ConfigError::Refused(body) = error else {
            return;
        };
        let refusal = ProjectRefusal {
            code: body.code,
            message: body.message,
        };
        let gone = refusal.code == "unknown_project";
        if gone {
            self.save_project(&id, None);
        }
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        if projects.get(&id).and_then(ProjectState::refusal) == Some(&refusal) {
            return;
        }
        tracing::warn!(
            target: "mc_module::config::managed",
            project_id = %id,
            code = %refusal.code,
            daemon_message = %refusal.message,
            "ck-mc: the project's settings file is ignored until it is fixed"
        );
        match projects.get_mut(&id) {
            // The settings that were good stay in force: the person's general
            // settings could switch on what this project had switched off.
            Some(ProjectState::View { refused, .. }) if !gone => *refused = Some(refusal),
            _ => {
                projects.insert(id, ProjectState::Refused(refusal));
            }
        }
        drop(projects);
        self.project_changed.notify_waiters();
    }

    fn project_error_and_fit(&self, id: String, error: ConfigError) {
        let (outcome, code) = match &error {
            ConfigError::Refused(body) => ("refusal", Some(body.code.clone())),
            ConfigError::Timeout => ("timeout", None),
            ConfigError::Protocol(_) => ("protocol_error", None),
            _ => ("transport_error", None),
        };
        self.project_config_error(id.clone(), error);
        self.fit_refresh.failure(&id, outcome, code.as_deref());
    }

    /// The daemon has no config gate: read the user file.
    fn use_files(&self, read_file: impl FnOnce() -> Option<UserTier>) {
        let mut state = self.lock();
        read_file();
        self.set_state(&mut state, State::Files);
        drop(state);
        // Without a gate nobody delivers project settings any more, so the
        // saved ones would never change again.
        self.projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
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
        if refused {
            self.use_defaults_if_waiting();
        }
    }

    fn use_defaults_if_waiting(&self) {
        let mut current = self.lock();
        if matches!(*current, State::Waiting { .. }) {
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

type ProjectViews = (BTreeMap<String, SavedLayers>, HashMap<String, ProjectState>);

/// The project views a previous run saved, as saved and as they apply.
fn load_project_views(path: &Path) -> Result<ProjectViews, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.to_string()),
    };
    let mut record: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if record["format"] != 1 {
        return Err("not the saved views of projects".into());
    }
    let saved: BTreeMap<String, SavedLayers> =
        serde_json::from_value(record["projects"].take()).map_err(|error| error.to_string())?;
    let projects = saved
        .iter()
        .map(|(id, layers)| -> Result<(String, ProjectState), String> {
            let state = ProjectState::View {
                tiers: project_layers(layers)?,
                delivered: false,
                refused: None,
            };
            Ok((id.clone(), state))
        })
        .collect::<Result<_, _>>()?;
    Ok((saved, projects))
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
    /// The 0.49 plugin reads the file too, and the conversion would change
    /// its settings; the file is untouched.
    LeftToThePlugin,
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
///
/// The 0.49 plugin reads the same file. Installing CortexKit must not change
/// how it works, so where it is installed the file is only converted when
/// every edit is to a setting of ck-mc's own.
pub fn rewrite_0_49(user_path: &Path, data_dir: &Path) -> Rewrite {
    rewrite_with_inventory(user_path, data_dir, &super::review::declared_task_kinds())
}

fn rewrite_with_inventory(
    user_path: &Path,
    data_dir: &Path,
    installed: &std::collections::BTreeSet<String>,
) -> Rewrite {
    let rewrite = rewrite_file(user_path, data_dir, installed);
    match &rewrite {
        Rewrite::Rewritten(saved) => tracing::info!(
            target: "mc_module::config::managed",
            path = %user_path.display(),
            backup_path = %saved.display(),
            "ck-mc: rewrote the user file in the shape of the daemon's managed settings and saved a copy of the original"
        ),
        Rewrite::Refused(why) => tracing::warn!(
            target: "mc_module::config::managed",
            path = %user_path.display(),
            reason = %why,
            "ck-mc: the user file was not converted to the managed settings' shape"
        ),
        Rewrite::LeftToThePlugin => tracing::warn!(
            target: "mc_module::config::managed",
            path = %user_path.display(),
            "ck-mc: left the Magic Context plugin's settings file untouched; only its opt-outs override ck-mc's last approved settings or the defaults"
        ),
        Rewrite::Missing | Rewrite::Unchanged => {}
    }
    rewrite
}

fn rewrite_file(
    user_path: &Path,
    data_dir: &Path,
    installed: &std::collections::BTreeSet<String>,
) -> Rewrite {
    let shared_file = !super::is_module_user_file(user_path);
    let plugin_store = shared_file
        && data_dir
            .join(crate::storage_paths::PREVIOUS_CONTEXT_DB)
            .exists();
    // A user file that is a link (a dotfiles checkout) is rewritten where
    // it points, so the link stays a link.
    let target = match fs::canonicalize(user_path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Rewrite::Missing,
        Err(_) if plugin_store => return Rewrite::LeftToThePlugin,
        Err(error) => return Rewrite::Refused(format!("it can't be resolved ({error})")),
    };
    let bytes = match fs::read(&target) {
        Ok(bytes) => bytes,
        Err(_) if plugin_store => return Rewrite::LeftToThePlugin,
        Err(error) => return Rewrite::Refused(format!("it can't be read ({error})")),
    };
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        if plugin_store {
            return Rewrite::LeftToThePlugin;
        }
        return Rewrite::Refused("it is not UTF-8 text".into());
    };
    let parsed = super::jsonc::parse(&text);
    // The setup can write plugin-only settings before its first run creates a store.
    let plugin =
        plugin_store || (shared_file && super::convert::holds_plugin_settings(&parsed.value));
    if let Some(issue) = parsed.issue {
        if plugin {
            return Rewrite::LeftToThePlugin;
        }
        return Rewrite::Refused(format!(
            "the file has a syntax issue at {issue}; fix it and ck-mc converts it on its next start"
        ));
    }
    let (edits, notes) = super::convert::convert_with_tasks(&parsed.value, installed);
    if plugin && super::convert::changes_the_plugin(&edits) {
        return Rewrite::LeftToThePlugin;
    }
    for task in super::nightly_tasks::unused(&parsed.value, installed) {
        super::nightly_tasks::log_unused(user_path, task);
    }
    for note in &notes {
        tracing::info!(
            target: "mc_module::config::managed",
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
        self.managed = Some(Arc::new(Managed::new(data_dir, true)));
        self
    }

    /// The settings ck-mc starts with: the daemon's managed settings, after
    /// the user file's conversion, or none of its own beside the plugin's.
    pub fn start_managed(self, data_dir: &Path) -> Self {
        self.start_managed_with_task_inventory(data_dir, Some(super::review::declared_task_kinds()))
    }

    pub fn start_managed_with_task_inventory(
        mut self,
        data_dir: &Path,
        installed: Option<std::collections::BTreeSet<String>>,
    ) -> Self {
        let Some(installed) = installed else {
            tracing::warn!(
                target: "mc_module::config::managed", path = %self.user_path().display(),
                "ck-mc: put off settings conversion because the installed nightly tasks could not be read"
            );
            return self.managed(data_dir);
        };
        let rewrite = rewrite_with_inventory(self.user_path(), data_dir, &installed);
        self.installed_tasks = Some(installed);
        match rewrite {
            Rewrite::LeftToThePlugin => self.beside_the_plugin(data_dir),
            _ => self.managed(data_dir),
        }
    }

    /// [`Self::managed`] while the user file holds the 0.49 plugin's
    /// settings. ck-mc declares no settings, so the daemon doesn't check the
    /// file. Only opt-outs from the user file and the permitted opt-outs from
    /// a project's file override the last approved view or the defaults.
    fn beside_the_plugin(mut self, data_dir: &Path) -> Self {
        let mut managed = Managed::new(data_dir, false);
        managed.plugins_file = true;
        managed.projects_unsupported = AtomicBool::new(true);
        let state = managed
            .state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let source = if matches!(state, State::View { .. }) {
            SettingsSource::SavedBesidePlugin
        } else {
            *state = State::Defaults {
                why: "the user file is the Magic Context plugin's",
            };
            SettingsSource::BesidePlugin
        };
        managed.source = AtomicU8::new(source as u8);
        self.managed = Some(Arc::new(managed));
        self
    }

    pub(super) fn reads_plugin_opt_outs(&self) -> bool {
        self.managed
            .as_ref()
            .is_some_and(|managed| managed.plugins_file)
    }

    pub(super) fn with_plugin_opt_outs(&self, user: Option<UserTier>) -> Option<UserTier> {
        if self.reads_plugin_opt_outs() {
            if let Some(opt_outs) =
                self.plugin_opt_outs
                    .read(self.user_path(), false, self.installed_tasks.as_ref())
            {
                return Some(UserTier::with_opt_outs(user, opt_outs));
            }
        }
        user
    }

    /// [`Self::managed`] for a command that runs without the daemon: the
    /// saved view, or the defaults when none is saved. It never waits.
    pub fn managed_offline(mut self, data_dir: &Path) -> Self {
        self.managed = Some(Arc::new(Managed::new(data_dir, false)));
        self
    }

    /// The schema and user file ck-mc declares; `None` when this loader
    /// reads files, or when the user file is the 0.49 plugin's.
    pub fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        if self.managed.as_ref()?.plugins_file {
            return None;
        }
        Some(ConfigDeclareRequest::new(
            super::review::schema_value().clone(),
            self.user_path().to_string_lossy(),
            vec![],
        ))
    }

    /// Review a proposal ([`super::review::review`]).
    pub fn config_review(&self, request: &ConfigReviewRequest) -> ConfigReviewReply {
        super::review::review(request, self.user_path())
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
        managed.apply(view, &self.vault)
    }

    /// Let the fit worker request a missing view over ck-mc's own daemon
    /// connection. No app or runner request route is needed.
    pub fn link_fit_project_settings(&self, handle: subc_client_rs::ModuleHandle) {
        if handle.daemon_supports("config.gate") {
            self.link_fit_project_queue(move |id| handle.refresh_project_config(id));
        }
    }

    pub fn link_fit_project_queue(&self, queue: impl Fn(&str) -> bool + Send + Sync + 'static) {
        if let Some(managed) = &self.managed {
            let _ = managed.fit_refresh.queue.set(Box::new(queue));
        }
    }

    pub(super) fn managed_fit_tiers(&self, id: &str, now: Instant) -> Option<(Tiers, bool)> {
        self.managed
            .as_ref()?
            .fit_tiers(id, now, self.project_settings_available(), || {
                self.user_file_tier()
            })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fit_project_records(&self) -> usize {
        self.managed
            .as_ref()
            .unwrap()
            .fit_refresh
            .projects
            .lock()
            .unwrap()
            .len()
    }

    pub fn refresh_project_config(&self, handle: &subc_client_rs::ModuleHandle, id: &str) -> bool {
        if let Some(managed) = &self.managed {
            let advertised = handle.daemon_supports("config.settings.projects/v1");
            if advertised {
                managed.projects_advertised.store(true, Ordering::Relaxed);
            }
            if advertised || self.project_settings_available() {
                return handle.refresh_project_config(id);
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
    pub async fn await_catalog_project_config(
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

    pub fn on_config_error(&self, error: &ConfigError) {
        if let Some(managed) = &self.managed {
            if super::is_module_user_file(self.user_path())
                && matches!(error, ConfigError::Refused(body) if body.code == "path_invalid")
            {
                if !managed
                    .own_path_refusal_logged
                    .swap(true, Ordering::Relaxed)
                {
                    tracing::warn!(
                        target: "mc_module::config::managed", path = %self.user_path().display(),
                        "ck-mc: the module's settings file needs CortexKit core 0.25.66 or later; keeping the last approved settings or defaults"
                    );
                }
                managed.use_defaults_if_waiting();
            } else {
                managed.config_error(error);
            }
        }
    }

    pub fn on_project_config_error(&self, id: String, error: ConfigError) {
        if let Some(managed) = &self.managed {
            managed.project_error_and_fit(id, error);
        }
    }

    pub fn on_project_config_state(&self, id: &str, state: &ConfigState) {
        self.on_config_state(state);
        if let Some(managed) = &self.managed {
            match state {
                ConfigState::ConfigGated { refusal, .. }
                | ConfigState::NotDeliveryTarget { refusal, .. }
                | ConfigState::AnchorPending { refusal, .. } => {
                    managed
                        .fit_refresh
                        .failure(id, "refusal", Some(&refusal.code))
                }
                ConfigState::Failed { .. } => managed.fit_refresh.failure(id, "failed_apply", None),
                _ => {}
            }
        }
    }

    /// The daemon has no config gate: read the user file as before.
    pub fn config_files(&self) {
        if let Some(managed) = &self.managed {
            // The plugin's file is not in the shape ck-mc reads.
            if managed.plugins_file {
                return;
            }
            managed.use_files(|| self.user_file_tier());
        } else {
            self.user_file_tier();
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
                    target: "mc_module::config::managed",
                    reasons = %reasons.join("; "),
                    "ck-mc: managed settings: failed"
                )
            }
            ConfigState::ConfigGated { refusal, .. }
            | ConfigState::NotDeliveryTarget { refusal, .. }
            | ConfigState::AnchorPending { refusal, .. } => tracing::warn!(
                target: "mc_module::config::managed",
                state = %state.as_str(),
                code = %refusal.code,
                error = %refusal.message,
                "ck-mc: managed settings: request was refused"
            ),
            _ => {
                tracing::info!(target: "mc_module::config::managed", state = %state.as_str(), "ck-mc: managed settings: state changed")
            }
        }
        if let Some(managed) = &self.managed {
            managed.state_arrived(state);
        }
    }
}

#[cfg(test)]
#[path = "managed_tests.rs"]
mod tests;
