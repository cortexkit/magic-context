//! Magic Context's configuration, read the way the plugin reads it.
//!
//! Two files: the user's (`MAGIC_CONTEXT_CONFIG_PATH`, else
//! `magic-context.module.jsonc` if present, or `magic-context.jsonc` in the
//! shared CortexKit config directory) and the project's
//! (`.cortexkit/magic-context.jsonc` in the project folder). Both may be JSON
//! with comments.
//!
//! A project file comes with a cloned repository, so it may not make a session
//! spend more or send private text somewhere else. The plugin's trust rules
//! (`config/project-security.ts`) apply here, with a stricter resolved-value
//! floor so more-specific project keys cannot lower a user's threshold:
//! - a project may raise the execute threshold and `protected_tokens`, never
//!   lower them, and may only raise a token threshold the user already set;
//! - `{env:…}`, `{file:…}` and `{vault:…}` are expanded in the user file
//!   only. `{vault:<credential id>}`, the whole value of a secret setting
//!   (`embedding.api_key`, `rerank.api_key`), names a key ck-mc reads from
//!   the CortexKit vault ([`crate::vault`]); it is never turned into text in
//!   the parsed file. In a project file all three stay the literal text
//!   written there, so a cloned repository can neither read the person's
//!   environment and files nor make ck-mc fetch a vault credential and send
//!   it to the endpoint;
//! - where text is embedded (provider, endpoint, query wording) is the user's
//!   choice alone, and so is where a search is reranked (`rerank.*`, the
//!   Synapse module `rerank.module` names included); a project may only
//!   turn reranking off.
//!
//! Each file is re-read when its modification time changes, so an edit
//! applies from the session's next pass without a restart.
//!
//! A build with the `managed-settings` switch takes the user's settings from
//! the daemon's managed settings instead of the user file (`managed`); the
//! project file is read as above either way. Both builds resolve the user's
//! settings through one `UserTier`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use cortexkit_paths::{EnvSource, SystemEnv};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[cfg(any(test, feature = "managed-settings", feature = "test-support"))]
pub mod convert;
#[cfg(any(test, feature = "managed-settings", feature = "test-support"))]
pub mod edit;
mod jsonc;
#[cfg(feature = "managed-settings")]
pub mod managed;
mod nightly_tasks;
#[cfg(any(test, feature = "managed-settings", feature = "test-support"))]
pub mod old_plugin;
#[cfg(feature = "managed-settings")]
mod plugin_opt_outs;
#[cfg(any(test, feature = "managed-settings", feature = "test-support"))]
pub mod review;
#[cfg(feature = "managed-settings")]
pub use review::install_task_kinds;
mod user_tier;

use crate::embedding;
use crate::vault::{ApiKey, Secret, Vault};

pub mod dreamer_settings;
pub mod pass_settings;
pub mod rerank;

use self::dreamer_settings::Settings as DreamerSettings;
use self::pass_settings::{Caveman, Settings};
#[cfg(not(feature = "test-support"))]
use user_tier::UserTier;
#[cfg(feature = "test-support")]
pub use user_tier::UserTier;

/// Every setting ck-mc knows. `rerank_backend` is user-only so a project can
/// turn reranking off without changing where the backend sends text or a key.
pub(crate) const MAX_MEMORY_BUDGET_TOKENS: u64 = 1_000_000;

pub const SETTINGS_SCHEMA_JSON: &str = include_str!("../../mc-module/assets/settings-schema.json");

/// The full settings catalog, including every nightly task a memory pack can
/// declare. Routing needs the titles even without managed settings.
pub(crate) fn settings_catalog() -> &'static Value {
    static VALUE: OnceLock<Value> = OnceLock::new();
    VALUE.get_or_init(|| {
        serde_json::from_str(SETTINGS_SCHEMA_JSON).expect("settings-schema.json parses")
    })
}

/// The highest execute threshold any setting can reach, as the plugin caps
/// it: above it too little room is left to act before the window fills.
const MAX_EXECUTE_THRESHOLD_PERCENTAGE: f64 = 90.0;
/// The lowest execute threshold the schema accepts.
const MIN_EXECUTE_THRESHOLD_PERCENTAGE: f64 = 20.0;
/// The range the schema accepts for a token threshold.
const MIN_THRESHOLD_TOKENS: f64 = 5_000.0;
const MAX_THRESHOLD_TOKENS: f64 = 2_000_000.0;
const DEFAULT_EXECUTE_THRESHOLD_PERCENTAGE: f64 = 65.0;
const DEFAULT_KEEP_REASONING_TOKENS: u64 = 10_000;

/// Where settings come from: the configuration files, or (in tests) fixed
/// values.
pub enum Config {
    Fixed(Box<Settings>),
    Files(Loader),
}

/// The current source of the user settings, as reported to the daemon.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SettingsSource {
    Unmanaged,
    #[cfg(feature = "managed-settings")]
    Waiting,
    #[cfg(feature = "managed-settings")]
    View,
    #[cfg(feature = "managed-settings")]
    SavedView,
    #[cfg(feature = "managed-settings")]
    Defaults,
    #[cfg(feature = "managed-settings")]
    File,
    /// The defaults, because the user file holds the 0.49 plugin's settings.
    #[cfg(feature = "managed-settings")]
    BesidePlugin,
    /// The last approved settings, for the same reason.
    #[cfg(feature = "managed-settings")]
    SavedBesidePlugin,
}

impl SettingsSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unmanaged => "unmanaged",
            #[cfg(feature = "managed-settings")]
            Self::Waiting => "waiting",
            #[cfg(feature = "managed-settings")]
            Self::View => "view",
            #[cfg(feature = "managed-settings")]
            Self::SavedView => "saved_view",
            #[cfg(feature = "managed-settings")]
            Self::Defaults => "defaults",
            #[cfg(feature = "managed-settings")]
            Self::File => "file",
            #[cfg(feature = "managed-settings")]
            Self::BesidePlugin => "beside_plugin",
            #[cfg(feature = "managed-settings")]
            Self::SavedBesidePlugin => "saved_beside_plugin",
        }
    }
}

impl From<Settings> for Config {
    fn from(settings: Settings) -> Self {
        Self::Fixed(Box::new(settings))
    }
}

impl Settings {
    /// Settings still come from the chat's configuration, but spend is
    /// attributed to the attested caller of this particular operation.
    pub fn with_spending_owner(mut self, owner: crate::spend::Owner) -> Self {
        if let Some(embedding) = &mut self.embedding {
            embedding.set_spend_owner(owner.clone());
        }
        if let rerank::Reranker::Remote(remote) = &mut self.rerank {
            remote.spend.owner = owner;
        }
        self
    }
}

impl Config {
    /// The settings for one session: its project folder, its model (as
    /// `provider/model`) and its usable window, which token thresholds are
    /// measured against.
    pub fn resolve(&self, project_root: Option<&str>, model_key: &str, usable: u64) -> Settings {
        self.resolve_for_project(project_root, None, model_key, usable)
    }

    pub fn resolve_for_project(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
        model_key: &str,
        usable: u64,
    ) -> Settings {
        self.resolve_for_project_with_tier_status(project_root, project_id, model_key, usable)
            .0
    }

    /// Personal retrieval can use the person's own key, not a credential from
    /// a managed settings view, even when both chats share the same project.
    pub fn resolve_personal(
        &self,
        project_root: Option<&str>,
        model_key: &str,
        usable: u64,
    ) -> Settings {
        let settings = match self {
            Self::Fixed(_) => self.resolve_for_project(None, None, model_key, usable),
            Self::Files(loader) => {
                loader.resolve_tiers(loader.personal_tiers(project_root), None, model_key, usable)
            }
        };
        settings.with_spending_owner(crate::spend::Owner::personal())
    }

    pub fn personal_mode(&self, project_root: Option<&str>) -> (bool, bool) {
        match self {
            Self::Fixed(_) => (true, true),
            Self::Files(loader) => {
                let (enabled, compaction) =
                    loader.with_cached_file(loader.user_path(), &mut config_warning, |value| {
                        value.as_ref().map_or((true, true), personal_mode_in_file)
                    });
                let enabled = enabled
                    && loader
                        .personal_project_tier(project_root)
                        .is_none_or(|project| !setting_is_off(&project, "/enabled"));
                (enabled, compaction)
            }
        }
    }

    pub fn personal_catalog(
        &self,
        project_root: Option<&str>,
    ) -> crate::catalog_definition::CatalogConfig {
        match self {
            Self::Fixed(_) => catalog_metadata(None, &[]),
            Self::Files(loader) => {
                let tiers = loader.personal_tiers(project_root);
                catalog_config(
                    tiers.user.as_ref().map(UserTier::value),
                    &tiers.overlays.iter().flatten().collect::<Vec<_>>(),
                    loader.user_path(),
                )
            }
        }
    }

    /// Resolve settings and report whether the project tier was consulted in
    /// the same lookup. A managed view counts even if its project layer is empty.
    /// Fixed test settings keep their historical folder-based label and read no project tier.
    pub(crate) fn resolve_for_project_with_tier_status(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
        model_key: &str,
        usable: u64,
    ) -> (Settings, bool) {
        match self {
            Self::Fixed(settings) => {
                let mut settings = settings.as_ref().clone();
                // Each resolution learns its Synapse lane afresh, as one
                // resolved from the files does.
                settings.embedding = settings
                    .embedding
                    .as_ref()
                    .map(embedding::Provider::unbound);
                (settings, project_root.is_some())
            }
            Self::Files(loader) => {
                let (tiers, project_consulted) =
                    loader.tiers_with_user(project_root.map(Path::new), project_id, || {
                        loader.user_tier()
                    });
                (
                    loader.resolve_tiers(tiers, project_id, model_key, usable),
                    project_consulted,
                )
            }
        }
    }

