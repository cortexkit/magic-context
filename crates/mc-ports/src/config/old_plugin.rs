//! Read authored 0.49 settings for Setup and Routing, without opening files,
//! resolving credentials or applying settings to a running module.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};

mod app_files;
mod settings;
pub use app_files::report_for_app_files;

const SUMMARY: &str = "magic-context.summary";
const DREAM: &str = "magic-context.dream";

// Every 0.49 task except maintain-docs has a nonempty default schedule.
const TASKS: &[&str] = &[
    "classify-memories",
    "compress-cues",
    "curate",
    "evaluate-smart-notes",
    "maintain-docs",
    "map-memories",
    "promote-primers",
    "refresh-primers",
    "retrospective",
    "review-user-memories",
    "verify",
    "verify-broad",
];

pub struct Project<'a> {
    pub folder: &'a str,
    pub project_id: Option<&'a str>,
    pub settings: &'a Value,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub choices: Choices,
    pub nightly: Vec<Nightly>,
    pub manages: Manages,
    pub summaries: bool,
    pub lost: Vec<Loss>,
    pub keys: Vec<Key>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<Plugin>,
    /// The person's settings in the module's own form, for its own file.
    pub settings: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left: Vec<Left>,
}

impl Report {
    pub fn leave_unreadable_project(&mut self, project_id: &str) {
        // No settings can be carried over from a project file that couldn't be read.
        let entry = Left {
            setting: "project".into(),
            reason: Reason::NoCounterpart,
            project_id: valid_project_id(project_id).then(|| project_id.to_owned()),
            value: None,
        };
        if !self.choices.left.contains(&entry) {
            self.choices.left.push(entry);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum App {
    Opencode2,
    Pi,
}

impl App {
    const ALL: [Self; 2] = [Self::Opencode2, Self::Pi];

    fn harness(self) -> &'static str {
        match self {
            Self::Opencode2 => "opencode",
            Self::Pi => "pi",
        }
    }

    fn effort(self) -> &'static str {
        match self {
            Self::Opencode2 => "variant",
            Self::Pi => "thinking_level",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Manages {
    Context,
    Head,
    Nothing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Loss {
    SmartNoteConditions,
    LocalEmbedding,
    HomeProject,
    ModelLimits,
    OwnTuning,
    PiTodoTool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Embedding,
    Rerank,
}

#[derive(Debug, Serialize)]
pub struct Plugin {
    #[serde(flatten)]
    pub prompt: PluginPrompt,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_subagent_extensions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectPlugin>,
}

#[derive(Debug, Serialize)]
pub struct ProjectPlugin {
    pub project_id: String,
    pub set_by: SetBy,
    #[serde(flatten)]
    pub prompt: PluginPrompt,
}

#[derive(Debug, Serialize)]
pub struct PluginPrompt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_signatures: Option<Vec<String>>,
}

impl PluginPrompt {
    fn authored(file: &Value, safety: &SafeText<'_>) -> Self {
        Self {
            guidance: file["system_prompt_injection"]["enabled"].as_bool(),
            skip_signatures: safe_list(&file["system_prompt_injection"]["skip_signatures"], safety),
        }
    }

    fn is_empty(&self) -> bool {
        self.guidance.is_none() && self.skip_signatures.is_none()
    }
}

fn safe_list(value: &Value, safety: &SafeText<'_>) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|value| {
            let value = value.as_str()?;
            (!safety.credential(value)
                && !value.contains("{env:")
                && !value.contains("{file:")
                && !value.contains("{vault:"))
            .then(|| value.to_owned())
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct Nightly {
    pub app: App,
    pub on: bool,
    pub model: NightlyModel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NightlyModel {
    ChatModel,
    FallbacksOnly,
    Named,
}

#[derive(Debug, Serialize)]
pub struct Choices {
    pub version: u8,
    pub apps: Vec<AppChoices>,
    pub projects: Vec<ProjectChoices>,
    pub left: Vec<Left>,
}

#[derive(Debug, Serialize)]
pub struct AppChoices {
    pub app: App,
    pub choices: Vec<Choice>,
}

#[derive(Debug, Serialize)]
pub struct ProjectChoices {
    pub project_id: String,
    pub app: App,
    pub set_by: SetBy,
    pub choices: Vec<Choice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetBy {
    Person,
    ProjectFile,
}

#[derive(Debug, Serialize)]
pub struct Choice {
    pub consumer: String,
    pub order: Vec<Attempt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Attempt {
    Named {
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    Chat {
        chat_model: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Left {
    pub setting: String,
    pub reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NotAModel,
    OtherApp,
    NoCounterpart,
    FoldersDisagree,
}

/// A move must not present recovered settings as choices the person authored.
pub fn parse_document(text: &str) -> Option<Value> {
    let parsed = super::jsonc::parse(text);
    parsed.issue.is_none().then(|| {
        if parsed.value.is_object() {
            parsed.value
        } else {
            json!({})
        }
    })
}

/// Report what was authored, not the plugin's schema-populated defaults.
/// Project identifiers come from the caller, not from project directory paths.
/// Several folders may share an ID; only settings those folders agree on
/// are carried over, and settings that only one folder sets are not disputed.
pub fn report(user: &Value, projects: &[Project<'_>]) -> Report {
    report_for_apps(user, projects, &App::ALL)
}

/// Limit the app-specific choices to the apps being moved. Prompt settings
/// are shared across apps, so project prompts are not duplicated by app.
pub fn report_for_apps(user: &Value, projects: &[Project<'_>], requested: &[App]) -> Report {
    report_with_safety(user, projects, requested, &SafeText::new([user], projects))
}

fn report_with_safety(
    user: &Value,
    projects: &[Project<'_>],
    requested: &[App],
    safety: &SafeText<'_>,
) -> Report {
    let selected = App::ALL.into_iter().filter(|app| requested.contains(app));
    let (mut settings, settings_left) = settings::document(user, safety);
    let manages = match super::personal_mode_in_file(user) {
        (false, _) => Manages::Nothing,
        (true, false) => Manages::Head,
        (true, true) => Manages::Context,
    };
    settings::set_own_chats(&mut settings, manages);
    let profiles = user
        .get("profiles")
        .filter(|profiles| valid_profiles(profiles));
    let base = with_profile(user, profiles, profile_name(user));
    // The plugin ran nightly work only for a file with a `dreamer` member;
    // this module runs it by default for Fonsos, and in the person's own chats
    // only when the file says so. So write down that it was on. Its absence
    // must stay visible, or a move would start work that nobody asked for.
    if nightly_on(&base) {
        settings["dreamer"]["enabled"] = json!(true);
    }
    let mut left = Vec::new();
    let mut apps = Vec::new();
    let mut nightly = Vec::new();
    let mut defaults = Vec::new();
    for app in selected.clone() {
        let orders = orders(&base, app, safety, &mut left);
        nightly.push(Nightly {
            app,
            on: nightly_on(&base),
            model: orders.nightly_model,
        });
        apps.push(AppChoices {
            app,
            choices: orders.choices(),
        });
        defaults.push(orders);
    }
    report_other_apps(&base, &mut left);
    let mut by_project = Vec::new();
    let mut by_prompt = BTreeMap::<&str, PromptAgreement>::new();
    let mut plugin = Plugin {
        prompt: PluginPrompt::authored(user, safety),
        pi_subagent_extensions: requested
            .contains(&App::Pi)
            .then(|| safe_list(&user["pi"]["subagent_extensions"], safety))
            .flatten()
            .and_then(|list| {
                list.iter()
                    .map(|entry| {
                        let trimmed = entry.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    })
                    .collect()
            }),
        projects: Vec::new(),
    };
    let mut projects: Vec<_> = projects.iter().collect();
    projects.sort_by_key(|project| (project.folder, project.project_id));
    for project in projects {
        let Some(id) = project.project_id.filter(|id| valid_project_id(id)) else {
            // Do not echo the filesystem path from a project without an ID.
            left.push(Left {
                setting: "project".into(),
                reason: Reason::NoCounterpart,
                project_id: None,
                value: None,
            });
            continue;
        };
        let prompt = PluginPrompt::authored(project.settings, safety);
        if !prompt.is_empty() {
            let combined = by_prompt.entry(id).or_default();
            if let Some(value) = prompt.guidance {
                combined.guidance.record(value);
            }
            if let Some(value) = prompt.skip_signatures {
                combined.skip_signatures.record(value);
            }
        }
        let project_profile =
            profile(profiles, profile_name(project.settings)).unwrap_or(&Value::Null);
        let trusted = with_profile(
            user,
            profiles,
            profile_name(project.settings).or_else(|| profile_name(user)),
        );
        for (app, default) in selected.clone().zip(&defaults) {
            let repo = project_models(project.settings, app);
            let mut effective = trusted.clone();
            merge(&mut effective, &repo);
            let resolved = orders(&effective, app, safety, &mut left);
            let sources = Sources {
                repo: &repo,
                effective: &effective,
                profile: project_profile,
            };
            by_project.extend(project_choices(id, app, default, &resolved, &sources));
        }
    }
    let by_project = agreed_choices(by_project, &mut left);
    plugin.projects = by_prompt
        .into_iter()
        .filter_map(|(id, agreed)| {
            let prompt = PluginPrompt {
                guidance: agreed.guidance.finish(
                    id,
                    "system_prompt_injection.enabled".into(),
                    &mut left,
                ),
                skip_signatures: agreed.skip_signatures.finish(
                    id,
                    "system_prompt_injection.skip_signatures".into(),
                    &mut left,
                ),
            };
            (!prompt.is_empty()).then(|| ProjectPlugin {
                project_id: id.into(),
                set_by: SetBy::ProjectFile,
                prompt,
            })
        })
        .collect();
    left.sort_by_key(|notice| {
        let mut path = notice.setting.split('.');
        let agent = match path.next() {
            Some("historian") => 0,
            Some("dreamer") => 1,
            _ => 2,
        };
        let harness = match path.next() {
            Some("opencode") => 0,
            Some("pi") => 1,
            _ => 2,
        };
        (
            agent,
            harness,
            notice.setting.clone(),
            notice.project_id.clone(),
            notice.reason,
            notice.value.clone(),
        )
    });
    Report {
        choices: Choices {
            version: 1,
            apps,
            projects: by_project,
            left,
        },
        nightly,
        manages,
        summaries: user["historian"]["disable"] != true,
        lost: losses(user, requested),
        keys: keys(user),
        plugin: (!plugin.prompt.is_empty()
            || plugin.pi_subagent_extensions.is_some()
            || !plugin.projects.is_empty())
        .then_some(plugin),
        settings,
        left: settings_left,
    }
}

fn valid_project_id(id: &str) -> bool {
    id.strip_prefix("pj-").is_some_and(|suffix| {
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn profile_name(file: &Value) -> Option<&str> {
    text(&file["profile"])
}

fn with_profile(user: &Value, profiles: Option<&Value>, selected: Option<&str>) -> Value {
    let mut merged = user.clone();
    if let Some(profile) = profile(profiles, selected) {
        merge(&mut merged, profile);
    }
    merged
}

fn profile<'a>(profiles: Option<&'a Value>, selected: Option<&str>) -> Option<&'a Value> {
    let name = selected?;
    profiles?
        .as_object()?
        .iter()
        .find_map(|(written, profile)| (written.trim() == name).then_some(profile))
}

fn merge(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn valid_profiles(profiles: &Value) -> bool {
    profiles.as_object().is_some_and(|profiles| {
        profiles.iter().all(|(name, profile)| {
            !name.trim().is_empty()
                && profile.as_object().is_some_and(|profile| {
                    profile.iter().all(|(agent, blocks)| {
                        matches!(agent.as_str(), "historian" | "dreamer")
                            && blocks.as_object().is_some_and(|blocks| {
                                blocks.iter().all(|(harness, block)| {
                                    let effort = match (agent.as_str(), harness.as_str()) {
                                        (_, "opencode") | ("historian", "broca") => "variant",
                                        (_, "pi" | "omp") => "thinking_level",
                                        _ => return false,
                                    };
                                    block.as_object().is_some_and(|block| {
                                        block.iter().all(|(key, value)| {
                                            (key == effort
                                                || matches!(
                                                    key.as_str(),
                                                    "model" | "fallback_models"
                                                ))
                                                && model_field(key, value, harness, effort, false)
                                        })
                                    })
                                })
                            })
                    })
                })
        })
    })
}

fn model_field(key: &str, value: &Value, harness: &str, effort: &str, singleton: bool) -> bool {
    fn qualifier(value: &Value, harness: &str) -> bool {
        if harness == "opencode" || harness == "broca" {
            return value.is_string();
        }
        matches!(
            value.as_str(),
            Some("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
        ) || (harness == "omp" && matches!(value.as_str(), Some("auto" | "inherit")))
    }
    let entry = |value: &Value| {
        value.is_string()
            || value.as_object().is_some_and(|object| {
                value["model"].is_string()
                    && object.iter().all(|(key, item)| {
                        key == "model" || (key == effort && qualifier(item, harness))
                    })
            })
    };
    match key {
        "model" => entry(value),
        "fallback_models" => value
            .as_array()
            .map_or_else(|| singleton && entry(value), |v| v.iter().all(entry)),
        key if key == effort => qualifier(value, harness),
        _ => false,
    }
}

/// Project files may change nightly models but never summary models. An
/// invalid project value must not erase the user's valid choice.
fn project_models(project: &Value, app: App) -> Value {
    let source = &project["dreamer"][app.harness()];
    let strip_prompt_fields = |entry: &mut Value| {
        if let Some(entry) = entry.as_object_mut() {
            for key in ["prompt", "permission", "tools"] {
                entry.remove(key);
            }
        }
    };
    let fields = |block: &Value| {
        block
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                if !matches!(key.as_str(), "model" | "fallback_models") && key != app.effort() {
                    return None;
                }
                let mut value = value.clone();
                if key == "model" {
                    strip_prompt_fields(&mut value);
                }
                if key == "fallback_models" {
                    if let Some(entries) = value.as_array_mut() {
                        entries.iter_mut().for_each(strip_prompt_fields);
                    }
                }
                model_field(key, &value, app.harness(), app.effort(), true)
                    .then(|| (key.clone(), value))
            })
            .collect::<serde_json::Map<_, _>>()
    };
    let mut block = fields(source);
    let tasks: serde_json::Map<_, _> = task_names()
        .filter_map(|task| {
            let trial = fields(&source["tasks"][task]);
            (!trial.is_empty()).then(|| (task.into(), Value::Object(trial)))
        })
        .collect();
    if !tasks.is_empty() {
        block.insert("tasks".into(), Value::Object(tasks));
    }
    if block.is_empty() {
        json!({})
    } else {
        json!({"dreamer": { (app.harness()): block }})
    }
}

fn task_names() -> impl Iterator<Item = &'static str> {
    TASKS.iter().copied().chain(["keeper", "reflect-events"])
}

fn task_consumer(task: &str) -> Option<String> {
    match task {
        "promote-primers" | "evaluate-smart-notes" | "verify-broad" | "map-memories" => None,
        "retrospective" => Some(format!("{DREAM}.reflect-events")),
        "verify" => Some(format!("{DREAM}.keeper")),
        _ => Some(format!("{DREAM}.{task}")),
    }
}

fn setting_path(agent: &str, app: App, task: Option<&str>) -> String {
    let harness = app.harness();
    task.map_or_else(
        || format!("{agent}.{harness}"),
        |task| format!("{agent}.{harness}.tasks.{task}"),
    )
}

fn notice(left: &mut Vec<Left>, setting: String, reason: Reason, value: Option<String>) {
    let entry = Left {
        setting,
        reason,
        project_id: None,
        value,
    };
    if !left.contains(&entry) {
        left.push(entry);
    }
}

fn report_other_apps(base: &Value, left: &mut Vec<Left>) {
    for agent in ["historian", "dreamer"] {
        if base[agent].get("omp").is_some() {
            notice(left, format!("{agent}.omp"), Reason::OtherApp, None);
        }
    }
}

#[derive(Default)]
struct Chain {
    order: Vec<Attempt>,
    primary: bool,
}

impl Chain {
    fn nightly_model(&self) -> NightlyModel {
        if self.primary {
            NightlyModel::Named
        } else if !self.order.is_empty() {
            NightlyModel::FallbacksOnly
        } else {
            NightlyModel::ChatModel
        }
    }
}

fn raw_entry(value: &Value, app: App) -> Option<(&str, Option<&str>)> {
    let model = text(value).or_else(|| text(&value["model"]))?;
    Some((model, text(&value[app.effort()])))
}

fn model_attempt(
    model: &str,
    effort: Option<&str>,
    safety: &SafeText<'_>,
    left: &mut Vec<Left>,
    source: impl FnOnce() -> String,
) -> Option<Attempt> {
    if safety.allows(model)
        && !model.contains("://")
        && model.split_once('/').is_some_and(|(provider, id)| {
            !provider.is_empty() && !id.is_empty() && !model.chars().any(char::is_whitespace)
        })
    {
        return Some(Attempt::Named {
            model: model.into(),
            effort: effort
                .filter(|value| safety.allows(value))
                .map(str::to_owned),
        });
    }
    // Echo a misspelled bare model ID, not arbitrary text or a substitution.
    let value = (safety.allows(model)
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    .then(|| model.to_owned());
    notice(left, source(), Reason::NotAModel, value);
    None
}

fn chain(
    block: &Value,
    task: Option<(&str, &Value)>,
    app: App,
    summary: bool,
    safety: &SafeText<'_>,
    left: &mut Vec<Left>,
) -> Chain {
    let agent = if summary { "historian" } else { "dreamer" };
    let task_value = task.map_or(&Value::Null, |(_, value)| value);
    let path = |key| {
        let source = task
            .filter(|(_, value)| value.get(key).is_some())
            .map(|(name, _)| name);
        format!("{}.{key}", setting_path(agent, app, source))
    };
    let key = app.effort();
    let default_effort = || raw_entry(&block["model"], app).and_then(|(_, level)| level);
    let level = task_value
        .get(key)
        .or_else(|| block.get(key))
        .map_or_else(default_effort, text);
    let primary = task_value
        .get("model")
        .or_else(|| block.get("model"))
        .and_then(|entry| raw_entry(entry, app));
    let mut order = Vec::new();
    let named = primary.and_then(|(model, effort)| {
        model_attempt(model, effort.or(level), safety, left, || path("model"))
    });
    let has_primary = named.is_some();
    order.extend(named);
    if let Some(fallbacks) = task_value
        .get("fallback_models")
        .or_else(|| block.get("fallback_models"))
    {
        let entries = fallbacks
            .as_array()
            .map_or_else(|| std::slice::from_ref(fallbacks), Vec::as_slice);
        for entry in entries {
            if let Some((model, effort)) = raw_entry(entry, app) {
                if let Some(attempt) =
                    model_attempt(model, effort, safety, left, || path("fallback_models"))
                {
                    if !order.contains(&attempt) {
                        order.push(attempt);
                    }
                }
            }
        }
    }
    if summary && primary.is_none() && !order.is_empty() {
        if app == App::Opencode2 {
            order.insert(0, Attempt::Chat { chat_model: true });
        } else {
            // Pi never starts the historian without a primary. Its unused
            // fallbacks must not start receiving requests after migration.
            order.clear();
            notice(left, path("fallback_models"), Reason::NoCounterpart, None);
        }
    }
    Chain {
        order,
        primary: has_primary,
    }
}

struct Orders {
    summary: Vec<Attempt>,
    dream: Vec<Attempt>,
    tasks: BTreeMap<String, (&'static str, Vec<Attempt>)>,
    nightly_model: NightlyModel,
}

impl Orders {
    fn choices(&self) -> Vec<Choice> {
        [(SUMMARY, &self.summary), (DREAM, &self.dream)]
            .into_iter()
            .filter(|(_, order)| !order.is_empty())
            .chain(
                self.tasks
                    .iter()
                    .filter(|(_, (_, order))| !order.is_empty() || !self.dream.is_empty())
                    .map(|(consumer, (_, order))| (consumer.as_str(), order)),
            )
            .map(|(consumer, order)| Choice {
                consumer: consumer.into(),
                order: order.clone(),
            })
            .collect()
    }
}

fn orders(file: &Value, app: App, safety: &SafeText<'_>, left: &mut Vec<Left>) -> Orders {
    let harness = app.harness();
    let summary = chain(&file["historian"][harness], None, app, true, safety, left);
    let block = &file["dreamer"][harness];
    let dream = chain(block, None, app, false, safety, left);
    let mut nightly_model = dream.nightly_model();
    let mut tasks = BTreeMap::new();
    for task in task_names() {
        let Some(override_) = block["tasks"].get(task).filter(|v| v.is_object()) else {
            continue;
        };
        let source = setting_path("dreamer", app, Some(task));
        if override_.get("timeout_minutes").is_some() {
            notice(
                left,
                format!("{source}.timeout_minutes"),
                Reason::NoCounterpart,
                None,
            );
        }
        if !has_model_fields(override_, app) {
            continue;
        }
        let Some(consumer) = task_consumer(task) else {
            nightly_model = nightly_model.max(
                chain(
                    block,
                    Some((task, override_)),
                    app,
                    false,
                    safety,
                    &mut Vec::new(),
                )
                .nightly_model(),
            );
            notice(left, source, Reason::NoCounterpart, None);
            continue;
        };
        if (task == "retrospective" && has_model_fields(&block["tasks"]["reflect-events"], app))
            || (task == "verify" && has_model_fields(&block["tasks"]["keeper"], app))
        {
            continue;
        }
        let chain = chain(block, Some((task, override_)), app, false, safety, left);
        nightly_model = nightly_model.max(chain.nightly_model());
        // Keep explicit empties here: a project with no default can still
        // clear a model list that the person set for just this task.
        tasks.insert(consumer, (task, chain.order));
    }
    Orders {
        summary: summary.order,
        dream: dream.order,
        tasks,
        nightly_model,
    }
}

fn has_model_fields(block: &Value, app: App) -> bool {
    ["model", "fallback_models", app.effort()]
        .iter()
        .any(|key| block.get(key).is_some())
}

struct Sources<'a> {
    repo: &'a Value,
    profile: &'a Value,
    effective: &'a Value,
}

fn project_choices(
    id: &str,
    app: App,
    defaults: &Orders,
    resolved: &Orders,
    sources: &Sources<'_>,
) -> impl Iterator<Item = ProjectChoices> {
    let repo = &sources.repo["dreamer"][app.harness()];
    let effective = &sources.effective["dreamer"][app.harness()];
    let profile = &sources.profile["dreamer"][app.harness()];
    let mut person = Vec::new();
    let mut project = Vec::new();
    let mut push = |consumer: &str, order: &[Attempt], from_repo: bool| {
        let out = if from_repo { &mut project } else { &mut person };
        out.push(Choice {
            consumer: consumer.into(),
            order: order.to_vec(),
        });
    };
    if resolved.summary != defaults.summary
        || has_model_fields(&sources.profile["historian"][app.harness()], app)
    {
        push(SUMMARY, &resolved.summary, false);
    }
    let repo_default = uses_project_models(repo, effective, app, None);
    if resolved.dream != defaults.dream
        || repo_default
        || uses_project_models(profile, effective, app, None)
    {
        push(DREAM, &resolved.dream, repo_default);
    }

    let tasks: std::collections::BTreeSet<_> =
        defaults.tasks.keys().chain(resolved.tasks.keys()).collect();
    for consumer in tasks {
        // A project-wide default applies only if there is no app-level task
        // choice. A changed order for an existing task must replace it explicitly.
        let before = defaults
            .tasks
            .get(consumer)
            .filter(|(_, order)| !order.is_empty() || !defaults.dream.is_empty())
            .map_or(&resolved.dream, |(_, order)| order);
        let after = resolved.tasks.get(consumer);
        let order = after.map_or(&resolved.dream, |(_, order)| order);
        let task = after.map(|(task, _)| *task);
        let from_repo = task.is_some() && uses_project_models(repo, effective, app, task);
        let from_profile = task.is_some() && uses_project_models(profile, effective, app, task);
        if order != before || from_repo || from_profile {
            push(
                consumer,
                order,
                from_repo || (task.is_none() && repo_default),
            );
        }
    }

    let project_id = id.to_owned();
    [(SetBy::Person, person), (SetBy::ProjectFile, project)]
        .into_iter()
        .filter(|(_, choices)| !choices.is_empty())
        .map(move |(set_by, choices)| ProjectChoices {
            project_id: project_id.clone(),
            app,
            set_by,
            choices,
        })
}

#[derive(Default)]
enum Agreement<T> {
    #[default]
    Unset,
    Set(T),
    Disagrees,
}

impl<T: PartialEq> Agreement<T> {
    fn record(&mut self, value: T) {
        match self {
            Self::Unset => *self = Self::Set(value),
            Self::Set(prior) if *prior != value => *self = Self::Disagrees,
            _ => {}
        }
    }

    fn finish(self, project_id: &str, setting: String, left: &mut Vec<Left>) -> Option<T> {
        match self {
            Self::Unset => None,
            Self::Set(value) => Some(value),
            Self::Disagrees => {
                left.push(Left {
                    setting,
                    reason: Reason::FoldersDisagree,
                    project_id: Some(project_id.into()),
                    value: None,
                });
                None
            }
        }
    }
}

#[derive(Default)]
struct PromptAgreement {
    guidance: Agreement<bool>,
    skip_signatures: Agreement<Vec<String>>,
}

fn agreed_choices(input: Vec<ProjectChoices>, left: &mut Vec<Left>) -> Vec<ProjectChoices> {
    type ConsumerAgreement = Agreement<(SetBy, Vec<Attempt>)>;
    let mut by_consumer = BTreeMap::<(String, App, String), ConsumerAgreement>::new();
    for folder in input {
        for choice in folder.choices {
            by_consumer
                .entry((folder.project_id.clone(), folder.app, choice.consumer))
                .or_default()
                .record((folder.set_by, choice.order));
        }
    }
    let mut by_source = BTreeMap::<_, Vec<Choice>>::new();
    for ((id, app, consumer), agreement) in by_consumer {
        let setting = if consumer == SUMMARY {
            setting_path("historian", app, None)
        } else {
            setting_path(
                "dreamer",
                app,
                consumer.strip_prefix("magic-context.dream."),
            )
        };
        if let Some((set_by, order)) = agreement.finish(&id, setting, left) {
            by_source
                .entry((id, app, set_by))
                .or_default()
                .push(Choice { consumer, order });
        }
    }
    by_source
        .into_iter()
        .map(|((project_id, app, set_by), mut choices)| {
            choices.sort_by_key(|choice| match choice.consumer.as_str() {
                SUMMARY => 0,
                DREAM => 1,
                _ => 2,
            });
            ProjectChoices {
                project_id,
                app,
                set_by,
                choices,
            }
        })
        .collect()
}

fn uses_project_models(repo: &Value, effective: &Value, app: App, task: Option<&str>) -> bool {
    let repo_task = task.map_or(&Value::Null, |task| &repo["tasks"][task]);
    let task = task.map_or(&Value::Null, |task| &effective["tasks"][task]);
    for key in ["model", "fallback_models"] {
        // An explicitly empty fallback array is a contribution too: it
        // prevents attempts from inheriting the person's default list.
        let source = if task.get(key).is_some() {
            repo_task
        } else {
            repo
        };
        if source.get(key).is_some() {
            return true;
        }
    }
    let Some((_, own_effort)) = task
        .get("model")
        .or_else(|| effective.get("model"))
        .and_then(|entry| raw_entry(entry, app))
    else {
        return false;
    };
    if own_effort.is_some() {
        return false;
    }
    let key = app.effort();
    if task.get(key).is_some() {
        repo_task.get(key).is_some()
    } else {
        repo.get(key).is_some()
            || (effective.get(key).is_none()
                && raw_entry(&repo["model"], app).is_some_and(|(_, effort)| effort.is_some()))
    }
}

fn nightly_on(file: &Value) -> bool {
    let dream = &file["dreamer"];
    if file["enabled"] == false
        || !dream.is_object()
        || dream["disable"] == true
        || dream["enabled"] == false
    {
        return false;
    }
    let tasks = &dream["tasks"];
    TASKS.iter().any(|&task| {
        if task == "evaluate-smart-notes" && file["smart_notes"]["enabled"] == false {
            return false;
        }
        if let Some(schedule) = tasks[task]["schedule"].as_str() {
            return crate::cron::Cron::parse(schedule.trim()).is_some();
        }
        // The plugin fills in verify-broad alongside a written task map,
        // coupling its cadence to verify unless verify-broad was set explicitly.
        if task == "verify-broad" && tasks.is_object() && tasks.get(task).is_none() {
            return text(&tasks["verify"]["schedule"])
                .and_then(crate::cron::Cron::parse)
                .is_some();
        }
        task != "maintain-docs" && !tasks[task].is_object()
    })
}

fn losses(user: &Value, apps: &[App]) -> Vec<Loss> {
    let mut lost = Vec::new();
    let has = |pointers: &[&str]| pointers.iter().any(|path| user.pointer(path).is_some());
    if user["smart_notes"]["enabled"] != false
        && has(&[
            "/smart_notes/enabled",
            "/smart_notes/retina_handoff",
            "/dreamer/tasks/evaluate-smart-notes",
        ])
    {
        lost.push(Loss::SmartNoteConditions);
    }
    // The plugin searched by meaning with its own small model unless another
    // provider was named. So this is lost without a setting, too, except where
    // the person had switched the whole plugin off.
    let embedding = &user["embedding"];
    if user["enabled"] != false
        && (embedding["provider"].is_null()
            || embedding["provider"] == "local"
            || !embedding["fallback_provider"].is_null())
    {
        lost.push(Loss::LocalEmbedding);
    }
    if has(&["/allow_home_project"]) {
        lost.push(Loss::HomeProject);
    }
    if has(&["/cache_ttl", "/output_reserve"]) {
        lost.push(Loss::ModelLimits);
    }

    const TUNING: &[&str] = &[
        "temperature",
        "top_p",
        "prompt",
        "tools",
        "mode",
        "permission",
        "maxSteps",
    ];
    const TASK_TUNING: &[&str] = &[
        "timeout_minutes",
        "token_budget",
        "max_tokens",
        "promotion_threshold",
        "recency_days",
    ];
    let any = |value: &Value, keys: &[&str]| keys.iter().any(|key| value.get(key).is_some());
    let task_tuning =
        |block: &Value| task_names().any(|task| any(&block["tasks"][task], TASK_TUNING));
    let own_tuning = has(&[
        "/historian_timeout_ms",
        "/historian/maxTokens",
        "/historian/disallowed_tools",
        "/historian/expand_tools",
        "/memory/retrieval_count_promotion_threshold",
    ]) || any(&user["historian"], TUNING)
        || any(&user["dreamer"], TUNING)
        || task_tuning(&user["dreamer"])
        || ["opencode", "pi", "omp"]
            .iter()
            .any(|&app| task_tuning(&user["dreamer"][app]));
    if own_tuning {
        lost.push(Loss::OwnTuning);
    }
    if apps.contains(&App::Pi) && user["todowrite"]["enabled"] == true {
        lost.push(Loss::PiTodoTool);
    }
    lost
}

fn keys(user: &Value) -> Vec<Key> {
    let needs_key = |section: &str| {
        let value = &user[section]["api_key"];
        text(value).is_some_and(|key| super::vault_reference(key).is_none())
            || value.get("env").is_some()
            || value.get("file").is_some()
    };
    let mut keys = Vec::new();
    if needs_key("embedding") {
        keys.push(Key::Embedding);
    }
    if needs_key("rerank") || needs_key("rerank_backend") {
        keys.push(Key::Rerank);
    }
    keys
}

/// A report is an allow-list of model references and qualifiers, not a copy
/// of the resolved config. Do not copy expansion tokens or credentials even
/// if someone pasted them into a model or effort field by mistake.
struct SafeText<'a>(Vec<&'a str>);

impl<'a> SafeText<'a> {
    fn new(users: impl IntoIterator<Item = &'a Value>, projects: &[Project<'a>]) -> Self {
        Self(
            users
                .into_iter()
                .chain(projects.iter().map(|project| project.settings))
                .flat_map(|file| {
                    ["embedding", "rerank", "rerank_backend"]
                        .into_iter()
                        .filter_map(|section| text(&file[section]["api_key"]))
                })
                .collect(),
        )
    }

    fn allows(&self, value: &str) -> bool {
        !value
            .chars()
            .any(|c| c.is_control() || matches!(c, '{' | '}'))
            && !self.credential(value)
    }

    fn credential(&self, value: &str) -> bool {
        value.starts_with("Bearer ")
            || ["sk-", "ghp_", "github_pat_", "xoxb-"]
                .iter()
                .any(|prefix| value.starts_with(prefix))
            || self
                .0
                .iter()
                .any(|secret| value == *secret || (secret.len() >= 4 && value.contains(secret)))
    }
}

#[cfg(test)]
#[path = "old_plugin_tests.rs"]
mod tests;