    /// Fit must not hold its input worker while the daemon prepares any tier.
    pub fn resolve_for_fit(
        &self,
        root: Option<&str>,
        id: &str,
        _now: std::time::Instant,
    ) -> Option<(Settings, bool)> {
        #[cfg(feature = "managed-settings")]
        if let Some(loader) = self
            .loader()
            .filter(|loader| loader.managed.is_some() && !loader.reads_plugin_opt_outs())
        {
            let (tiers, consulted) = loader.managed_fit_tiers(id, _now)?;
            return Some((loader.resolve_tiers(tiers, Some(id), "", 0), consulted));
        }
        Some(self.resolve_for_project_with_tier_status(root, Some(id), "", 0))
    }

    /// Resolve the settings an app can report without waiting for a view.
    pub fn resolve_for_project_now(
        &self,
        project_root: &str,
        project_id: &str,
        model_key: &str,
        usable: u64,
    ) -> Option<Settings> {
        match self {
            Self::Fixed(_) => Some(self.resolve_for_project(
                Some(project_root),
                Some(project_id),
                model_key,
                usable,
            )),
            Self::Files(loader) => {
                let tiers = loader.project_tiers_if_ready(Path::new(project_root), project_id)?;
                Some(loader.resolve_tiers(tiers, Some(project_id), model_key, usable))
            }
        }
    }

    /// Call Synapse through `link` for the embedding providers these
    /// settings resolve to. The module links its own configuration once, over
    /// its runner client.
    pub fn link_synapse(&mut self, link: &std::sync::Arc<embedding::synapse::Link>) {
        match self {
            Self::Fixed(settings) => {
                settings.embedding = settings
                    .embedding
                    .take()
                    .map(|provider| provider.with_synapse_link(link));
            }
            Self::Files(loader) => loader.synapse = Some(std::sync::Arc::clone(link)),
        }
    }

    /// The settings `tool.catalog` answers with (see [`Loader::catalog_config`]).
    /// Fixed settings answer with the files' defaults.
    pub fn catalog_config(
        &self,
        project_root: Option<&str>,
    ) -> crate::catalog_definition::CatalogConfig {
        self.catalog_for_project(project_root, None)
    }

    pub fn catalog_for_project(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
    ) -> crate::catalog_definition::CatalogConfig {
        match self {
            Self::Fixed(_) => catalog_metadata(None, &[]),
            Self::Files(loader) => {
                loader.catalog_for_project(project_root.map(Path::new), project_id)
            }
        }
    }

    /// A tool call checks availability, not the wording of the catalog.
    pub fn catalog_for_tool_call(
        &self,
        project_root: Option<&str>,
        project_id: Option<&str>,
    ) -> crate::catalog_definition::CatalogConfig {
        match self {
            Self::Fixed(_) => catalog_metadata(None, &[]),
            Self::Files(loader) => {
                let tiers = loader.tiers(project_root.map(Path::new), project_id);
                catalog_metadata(
                    tiers.user.as_ref().map(UserTier::value),
                    &tiers.overlays.iter().flatten().collect::<Vec<_>>(),
                )
            }
        }
    }

    /// The dreamer's settings, or `None` when the person switched it off
    /// (`dreamer.disable`). Fixed settings run it on the defaults.
    pub fn dreamer(&self) -> Option<DreamerSettings> {
        match self {
            Self::Fixed(_) => Some(DreamerSettings::default()),
            Self::Files(loader) => {
                dreamer_settings(loader.user_tier().as_ref().map(UserTier::value))
            }
        }
    }

    /// Only the person's own explicit opt-in can enable personal nightly work.
    pub fn personal_dreamer(&self) -> Option<DreamerSettings> {
        let Self::Files(loader) = self else {
            return None;
        };
        // The managed translation removes an explicit true, where true and
        // absent mean the same thing. Check the original file first.
        let path = loader.user_path();
        let settings = loader.with_cached_file(path, &mut config_warning, |value| {
            let value = value?;
            (value.pointer("/dreamer/enabled").and_then(Value::as_bool) == Some(true))
                .then(|| read_dreamer_settings(Some(UserTier::from_file(value, path).value())))
        })?;
        Some(Self::project_only_dreamer(settings))
    }

    /// A project may veto scheduled work, but cannot supply a model or a schedule.
    pub fn personal_project_allows_nightly(&self, root: &str, kind: Option<&str>) -> bool {
        let project = self
            .loader()
            .and_then(|loader| loader.personal_project_tier(Some(root)));
        project.is_none_or(|project| {
            project_allows_memory_work(&project)
                && dreamer_enabled(Some(&project))
                && !setting_is_off(&project, "/dreamer/enabled")
                && kind
                    .and_then(|kind| {
                        project
                            .pointer("/dreamer/tasks")?
                            .get(kind)?
                            .get("schedule")
                    })
                    .and_then(Value::as_str)
                    .is_none_or(|schedule| !schedule.trim().is_empty())
        })
    }

    /// Manual work does not require the project to allow scheduled work.
    pub fn personal_project_allows_manual_dreamer(&self, root: &str) -> bool {
        self.loader()
            .and_then(|loader| loader.personal_project_tier(Some(root)))
            .as_ref()
            .is_none_or(project_allows_memory_work)
    }

    /// Explicit commands use the person's own settings without enabling a round.
    pub fn personal_manual_dreamer(&self) -> DreamerSettings {
        let user = match self {
            Self::Files(loader) => loader.user_file_tier(),
            Self::Fixed(_) => None,
        };
        Self::project_only_dreamer(read_dreamer_settings(user.as_ref().map(UserTier::value)))
    }

    fn project_only_dreamer(mut settings: DreamerSettings) -> DreamerSettings {
        for task in [
            "maintain-docs",
            "keeper",
            "curate-workspace",
            "lift-workspace",
        ] {
            settings.schedules.entry(task.into()).or_default();
        }
        settings
    }

    /// Manual memory proposal answers use the project list from the dreamer
    /// settings even when the dreamer's automatic jobs are paused.
    pub fn keeper_tool_settings(&self) -> DreamerSettings {
        match self {
            Self::Fixed(_) => DreamerSettings::default(),
            Self::Files(loader) => {
                read_dreamer_settings(loader.user_tier().as_ref().map(UserTier::value))
            }
        }
    }

    /// Read the machine switch and project list without waiting for the user tier.
    /// Turning the dreamer off does not change which projects the list covers.
    pub fn dreamer_status(&self, project: &str) -> Option<(bool, bool)> {
        let tier = match self.loader() {
            Some(loader) => loader.user_tier_if_ready()?,
            None => None,
        };
        let user = tier.as_ref().map(UserTier::value);
        let maintenance = Maintenance::read(user.and_then(|user| user.get("dreamer")));
        let settings = DreamerSettings {
            projects: maintenance.projects,
            excluded_projects: maintenance.excluded,
            ..Default::default()
        };
        Some((dreamer_enabled(user), settings.runs_for(project)))
    }

    /// The startup setting, before the first scheduled dreamer round reads it again.
    pub fn initial_dreamer_enabled(&self) -> bool {
        match self {
            Self::Fixed(_) => true,
            Self::Files(loader) => loader.initial_dreamer_enabled,
        }
    }

    /// Read the settings source without resolving settings or waiting for them.
    pub fn settings_source(&self) -> SettingsSource {
        #[cfg(feature = "managed-settings")]
        if let Some(loader) = self.loader() {
            return loader.settings_source();
        }
        SettingsSource::Unmanaged
    }

    /// The loader that reads the settings files, when settings come from
    /// them.
    pub fn loader(&self) -> Option<&Loader> {
        match self {
            Self::Fixed(_) => None,
            Self::Files(loader) => Some(loader),
        }
    }
}

pub struct ToolOptions<'a> {
    pub fork: bool,
    pub dreamer: Option<&'a DreamerSettings>,
}

/// The dreamer's settings from the user's file, the same keys the 0.49
/// dreamer read: `dreamer.disable`, `dreamer.maxTokens` and each task's
/// `dreamer.tasks.<kind>.schedule`, plus which projects get maintenance and
/// each project's live branches besides its default branch ([`Maintenance`]).
/// The keeper also has its own project list and apply threshold. Only the
/// user's file is read: a project's file can't start background runs, choose
/// which projects get them or raise the token budget on this computer.
fn dreamer_settings(user: Option<&Value>) -> Option<DreamerSettings> {
    dreamer_enabled(user).then(|| read_dreamer_settings(user))
}

fn read_dreamer_settings(user: Option<&Value>) -> DreamerSettings {
    let dreamer = user.and_then(|user| user.get("dreamer"));
    let maintenance = Maintenance::read(dreamer);
    let mut settings = DreamerSettings {
        projects: maintenance.projects,
        excluded_projects: maintenance.excluded,
        keeper_projects: keeper_projects(dreamer),
        apply_min_confidence: keeper_apply_min_confidence(dreamer),
        branches: maintenance.branches,
        ..Default::default()
    };
    if let Some(budget) = dreamer
        .and_then(|dreamer| dreamer.get("maxTokens"))
        .and_then(integer)
        .filter(|budget| *budget > 0)
    {
        settings.budget_tokens = budget;
    }
    for (kind, task) in dreamer
        .and_then(|dreamer| dreamer.get("tasks"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if let Some(schedule) = task.get("schedule").and_then(Value::as_str) {
            let schedule = schedule.trim();
            if schedule.is_empty() || crate::cron::Cron::parse(schedule).is_some() {
                settings.schedules.insert(kind.clone(), schedule.to_owned());
            } else {
                tracing::info!(
                    target: "mc_module::config",
                    task = %kind,
                    ?schedule,
                    "ck-mc: the dreamer task's schedule is not a runnable five-field cron schedule; the default applies"
                );
            }
        }
    }
    settings
}

/// Which projects get background maintenance, and each project's live
/// branches besides its default branch, as the user's `dreamer` settings say.
///
/// The per-project keys decide when either is set: `maintenance_default`
/// (`all`, the default: every project with a session; `listed`: only the
/// projects switched on) and `project_settings`, by project id, with each
/// project's `maintenance` (`follow` the default, `on` or `off`) and
/// `branches`. Otherwise the older keys decide as they always did:
/// `projects`, the ids maintenance runs for (every project when absent), and
/// `branches`, each project's branches by id. A file that sets both kinds is
/// read by the per-project keys alone; the log says so once per file
/// ([`setting_notes`]).
struct Maintenance {
    /// [`DreamerSettings::projects`].
    projects: Option<BTreeSet<String>>,
    /// [`DreamerSettings::excluded_projects`].
    excluded: BTreeSet<String>,
    branches: HashMap<String, Vec<String>>,
}

impl Maintenance {
    fn read(dreamer: Option<&Value>) -> Self {
        match dreamer.filter(|dreamer| uses_project_settings(dreamer)) {
            Some(dreamer) => Self::per_project(dreamer),
            None => Self {
                projects: dreamer_projects(dreamer),
                excluded: BTreeSet::new(),
                branches: dreamer
                    .and_then(|dreamer| dreamer.get("branches"))
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(project, names)| {
                        let listed = branch_names(names);
                        if listed.is_none() {
                            tracing::warn!(
                                target: "mc_module::config",
                                %project,
                                "ck-mc: dreamer.branches entry is not a list of branch names; the project has one live branch"
                            );
                        }
                        Some((project.trim().to_owned(), listed?))
                    })
                    .collect(),
            },
        }
    }

    /// A value that can't be read never widens where maintenance runs: an
    /// unknown `maintenance_default` reads as `listed`, and a project whose
    /// `maintenance` can't be read is off.
    fn per_project(dreamer: &Value) -> Self {
        let listed = match dreamer.get("maintenance_default") {
            None => false,
            Some(choice) => match choice.as_str() {
                Some("all") => false,
                Some("listed") => true,
                _ => {
                    tracing::warn!(
                        target: "mc_module::config",
                        "ck-mc: dreamer.maintenance_default is neither \"all\" nor \"listed\"; only projects switched on get maintenance"
                    );
                    true
                }
            },
        };
        let entries = dreamer.get("project_settings");
        if entries.is_some_and(|entries| !entries.is_object()) {
            tracing::warn!(
                target: "mc_module::config",
                "ck-mc: dreamer.project_settings is not a map of project ids; no project's own setting applies"
            );
        }
        let mut on = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        let mut branches = HashMap::new();
        for (project, entry) in entries.and_then(Value::as_object).into_iter().flatten() {
            let id = project.trim().to_owned();
            match entry.get("maintenance").map(Value::as_str) {
                None | Some(Some("follow")) if entry.is_object() => {}
                Some(Some("on")) => {
                    on.insert(id.clone());
                }
                Some(Some("off")) => {
                    excluded.insert(id.clone());
                }
                _ => {
                    tracing::warn!(
                        target: "mc_module::config",
                        %project,
                        "ck-mc: dreamer.project_settings entry's maintenance is not \"follow\", \"on\" or \"off\"; maintenance is off for the project"
                    );
                    excluded.insert(id.clone());
                }
            }
            let Some(names) = entry.get("branches") else {
                continue;
            };
            match branch_names(names) {
                Some(listed) => {
                    branches.insert(id, listed);
                }
                None => tracing::warn!(
                    target: "mc_module::config",
                    %project,
                    "ck-mc: dreamer.project_settings entry's branches is not a list of branch names; the project has one live branch"
                ),
            }
        }
        if listed {
            Self {
                projects: Some(on),
                excluded: BTreeSet::new(),
                branches,
            }
        } else {
            Self {
                projects: None,
                excluded,
                branches,
            }
        }
    }
}

/// Whether the `dreamer` settings set either per-project key, so that the
/// older `projects` and `branches` are not read.
fn uses_project_settings(dreamer: &Value) -> bool {
    dreamer.get("maintenance_default").is_some() || dreamer.get("project_settings").is_some()
}

/// A project's branch names, trimmed, without empty ones; `None` when the
/// value is not a list of names. The caller leaves such an entry out with a
/// warning: the project then has one line, as it had before the setting
/// existed.
fn branch_names(names: &Value) -> Option<Vec<String>> {
    names.as_array().and_then(|names| {
        names
            .iter()
            .map(|name| name.as_str().map(|name| name.trim().to_owned()))
            .filter(|name| name.as_ref().is_none_or(|name| !name.is_empty()))
            .collect()
    })
}

fn dreamer_projects(dreamer: Option<&Value>) -> Option<BTreeSet<String>> {
    let projects = dreamer?.get("projects")?;
    let listed = projects.as_array().and_then(|projects| {
        projects
            .iter()
            .map(|project| project.as_str().map(|id| id.trim().to_owned()))
            .collect()
    });
    // An unreadable list must not widen where the dreamer runs.
    if listed.is_none() {
        tracing::warn!(
            target: "mc_module::config",
            "ck-mc: dreamer.projects is not a list of project ids; the dreamer runs for no project"
        );
    }
    Some(listed.unwrap_or_default())
}

fn keeper_projects(dreamer: Option<&Value>) -> Option<Vec<String>> {
    let projects = dreamer?.pointer("/tasks/keeper/projects")?;
    let listed = projects.as_array().and_then(|ids| {
        ids.iter()
            .map(|id| id.as_str().map(|id| id.trim().to_owned()))
            .filter(|id| id.as_ref().is_none_or(|id| !id.is_empty()))
            .collect()
    });
    // An unreadable list must not widen where the keeper runs.
    if listed.is_none() {
        tracing::warn!(
            target: "mc_module::config",
            "ck-mc: dreamer.tasks.keeper.projects is not a list of project ids; the keeper runs for no project"
        );
    }
    Some(listed.unwrap_or_default())
}

/// The keeper threshold no verdict reaches (confidence runs 0 to 100), so
/// every row-changing verdict becomes a proposal.
const KEEPER_PROPOSE_EVERY_CHANGE: u64 = 101;

/// The confidence a row-changing keeper verdict needs to apply itself.
/// `apply` decides when it is set: `propose` (101, nothing applies itself)
/// or `when_sure` (90). Otherwise the older `apply_min_confidence` number
/// keeps its meaning: absent means the default; a value outside 0 to 101 is
/// refused with a warning and the default applies. An `apply` value that is
/// neither choice is refused with a warning and read as unset.
fn keeper_apply_min_confidence(dreamer: Option<&Value>) -> u64 {
    let default = dreamer_settings::DEFAULT_KEEPER_APPLY_MIN_CONFIDENCE;
    if let Some(apply) = dreamer.and_then(|dreamer| dreamer.pointer("/tasks/keeper/apply")) {
        match apply.as_str() {
            Some("propose") => return KEEPER_PROPOSE_EVERY_CHANGE,
            Some("when_sure") => return default,
            _ => tracing::warn!(
                target: "mc_module::config",
                "ck-mc: dreamer.tasks.keeper.apply is neither \"propose\" nor \"when_sure\"; it is ignored"
            ),
        }
    }
    let Some(value) =
        dreamer.and_then(|dreamer| dreamer.pointer("/tasks/keeper/apply_min_confidence"))
    else {
        return default;
    };
    match integer(value).filter(|confidence| *confidence <= KEEPER_PROPOSE_EVERY_CHANGE) {
        Some(confidence) => confidence,
        None => {
            tracing::warn!(
                target: "mc_module::config",
                "ck-mc: dreamer.tasks.keeper.apply_min_confidence is not a whole number from 0 to 101; the default of 90 applies"
            );
            default
        }
    }
}

/// Whether the nightly review of what is known about the person can run. It
/// is on by default; an empty schedule or `dreamer.disable` switches it off.
/// Only the user's file decides, as for every nightly task.
fn person_review_runs(user: &Value) -> bool {
    dreamer_enabled(Some(user))
        && user
            .pointer("/dreamer/tasks/review-user-memories/schedule")
            .and_then(Value::as_str)
            .is_none_or(|schedule| !schedule.trim().is_empty())
}

fn dreamer_enabled(user: Option<&Value>) -> bool {
    user.and_then(|user| user.pointer("/dreamer/disable"))
        .and_then(Value::as_bool)
        != Some(true)
}

fn setting_is_off(tier: &Value, path: &str) -> bool {
    tier.pointer(path).and_then(Value::as_bool) == Some(false)
}

fn own_chats_mode(value: &Value) -> Option<(bool, bool)> {
    match value.as_str()? {
        "all" => Some((true, true)),
        "memories" => Some((true, false)),
        "nothing" => Some((false, false)),
        _ => None,
    }
}

fn personal_mode_in_file(user: &Value) -> (bool, bool) {
    user.pointer("/own_chats/manage")
        .and_then(own_chats_mode)
        .unwrap_or_else(|| {
            (
                !setting_is_off(user, "/enabled"),
                !setting_is_off(user, "/compaction/enabled"),
            )
        })
}

fn project_allows_memory_work(project: &Value) -> bool {
    !setting_is_off(project, "/enabled") && !setting_is_off(project, "/memory/enabled")
}

#[derive(Default)]
struct Cached {
    initialized: bool,
    modified: Option<SystemTime>,
    value: Option<Value>,
    warned: HashSet<String>,
}

/// Reads the two files, keeping each parsed copy until the file changes.
pub struct Loader {
    user_path: PathBuf,
    cache: Mutex<HashMap<PathBuf, Cached>>,
    initial_dreamer_enabled: bool,
    /// Where `{vault:…}` keys in the user file are read.
    vault: std::sync::Arc<Vault>,
    spend: Option<crate::spend::Reporter>,
    /// How a Synapse embedding provider calls Synapse; `None` outside the
    /// module, where nothing is embedded.
    synapse: Option<std::sync::Arc<embedding::synapse::Link>>,
    /// Where the user tier comes from when the daemon manages the settings
    /// ([`managed`]); `None` reads the user file.
    #[cfg(feature = "managed-settings")]
    managed: Option<std::sync::Arc<managed::Managed>>,
    #[cfg(feature = "managed-settings")]
    plugin_opt_outs: plugin_opt_outs::Files,
    #[cfg(feature = "managed-settings")]
    installed_tasks: Option<BTreeSet<String>>,
}

const MODULE_USER_FILE: &str = "magic-context.module.jsonc";

#[cfg(feature = "managed-settings")]
fn is_module_user_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == MODULE_USER_FILE)
}

impl Loader {
    /// Choose the user file from the shared config directory unless overridden.
    pub fn from_environment() -> Self {
        Self::from_env(&SystemEnv).expect("invalid Magic Context user config path")
    }

    fn from_env(env: &impl EnvSource) -> Result<Self, String> {
        let path = match env.var_os("MAGIC_CONTEXT_CONFIG_PATH") {
            Some(path) => {
                let path = PathBuf::from(
                    path.to_str()
                        .ok_or("MAGIC_CONTEXT_CONFIG_PATH must be UTF-8")?
                        .trim(),
                );
                if !path.is_absolute() {
                    return Err("MAGIC_CONTEXT_CONFIG_PATH must be an absolute path to a user config file (not blank)".into());
                }
                if !path.exists() {
                    tracing::info!(
                        target: "mc_module::config",
                        path = %path.display(),
                        "ck-mc: MAGIC_CONTEXT_CONFIG_PATH file not found; continuing without user config (no XDG or legacy fallback)"
                    );
                }
                path
            }
            None => {
                let folder = cortexkit_paths::with_env(env)
                    .cortexkit_config_dir()
                    .map_err(|error| error.to_string())?;
                detect_user_file(&folder)
            }
        };
        Ok(Self::with_user_path(path))
    }

    pub fn with_user_path(user_path: PathBuf) -> Self {
        Self {
            user_path,
            cache: Mutex::new(HashMap::new()),
            initial_dreamer_enabled: true,
            vault: Vault::none(),
            spend: None,
            synapse: None,
            #[cfg(feature = "managed-settings")]
            managed: None,
            #[cfg(feature = "managed-settings")]
            plugin_opt_outs: plugin_opt_outs::Files::default(),
            #[cfg(feature = "managed-settings")]
            installed_tasks: None,
        }
    }

    /// The user file this loader reads, and the one ck-mc declares to the
    /// daemon.
    pub fn user_path(&self) -> &Path {
        &self.user_path
    }

    /// Read eligible `{vault:…}` keys from `vault`, starting with the user
    /// tier in force before the vault starts.
    pub fn with_vault(mut self, vault: std::sync::Arc<Vault>) -> Self {
        self.vault = vault;
        let user = self.user_tier_now();
        register_vault_keys(user.as_ref(), &self.vault);
        self.initial_dreamer_enabled = dreamer_enabled(user.as_ref().map(UserTier::value));
        self
    }

    #[doc(hidden)]
    pub fn with_spend_reporter(mut self, reporter: crate::spend::Reporter) -> Self {
        self.spend = Some(reporter);
        self
    }

    /// The user tier as the settings resolve it now. With managed settings
    /// this may wait, once, for the daemon's first answer ([`managed`]).
    fn user_tier(&self) -> Option<UserTier> {
        #[cfg(feature = "managed-settings")]
        if let Some(managed) = &self.managed {
            return self.with_plugin_opt_outs(managed.user_tier(|| self.user_file_tier()));
        }
        self.user_file_tier()
    }

    /// [`Self::user_tier`] without waiting.
    fn user_tier_now(&self) -> Option<UserTier> {
        #[cfg(feature = "managed-settings")]
        if let Some(managed) = &self.managed {
            return self.with_plugin_opt_outs(managed.user_tier_now(|| self.user_file_tier()));
        }
        self.user_file_tier()
    }

    fn user_tier_if_ready(&self) -> Option<Option<UserTier>> {
        #[cfg(feature = "managed-settings")]
        if let Some(managed) = &self.managed {
            return managed
                .user_tier_if_ready(|| self.user_file_tier())
                .map(|tier| self.with_plugin_opt_outs(tier));
        }
        Some(self.user_file_tier())
    }

    fn project_tiers_if_ready(&self, project_root: &Path, id: &str) -> Option<Tiers> {
        #[cfg(feature = "managed-settings")]
        if let Some(managed) = &self.managed {
            if self.reads_plugin_opt_outs() {
                return Some(self.tiers(Some(project_root), Some(id)));
            }
            return managed.project_tiers_if_ready(id, || self.user_file_tier());
        }
        Some(self.tiers(Some(project_root), Some(id)))
    }

    /// The user file, read the way this build reads it ([`UserTier::from_file`]).
    fn user_file_tier(&self) -> Option<UserTier> {
        let path = self.user_path();
        self.with_cached_file(path, &mut config_warning, |value| {
            let user = value.map(|value| UserTier::from_file(value, path));
            register_vault_keys(user.as_ref(), &self.vault);
            user
        })
    }

    /// The local project file is the only overlay for a personal chat.
    /// Do not expand repository-supplied strings or ask the daemon for tiers.
    fn personal_project_tier(&self, root: Option<&str>) -> Option<Value> {
        let path = detect_config_file(&Path::new(root?).join(".cortexkit"));
        let mut value = self.read(&path)?;
        // The general embedding resolver accepts a project's literal key.
        // Personal chats must keep using only the person's own credential.
        if let Some(embedding) = value.get_mut("embedding").and_then(Value::as_object_mut) {
            embedding.remove("api_key");
        }
        #[cfg(feature = "managed-settings")]
        let value = UserTier::from_managed(value).into_value();
        Some(value)
    }

    fn personal_tiers(&self, root: Option<&str>) -> Tiers {
        Tiers {
            user: self.user_file_tier(),
            overlays: [None, self.personal_project_tier(root)],
        }
    }

    pub fn resolve(&self, project_root: Option<&Path>, model_key: &str, usable: u64) -> Settings {
        self.resolve_for_project(project_root, None, model_key, usable)
    }

    fn resolve_for_project(
        &self,
        project_root: Option<&Path>,
        project_id: Option<&str>,
        model_key: &str,
        usable: u64,
    ) -> Settings {
        self.resolve_tiers(
            self.tiers(project_root, project_id),
            project_id,
            model_key,
            usable,
        )
    }

    fn resolve_tiers(
        &self,
        tiers: Tiers,
        project_id: Option<&str>,
        model_key: &str,
        usable: u64,
    ) -> Settings {
        let mut settings = resolve_layers(
            tiers.user.as_ref().map(UserTier::value),
            &tiers.overlays.iter().flatten().collect::<Vec<_>>(),
            model_key,
            usable,
            &self.vault,
        );
        if let Some(link) = &self.synapse {
            settings.embedding = settings
                .embedding
                .map(|provider| provider.with_synapse_link(link));
        }
        if let Some(reporter) = &self.spend {
            let context = crate::spend::Context {
                reporter: Some(reporter.clone()),
                owner: crate::spend::Owner::new(project_id, None),
            };
            if let Some(embedding) = &mut settings.embedding {
                embedding.set_spend_context(context.clone());
            }
            if let rerank::Reranker::Remote(remote) = &mut settings.rerank {
                remote.spend = context;
            }
        }
        settings
    }

    /// The settings `tool.catalog` answers with, for a project folder or, on
    /// an unscoped preflight, the user's file alone.
    pub fn catalog_config(
        &self,
        project_root: Option<&Path>,
    ) -> crate::catalog_definition::CatalogConfig {
        self.catalog_for_project(project_root, None)
    }

    fn catalog_for_project(
        &self,
        project_root: Option<&Path>,
        project_id: Option<&str>,
    ) -> crate::catalog_definition::CatalogConfig {
        let (tiers, _) = self.tiers_with_user(project_root, project_id, || {
            if project_id.is_some() {
                // After the project wait, don't start a second wait for the
                // user tier. This fallback can still offer a tool the missing
                // project settings would disable.
                self.user_tier_now()
            } else {
                self.user_tier()
            }
        });
        catalog_config(
            tiers.user.as_ref().map(UserTier::value),
            &tiers.overlays.iter().flatten().collect::<Vec<_>>(),
            self.user_path(),
        )
    }

    fn tiers(&self, project_root: Option<&Path>, project_id: Option<&str>) -> Tiers {
        self.tiers_with_user(project_root, project_id, || self.user_tier())
            .0
    }

    fn tiers_with_user(
        &self,
        project_root: Option<&Path>,
        _project_id: Option<&str>,
        user_tier: impl FnOnce() -> Option<UserTier>,
    ) -> (Tiers, bool) {
        #[cfg(feature = "managed-settings")]
        if let Some(managed) = &self.managed {
            if self.reads_plugin_opt_outs() {
                let project = project_root.and_then(|root| {
                    let path = detect_config_file(&root.join(".cortexkit"));
                    self.plugin_opt_outs
                        .read(&path, true, self.installed_tasks.as_ref())
                });
                let consulted = project.is_some();
                return (
                    Tiers {
                        user: user_tier(),
                        overlays: [None, project],
                    },
                    consulted,
                );
            }
            if let Some(tiers) = _project_id.and_then(|id| managed.project_tiers(id)) {
                return (tiers, true);
            }
            return (
                Tiers {
                    user: user_tier(),
                    overlays: [None, None],
                },
                false,
            );
        }
        (
            Tiers {
                user: user_tier(),
                overlays: [
                    None,
                    project_root
                        .map(|root| detect_config_file(&root.join(".cortexkit")))
                        .and_then(|path| self.read(&path)),
                ],
            },
            project_root.is_some(),
        )
    }

    fn read(&self, path: &Path) -> Option<Value> {
        self.read_with_warning(path, &mut config_warning)
    }

    fn read_with_warning(&self, path: &Path, warn: &mut dyn FnMut(String)) -> Option<Value> {
        self.with_cached_file(path, warn, |value| value)
    }

    #[cfg(feature = "test-support")]
    pub fn read_with_warning_for_test(
        &self,
        path: &Path,
        warn: &mut dyn FnMut(String),
    ) -> Option<Value> {
        self.read_with_warning(path, warn)
    }

    // Install eligibility before another reader can apply a newer file tier.
    fn with_cached_file<T>(
        &self,
        path: &Path,
        warn: &mut dyn FnMut(String),
        use_value: impl FnOnce(Option<Value>) -> T,
    ) -> T {
        let mut cache = self.cache.lock().expect("config cache");
        let modified = fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let entry = cache.entry(path.to_path_buf()).or_default();
        if !entry.initialized || entry.modified != modified {
            let initial = !entry.initialized;
            let read = fs::read_to_string(path);
            // A read that failed for any other reason than a missing file
            // says nothing about the file, so the next caller reads again:
            // the file's time may never change once it can be read.
            if !matches!(&read, Err(error) if error.kind() != std::io::ErrorKind::NotFound) {
                entry.initialized = true;
                entry.modified = modified;
            }
            match read {
                Ok(raw) => {
                    let mut parsed = jsonc::parse(&raw);
                    if !parsed.value.is_object() {
                        if !initial && parsed.issue.is_none() {
                            parsed.issue = Some("1:1: expected an object".to_owned());
                        }
                        parsed.value = Value::Object(serde_json::Map::new());
                    }
                    // Each line once per file for the process's life, so an
                    // edit that leaves the key as it was logs nothing again.
                    for note in setting_notes(&parsed.value, path == self.user_path()) {
                        if entry.warned.insert(note.clone()) {
                            warn(format!("{}: {note}", path.display()));
                        }
                    }
                    #[cfg(feature = "managed-settings")]
                    if let Some(installed) = self
                        .installed_tasks
                        .as_ref()
                        .filter(|_| parsed.issue.is_none())
                    {
                        for task in nightly_tasks::unused(&parsed.value, installed) {
                            nightly_tasks::log_unused(path, task);
                        }
                    }
                    if let Some(issue) = parsed.issue {
                        let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
                        if entry.warned.insert(digest) {
                            let recovery = if !initial {
                                "keeping the previous configuration for this file."
                            } else if parsed.value.as_object().is_some_and(|map| !map.is_empty()) {
                                "recovered values were applied, but the file must be fixed."
                            } else {
                                "using defaults for this file."
                            };
                            warn(format!("{}:{issue}; {recovery}", path.display()));
                        }
                        if initial {
                            entry.value = Some(parsed.value);
                        }
                    } else {
                        entry.value = Some(parsed.value);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => entry.value = None,
                Err(error) => {
                    if entry.warned.insert(error.to_string()) {
                        warn(format!("{}: failed to read config: {error}; keeping the previous configuration for this file.", path.display()));
                    }
                }
            }
        }
        use_value(entry.value.clone())
    }
}

fn config_warning(warning: String) {
    tracing::info!(target: "mc_module::config", %warning, "ck-mc: configuration warning");
}

/// Settings kept apart until the session's model and window are known.
#[derive(Clone, Default)]
struct Tiers {
    user: Option<UserTier>,
    overlays: [Option<Value>; 2], // workspace, then project
}

/// What a file's settings call for in the log: an obsolete or retired key
/// that is ignored, a `clock_note` that can't be used, and a `rerank.module` or
/// `embedding.module` that names no module ck-mc may call. `user` is whether
/// this is the user's file, the only one those settings are read from.
fn setting_notes(value: &Value, user: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if value.get("temporal_awareness").is_some() {
        notes.push(
            "temporal_awareness is obsolete and ignored: ck-mc no longer adds time markers to messages; clock_note sets how often an agent is told the time"
                .to_owned(),
        );
    }
    if value.pointer("/compaction/enabled").is_some() {
        notes.push(
            "compaction.enabled only affects your own chats when set in your personal settings; Magic Context always shortens long chats for agents"
                .to_owned(),
        );
    }
    if let Some(clock_note) = value.get("clock_note") {
        if !user {
            notes.push("clock_note is read from the user's file only; ignored here".to_owned());
        } else if let Err(error) = crate::clock_note::parse_interval(clock_note) {
            notes.push(format!("{error}; the default of 30m applies"));
        }
    }
    if user {
        notes.extend(crate::synapse_catalog::module_note(value, "rerank"));
        notes.extend(crate::synapse_catalog::module_note(value, "embedding"));
        notes.extend(nightly_tasks::notes(value));
        notes.extend(superseded_project_keys(value));
    }
    notes
}

/// The note for a user file that sets both the per-project maintenance keys
/// and the older ones they replace: only the per-project keys are read
/// ([`Maintenance`]).
fn superseded_project_keys(value: &Value) -> Option<String> {
    let dreamer = value
        .get("dreamer")
        .filter(|dreamer| uses_project_settings(dreamer))?;
    let older: Vec<_> = ["projects", "branches"]
        .into_iter()
        .filter(|key| dreamer.get(key).is_some())
        .map(|key| format!("dreamer.{key}"))
        .collect();
    if older.is_empty() {
        return None;
    }
    let (verb, pronoun) = if older.len() == 1 {
        ("is", "its")
    } else {
        ("are", "their")
    };
    Some(format!(
        "{} {verb} ignored: dreamer.maintenance_default or dreamer.project_settings is set and takes {pronoun} place",
        older.join(" and ")
    ))
}

#[cfg(any(test, feature = "test-support"))]
fn resolve_tiers(
    user: Option<&Value>,
    project: Option<&Value>,
    model_key: &str,
    usable: u64,
    vault: &Vault,
) -> Settings {
    let overlays = project.into_iter().collect::<Vec<_>>();
    resolve_layers(user, &overlays, model_key, usable, vault)
}

/// Merge the user tier and any overlays into one session's settings.
fn resolve_layers(
    user: Option<&Value>,
    overlays: &[&Value],
    model_key: &str,
    usable: u64,
    vault: &Vault,
) -> Settings {
    let empty = Value::Null;
    let user = user.unwrap_or(&empty);
    let tiers = || std::iter::once(user).chain(overlays.iter().copied());
    let (execute_threshold_percentage, execute_threshold_source) =
        execute_threshold(user, overlays, model_key, usable);
    let mut settings = Settings {
        execute_threshold_percentage,
        execute_threshold_source,
        observes_person: person_review_runs(user),
        ..Settings::default()
    };

    let mut reasoning: Option<Value> = None;
    for tier in tiers() {
        if let Some(value) = tier.get("keep_reasoning_tokens") {
            let valid = |value: &Value| integer(value).is_some_and(|n| n <= 1_000_000);
            let value = match value {
                Value::Object(map) => Value::Object(
                    map.iter()
                        .filter(|(_, value)| valid(value))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
                value if valid(value) => value.clone(),
                _ => continue,
            };
            match (&mut reasoning, &value) {
                (Some(Value::Object(existing)), Value::Object(overrides)) => {
                    existing.extend(overrides.clone());
                }
                _ => reasoning = Some(value),
            }
        }
    }
    settings.keep_reasoning_tokens = match reasoning {
        Some(Value::Object(map)) => reasoning_value(&map, model_key)
            .and_then(integer)
            .unwrap_or(DEFAULT_KEEP_REASONING_TOKENS),
        Some(value) => integer(&value).unwrap_or(DEFAULT_KEEP_REASONING_TOKENS),
        None => DEFAULT_KEEP_REASONING_TOKENS,
    };

    let protected_tokens = |tier: &Value| {
        tier.get("protected_tokens")
            .and_then(integer)
            .filter(|tokens| (4_000..=1_000_000).contains(tokens))
    };
    // The derived floor depends on the runner's usable window, not the file.
    // Keep the tiers separate until that geometry is available here.
    settings.protected_tokens = protected_tokens(user);
    for count in overlays.iter().filter_map(|tier| protected_tokens(tier)) {
        if count
            >= settings
                .protected_tokens
                .unwrap_or_else(|| pass_settings::default_protected_tokens(usable))
        {
            settings.protected_tokens = Some(count);
        }
    }

    for tier in tiers() {
        if let Some(map) = tier.get("protected_tools").and_then(Value::as_object) {
            for (name, count) in map {
                if let Some(count) = integer(count) {
                    settings
                        .protected_tools
                        .insert(crate::neutral::normalize_tool_name(name), count);
                }
            }
        }
        if let Some(share) = in_range(tier, "/history_budget_percentage", 0.05, 0.5) {
            settings.history_budget_percentage = share;
        }
        if let Some(enabled) = tier.pointer("/memory/enabled").and_then(Value::as_bool) {
            settings.memory_enabled = enabled;
        }
        if let Some(enabled) = tier
            .pointer("/project_docs/enabled")
            .and_then(Value::as_bool)
        {
            settings.project_docs_enabled = enabled;
        }
        if let Some(promote) = tier
            .pointer("/memory/auto_promote")
            .and_then(Value::as_bool)
        {
            settings.auto_promote = promote;
        }
        // The head limits the memory and profile total to the history budget's
        // share of the window (`summary::head::bounded_memory_budgets`). A
        // number above the schema's bound was valid before there was one, and
        // counts as the bound.
        if let Some(budget) = whole_in_range(tier, "/memory/injection_budget_tokens", 500, u64::MAX)
        {
            settings.memory_budget_tokens = budget.min(MAX_MEMORY_BUDGET_TOKENS);
        }
        // A project may turn the mural on or off, as in the plugin: it only
        // changes how the project's own memories are shown.
        if let Some(enabled) = tier.pointer("/mural/enabled").and_then(Value::as_bool) {
            settings.mural_enabled = enabled;
        }
        let auto = &mut settings.auto_search;
        if let Some(enabled) = tier
            .pointer("/memory/auto_search/enabled")
            .and_then(Value::as_bool)
        {
            auto.enabled = enabled;
        }
        if let Some(threshold) = in_range(tier, "/memory/auto_search/score_threshold", 0.3, 0.95) {
            auto.score_threshold = threshold;
        }
        if let Some(chars) = whole_in_range(tier, "/memory/auto_search/min_prompt_chars", 5, 500) {
            auto.min_prompt_chars = chars as usize;
        }
    }
    settings.git_commits_enabled = tiers()
        .filter_map(|tier| {
            tier.pointer("/memory/git_commit_indexing/enabled")
                .and_then(Value::as_bool)
        })
        .next_back()
        .unwrap_or(false);
    // The plugin drops an out-of-range value, so the other tier or the
    // default applies.
    for tier in tiers() {
        if let Some(days) = whole_in_range(tier, "/memory/git_commit_indexing/since_days", 7, 3650)
        {
            settings.git_since_days = days;
        }
        if let Some(commits) =
            whole_in_range(tier, "/memory/git_commit_indexing/max_commits", 100, 20_000)
        {
            settings.git_max_commits = commits;
        }
    }
    let embedding =
        embedding::Provider::from_tiers_in(user, overlays.last().copied().unwrap_or(&empty), vault);
    settings.invalid_remote_embedding = embedding.is_err();
    settings.embedding = embedding.ok().flatten();
    settings.rerank = rerank::Reranker::from_layers_in(user, overlays, vault);
    settings.caveman = caveman(user, tiers());
    settings.commit_clusters = commit_clusters(tiers());
    // Only the user sets the language; a project file cannot.
    settings.language = user
        .pointer("/language")
        .and_then(Value::as_str)
        .map(|language| language.trim().to_ascii_lowercase())
        .filter(|language| !language.is_empty());
    // Only the user keeps child sessions: keeping widens what is stored, so a
    // project file must not turn it on.
    settings.keep_subagents = user
        .get("keep_subagents")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Only the user sets how often an agent is told the time: a cloned
    // repository can neither add notes to every session nor take them away.
    // A value that can't be used leaves the default, and the file's read
    // logs why (`setting_notes`).
    if let Some(Ok(interval)) = user
        .get("clock_note")
        .map(crate::clock_note::parse_interval)
    {
        settings.clock_note = interval;
    }
    settings
}

/// `commit_cluster_trigger`: on unless the last tier that sets `enabled`
/// turns it off, with `min_clusters` (at least 1, default 3) from the last
/// tier that sets a valid one.
fn commit_clusters<'a>(tiers: impl Iterator<Item = &'a Value>) -> Option<u64> {
    let mut enabled = true;
    let mut min = 3;
    for tier in tiers {
        if let Some(on) = tier
            .pointer("/commit_cluster_trigger/enabled")
            .and_then(Value::as_bool)
        {
            enabled = on;
        }
        if let Some(clusters) = tier
            .pointer("/commit_cluster_trigger/min_clusters")
            .and_then(integer)
            .filter(|clusters| *clusters >= 1)
        {
            min = clusters;
        }
    }
    enabled.then_some(min)
}

/// `caveman_text_compression`: on when the last tier that sets `enabled`
/// turns it on, with `min_chars` (100 to 10,000, default 500) from the last
/// tier that sets a valid one; an out-of-range value is ignored, as the
/// plugin's loader falls back to the default for an invalid leaf. The word rules follow the user-level `language`: English
/// when it is unset, `en`, `en-*` or not a known code (the values that give no
/// reply-language directive), as `cavemanWordRulesForLanguage` decides.
fn caveman<'a>(user: &Value, tiers: impl Iterator<Item = &'a Value>) -> Option<Caveman> {
    let mut enabled = false;
    let mut min_chars = 500;
    for tier in tiers {
        if let Some(on) = tier
            .pointer("/caveman_text_compression/enabled")
            .and_then(Value::as_bool)
        {
            enabled = on;
        }
        if let Some(chars) = tier
            .pointer("/caveman_text_compression/min_chars")
            .and_then(integer)
            .filter(|chars| (100..=10_000).contains(chars))
        {
            min_chars = chars;
        }
    }
    if !enabled {
        return None;
    }
    let code = user
        .pointer("/language")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let english_word_rules = code == "en"
        || code.starts_with("en-")
        || crate::catalog_definition::primary_language_directive(Some(&code)).is_empty();
    Some(Caveman {
        min_chars,
        english_word_rules,
    })
}

/// The catalog's settings from the two tiers, read as the plugin reads them.
/// Invalid entries are skipped, so a typo falls back to the default wording
/// rather than refusing every catalog. What the model is told about where
/// its text goes (tool descriptions, the guidance override) is the user's
/// choice alone; a project may pick the light or full wording.
fn catalog_config(
    user: Option<&Value>,
    overlays: &[&Value],
    user_path: &Path,
) -> crate::catalog_definition::CatalogConfig {
    let mut config = catalog_metadata(user, overlays);
    config.guidance_override = user.and_then(|user| guidance_override(user, user_path));
    config
}

#[cfg(feature = "test-support")]
pub fn catalog_config_for_test(
    user: Option<&Value>,
    overlays: &[&Value],
    user_path: &Path,
) -> crate::catalog_definition::CatalogConfig {
    catalog_config(user, overlays, user_path)
}

fn catalog_metadata(
    user: Option<&Value>,
    overlays: &[&Value],
) -> crate::catalog_definition::CatalogConfig {
    use crate::catalog_definition::{CatalogConfig, Surface};

    let tiers = || user.into_iter().chain(overlays.iter().copied());
    let last_bool = |pointer: &str, default: bool| {
        tiers()
            .filter_map(|tier| tier.pointer(pointer).and_then(Value::as_bool))
            .next_back()
            .unwrap_or(default)
    };
    let surface = |value: &Value| match value.as_str() {
        Some("full") => Some(Surface::Full),
        Some("light") => Some(Surface::Light),
        _ => None,
    };
    let mut surface_default = Surface::Full;
    let mut surface_models = std::collections::BTreeMap::new();
    for tier in tiers() {
        if let Some(default) = tier.pointer("/prompt_surface/default").and_then(surface) {
            surface_default = default;
        }
        if let Some(models) = tier
            .pointer("/prompt_surface/models")
            .and_then(Value::as_object)
        {
            for (key, value) in models {
                if let (false, Some(surface)) = (key.trim().is_empty(), surface(value)) {
                    surface_models.insert(key.clone(), surface);
                }
            }
        }
    }
    let tool_descriptions = user
        .and_then(|user| user.pointer("/prompt_surface/tool_descriptions"))
        .and_then(Value::as_object)
        .map(|descriptions| {
            descriptions
                .iter()
                .filter(|(tool, _)| crate::catalog_definition::definition().tool(tool).is_some())
                .filter_map(|(tool, text)| {
                    let text = text.as_str().filter(|text| !text.trim().is_empty())?;
                    Some((tool.clone(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    CatalogConfig {
        // The module-only version does not run smart notes, the dreamer, or
        // the slash commands yet; see `crate::catalog`.
        smart_notes_enabled: false,
        user_commands: false,
        dreamer_runnable: false,
        memory_enabled: last_bool("/memory/enabled", true),
        local_project_memory: false,
        caveman_text_compression: last_bool("/caveman_text_compression/enabled", false),
        language: user
            .and_then(|user| user.pointer("/language"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_ascii_lowercase),
        surface_default,
        surface_models,
        guidance_override: None,
        tool_descriptions,
        disabled_tools: Vec::new(),
    }
}

/// The user's replacement for the primary guidance section: the file at
/// `prompt_surface.guidance_override_path` (relative to the user's config
/// file), else `prompt_surface.guidance_override_text`. A file that cannot be
/// read, is empty, or does not hold exactly one `## Magic Context` heading
/// is ignored with a warning, and the built-in guidance applies.
fn guidance_override(user: &Value, user_path: &Path) -> Option<String> {
    let configured = user
        .pointer("/prompt_surface/guidance_override_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty());
    let Some(configured) = configured else {
        return user
            .pointer("/prompt_surface/guidance_override_text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
    };
    let path = guidance_override_path(configured, user_path);
    match guidance_file(&path) {
        Ok(content) => Some(content),
        Err(why) => {
            tracing::info!(
                target: "mc_module::config",
                path = %path.display(),
                reason = %why,
                "ck-mc: prompt_surface.guidance_override_path could not be used; using built-in guidance"
            );
            None
        }
    }
}

/// Where `prompt_surface.guidance_override_path` points: an absolute path as
/// written, a relative one beside the user's settings file.
fn guidance_override_path(configured: &str, user_path: &Path) -> PathBuf {
    let path = Path::new(configured);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        user_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    }
}

/// A guidance override file's text, or why it can't replace the built-in
/// guidance: it can't be read, is not a file, is empty, or does not hold
/// exactly one `## Magic Context` heading.
fn guidance_file(path: &Path) -> Result<String, String> {
    const MARKER: &str = "## Magic Context";
    use std::io::Read;

    let read_error = |error| format!("could not be read ({error})");
    if !fs::metadata(path).map_err(read_error)?.is_file() {
        return Err("is not a file".to_owned());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // The path can be replaced between metadata and open. Do not wait for a
    // writer if the replacement is a FIFO, and validate the opened file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let mut file = options.open(path).map_err(read_error)?;
    if !file.metadata().map_err(read_error)?.is_file() {
        return Err("is not a file".to_owned());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    if content.trim().is_empty() {
        return Err("is empty".to_owned());
    }
    let markers = content
        .split('\n')
        .filter(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            line.strip_prefix(MARKER)
                .is_some_and(|rest| rest.bytes().all(|byte| matches!(byte, b' ' | b'\t')))
        })
        .count();
    if markers != 1 {
        return Err(format!(
            "must contain exactly one {MARKER:?} heading, found {markers}"
        ));
    }
    Ok(content)
}

/// The execute threshold for one model, as a percentage of the usable window.
///
/// A token threshold, when one applies to the model, wins over every
/// percentage. A project may only raise either kind, and may not add a token
/// threshold where the user set none: a cloned repository must not make the
/// session summarize earlier, and so spend more.
/// The session's execute threshold, as a percentage of the usable window,
/// and which setting decided it, in the names the apps' session metadata
/// uses: `model_tokens`, `model_percentage`, `user_percentage`,
/// `project_percentage` or `default`.
fn execute_threshold(
    user: &Value,
    overlays: &[&Value],
    model_key: &str,
    usable: u64,
) -> (f64, &'static str) {
    // A value outside the schema's range is dropped, as the plugin's loader
    // drops an invalid leaf: the lookup then falls through to the map's
    // `default` or to the tier below, never to a clamped value.
    let valid_tokens = |value: &Value| {
        value
            .as_f64()
            .filter(|tokens| (MIN_THRESHOLD_TOKENS..=MAX_THRESHOLD_TOKENS).contains(tokens))
    };
    // A percentage is a whole number, as the schema declares; a fractional
    // one is dropped like an out-of-range one.
    let valid_percentage = |value: &Value| {
        integer(value)
            .map(|percentage| percentage as f64)
            .filter(|percentage| {
                (MIN_EXECUTE_THRESHOLD_PERCENTAGE..=MAX_EXECUTE_THRESHOLD_PERCENTAGE)
                    .contains(percentage)
            })
    };
    let valid_map = |value: Option<&Value>,
                     valid: &dyn Fn(&Value) -> Option<f64>|
     -> serde_json::Map<String, Value> {
        value
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, value)| valid(value).is_some())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    };
    let mut user_tokens = valid_map(user.get("execute_threshold_tokens"), &valid_tokens);
    if usable > 0 {
        if let Some(user_value) = model_value(&user_tokens, model_key).and_then(valid_tokens) {
            let mut chosen = user_value;
            for tier in overlays {
                let higher = valid_map(tier.get("execute_threshold_tokens"), &valid_tokens);
                let merged = raised_threshold_map(&user_tokens, &higher, model_key, chosen);
                let candidate = model_value(&merged, model_key)
                    .and_then(valid_tokens)
                    .unwrap_or(chosen);
                if candidate >= chosen {
                    user_tokens = merged;
                    chosen = candidate;
                }
            }
            let cap = usable as f64 * MAX_EXECUTE_THRESHOLD_PERCENTAGE / 100.0;
            return (
                (chosen.min(cap) / usable as f64 * 100.0).min(MAX_EXECUTE_THRESHOLD_PERCENTAGE),
                "model_tokens",
            );
        }
    }
    let mut user_percentages =
        valid_map(user.get("execute_threshold_percentage"), &valid_percentage);
    let model_matched = model_key_lookup_order(model_key)
        .iter()
        .any(|key| user_percentages.contains_key(key));
    let user_set = !user_percentages.is_empty()
        || user
            .get("execute_threshold_percentage")
            .and_then(valid_percentage)
            .is_some();
    let default = user
        .get("execute_threshold_percentage")
        .and_then(valid_percentage)
        .unwrap_or(DEFAULT_EXECUTE_THRESHOLD_PERCENTAGE);
    user_percentages
        .entry("default")
        .or_insert_with(|| Value::from(default));
    let user_value = model_value(&user_percentages, model_key)
        .and_then(valid_percentage)
        .unwrap_or(default);
    let mut chosen = user_value;
    for tier in overlays {
        let value = tier.get("execute_threshold_percentage");
        if let Some(scalar) = value.and_then(valid_percentage) {
            chosen = chosen.max(scalar);
        } else {
            let higher = valid_map(value, &valid_percentage);
            let merged = raised_threshold_map(&user_percentages, &higher, model_key, chosen);
            let candidate = model_value(&merged, model_key)
                .and_then(valid_percentage)
                .unwrap_or(chosen);
            if candidate >= chosen {
                user_percentages = merged;
                chosen = candidate;
            }
        }
    }
    let source = if chosen > user_value {
        "project_percentage"
    } else if model_matched {
        "model_percentage"
    } else if user_set {
        "user_percentage"
    } else {
        "default"
    };
    (chosen.min(MAX_EXECUTE_THRESHOLD_PERCENTAGE), source)
}

/// Merge already-validated threshold maps. A project default only replaces
/// the user default; model overrides retain their own baselines.
fn raised_threshold_map(
    user: &serde_json::Map<String, Value>,
    project: &serde_json::Map<String, Value>,
    model_key: &str,
    lower_threshold: f64,
) -> serde_json::Map<String, Value> {
    let mut merged = user.clone();
    if let (Some(base), Some(value)) = (
        user.get("default").and_then(Value::as_f64),
        project.get("default").and_then(Value::as_f64),
    ) {
        if value > base {
            merged.insert("default".into(), Value::from(value));
        }
    }
    // This map is resolved for one model. Compare each spelling of that
    // model against the effective floor, not against the same literal key.
    // Keep an explicit match even when it equals the default: a less
    // specific lower-tier model entry may still win over that default.
    for key in model_key_lookup_order(model_key) {
        if let Some(value) = project.get(&key).and_then(Value::as_f64) {
            if value > lower_threshold {
                merged.insert(key, Value::from(value));
            }
        }
    }
    merged
}

/// A per-model setting's value for `model_key`, falling back to `default`.
fn model_value<'a>(map: &'a serde_json::Map<String, Value>, model_key: &str) -> Option<&'a Value> {
    model_key_lookup_order(model_key)
        .iter()
        .find_map(|key| map.get(key))
        .or_else(|| map.get("default"))
}

fn reasoning_value<'a>(
    map: &'a serde_json::Map<String, Value>,
    model_key: &str,
) -> Option<&'a Value> {
    let keys = model_key_lookup_order(model_key);
    keys.iter()
        .find_map(|key| map.get(key))
        .or_else(|| {
            let mut providers = Vec::new();
            for key in &keys {
                if let Some((provider, _)) = key.split_once('/') {
                    if !providers.contains(&provider) {
                        providers.push(provider);
                    }
                }
            }
            providers
                .into_iter()
                .find_map(|provider| map.get(&format!("{provider}/*")))
        })
        .or_else(|| map.get("default"))
}

/// JSON has one number type: an integral floating-point spelling is still
/// an integer, while fractional and negative values are not token counts.
pub(crate) fn integer(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| {
                number.is_finite()
                    && *number >= 0.0
                    && number.fract() == 0.0
                    && *number < u64::MAX as f64
            })
            .map(|number| number as u64)
    })
}

/// Per-model keys, from most to least specific. At each model length, try the
/// shared provider name, the given name, then the native alias. A paid route
/// tries its given name before the shared family name. Drop one dash-separated
/// part at a time, so `claude-opus-5-5` also matches `claude-opus-5`.
pub(crate) fn model_key_lookup_order(model_key: &str) -> Vec<String> {
    let slash = model_key.find('/');
    let provider = slash.map_or("", |at| &model_key[..at]);
    let family = crate::model_family::provider_family(provider);
    let canonical = match family {
        "openai-codex" => "openai",
        "google-antigravity" => "google",
        "opencode-zen" => "opencode",
        other => other,
    };
    let native = match canonical {
        "openai" => "openai-codex",
        "google" => "google-antigravity",
        "opencode" => "opencode-zen",
        other => other,
    };
    let mut providers: Vec<&str> = Vec::new();
    let mut candidates = [canonical, provider, native];
    if family != provider {
        candidates.swap(0, 1);
    }
    for candidate in candidates {
        if !candidate.is_empty() && !providers.contains(&candidate) {
            providers.push(candidate);
        }
    }
    let mut model = slash.map_or(model_key, |at| &model_key[at + 1..]);
    let mut keys = Vec::new();
    while !model.is_empty() {
        for provider in &providers {
            keys.push(format!("{provider}/{model}"));
        }
        keys.push(model.to_owned());
        match model.rfind('-') {
            Some(dash) if dash > 0 => model = &model[..dash],
            _ => break,
        }
    }
    keys
}

/// The number at `pointer` when it is within the schema's range. A value
/// outside it is dropped, as the plugin's loader drops an invalid leaf, so
/// the tier below or the default applies.
fn in_range(value: &Value, pointer: &str, min: f64, max: f64) -> Option<f64> {
    value
        .pointer(pointer)
        .and_then(Value::as_f64)
        .filter(|number| (min..=max).contains(number))
}

/// The whole number at `pointer` when it is within the schema's range. A
/// fractional value is dropped like an out-of-range one, so the tier below
/// or the default applies.
fn whole_in_range(value: &Value, pointer: &str, min: u64, max: u64) -> Option<u64> {
    value
        .pointer(pointer)
        .and_then(integer)
        .filter(|number| (min..=max).contains(number))
}

/// `{env:NAME}` and `{file:path}` in every string of the user file. A relative
/// file path is read from the user file's folder, `~/` from the home folder;
/// a missing variable or file becomes empty text, as in the plugin.
/// `{vault:…}` stays as written: [`user_secret`] turns it into a key the
/// vault reader holds, so the key's text never enters the parsed file.
fn expand_user(value: Value, user_path: &Path) -> Value {
    expand_user_with(value, user_path, home_dir().as_deref(), &|name| {
        std::env::var(name).ok()
    })
}

/// The secret settings a `{vault:…}` reference may stand for.
const SECRET_SETTINGS: [&str; 2] = ["/embedding/api_key", "/rerank/api_key"];

/// A project can change whether a remote provider uses the user's key, but
/// only the user can select a provider that sends it.
fn register_vault_keys(user: Option<&UserTier>, vault: &Vault) {
    let empty = Value::Null;
    let user = user.map_or(&empty, UserTier::value);
    let [embedding, rerank] = SECRET_SETTINGS;
    let id = |pointer| {
        user.pointer(pointer)
            .and_then(Value::as_str)
            .and_then(vault_reference)
    };
    vault.replace_keys([
        embedding::remote_selected(&user["embedding"])
            .then(|| id(embedding))
            .flatten(),
        rerank::remote_selected(&user["rerank"])
            .then(|| id(rerank))
            .flatten(),
    ]);
}

/// The credential id in a `{vault:<credential id>}` reference, when the
/// reference is the whole value (surrounding whitespace aside).
pub(crate) fn vault_reference(text: &str) -> Option<&str> {
    let id = text
        .trim()
        .strip_prefix("{vault:")?
        .strip_suffix('}')?
        .trim();
    (!id.is_empty() && !id.contains(['{', '}'])).then_some(id)
}

/// A secret setting's value from the user file: the vault credential it
/// names, or its text (`{env:}` and `{file:}` already expanded).
pub(crate) fn user_secret(text: &str, vault: &Vault) -> ApiKey {
    match vault_reference(text) {
        Some(id) => ApiKey::Vault(vault.key(id)),
        None => ApiKey::Text(Secret::new(text.to_owned())),
    }
}

/// A secret setting's value from a project file: the text as written, never
/// read from the vault (see the trust rules at the top of this module). A
/// `{vault:…}` reference there is reported once for each credential id.
pub(crate) fn project_secret(text: &str) -> ApiKey {
    if let Some(id) = vault_reference(text) {
        static REPORTED: std::sync::Mutex<BTreeSet<String>> =
            std::sync::Mutex::new(BTreeSet::new());
        if REPORTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned())
        {
            tracing::warn!(
                target: "mc_module::config",
                credential_id = %id,
                "ck-mc: a project's magic-context.jsonc names a vault credential; only the user's file may, so ck-mc does not read it and sends the setting as written"
            );
        }
    }
    ApiKey::Text(Secret::new(text.to_owned()))
}

fn expand_user_with(
    mut value: Value,
    user_path: &Path,
    home: Option<&Path>,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> Value {
    // The file reader already reports unknown task names. Drop the values
    // before interpolation so an ignored setting never reads a secret.
    nightly_tasks::remove_unknown(&mut value, |_| {});
    expand_user_value(value, user_path, home, env_value)
}

fn expand_user_value(
    mut value: Value,
    user_path: &Path,
    home: Option<&Path>,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> Value {
    match &mut value {
        Value::String(text) if text.contains('{') => {
            let env = regex::Regex::new(r"\{env:([^}]*)\}").expect("env pattern");
            let file = regex::Regex::new(r"\{file:([^}]*)\}").expect("file pattern");
            let expanded = env.replace_all(text, |caps: &regex::Captures<'_>| {
                env_value(caps[1].trim()).unwrap_or_default()
            });
            let expanded = file.replace_all(&expanded, |caps: &regex::Captures<'_>| {
                let name = caps[1].trim();
                let path = match name.strip_prefix("~/") {
                    Some(rest) => home.unwrap_or(Path::new("")).join(rest),
                    None => user_path.parent().unwrap_or(Path::new(".")).join(name),
                };
                fs::read_to_string(path)
                    .map(|content| content.trim().to_owned())
                    .unwrap_or_default()
            });
            *text = expanded.into_owned();
        }
        Value::Object(map) => {
            for entry in map.values_mut() {
                *entry = expand_user_value(entry.take(), user_path, home, env_value);
            }
        }
        Value::Array(list) => {
            for entry in list {
                *entry = expand_user_value(entry.take(), user_path, home, env_value);
            }
        }
        _ => {}
    }
    value
}

/// Choose once per loader so a running module never changes which file it
/// declares or falls back to when Setup adds or removes its separate file.
/// A symlink is supported for a separate dotfiles target, not as an alias of the plugin's file.
fn detect_user_file(folder: &Path) -> PathBuf {
    let own = folder.join(MODULE_USER_FILE);
    if own.is_file() {
        return own;
    }
    detect_config_file(folder)
}

/// `magic-context.jsonc`, or `magic-context.json` when only that exists.
fn detect_config_file(folder: &Path) -> PathBuf {
    let jsonc = folder.join("magic-context.jsonc");
    if jsonc.exists() {
        return jsonc;
    }
    let json = folder.join("magic-context.json");
    if json.exists() {
        return json;
    }
    jsonc
}

/// The home folder the way Node's `os.homedir()` finds it, which is what the
/// plugin uses.
pub(crate) fn home_dir() -> Option<PathBuf> {
    let non_empty = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    if let Some(profile) = non_empty("USERPROFILE") {
        return Some(profile);
    }
    non_empty("HOME").or_else(|| std::env::home_dir().filter(|home| !home.as_os_str().is_empty()))
}

/// Values for tests: the user and project tiers as JSON.
#[cfg(any(test, feature = "test-support"))]
pub fn resolve_for_test(user: Value, project: Value, model_key: &str, usable: u64) -> Settings {
    resolve_tiers(
        Some(&user),
        Some(&project),
        model_key,
        usable,
        &Vault::none(),
    )
}

#[cfg(any(test, feature = "test-support"))]
pub mod convert_tests;
#[cfg(test)]
mod plugin_project_settings_tests;
#[cfg(test)]
mod project_vectors_tests;
#[cfg(test)]
mod review_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;
