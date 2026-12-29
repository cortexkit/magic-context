//! The person's commands on memories, observations, the dreamer and notes:
//! their declarations, the subject each names, and the shared preview and run
//! flow. A command's subject is the level of what it changes: the person's
//! own (global) memories and observations are the computer's, workspace
//! memories a workspace's, project memories, notes and the dreamer a
//! project's, and agent memories an agent's.
//!
//! Every preview is a bounded read of `mc.db`. Its version is a hash of
//! the command, its arguments and the current state of the rows it targets
//! (their revisions, statuses and update times), so it moves only when one of
//! those rows changes. A run plans again, refuses `preview_stale` when the
//! version moved, and otherwise writes through the module's own writers in
//! one transaction that checks the targets again. Its answer is kept in
//! `sessions.db` for a day ([`crate::store::Store::owner_command`]), so a
//! retried request id after a restart replays the answer instead of acting
//! twice.

use std::sync::{Arc, Mutex};

use cortexkit_role_user_commands::{
    Arg, ArgKind, ChoiceOption, Fact, FactValue, Preview, SubjectKind, Table, TableRow,
};
use serde_json::{json, Map};
use sha2::{Digest, Sha256};

use super::delete_approval::{self, Approval, Check, Command as DeleteCommand, Targets};
use super::*;
use crate::context_db::ContextDb;
use crate::memory_writes::person::{DeleteTarget, OwnerRef, PersonError};
use crate::store::{OwnerAnswer, OwnerRequest};
use tokio::sync::watch;

/// What a command needs from the module.
pub(crate) struct Context<'a, C> {
    /// `None` without `mc.db`: nothing can be read or changed.
    pub db: Option<&'a Arc<ContextDb>>,
    /// Where answers are kept. Without it a run is refused as `unavailable`,
    /// because its answer could not be replayed.
    pub store: Option<&'a crate::store::Store>,
    pub dreamer: Option<&'a Arc<crate::dreamer::engine::Engine>>,
    /// The dreamer's settings; `None` while the person's `dreamer.disable`
    /// is set.
    pub dreamer_settings: Option<crate::dreamer::engine::Settings>,
    pub client: &'a Arc<C>,
    pub personal_chat: Option<&'a cortexkit_role_compaction::read::SessionRef>,
    /// For a project subject: whether the app reads know the project.
    pub project_known: bool,
    /// The move journal's gate: a note command refuses a session note of a
    /// session a move holds. `None` serves every note.
    pub gate: Option<&'a crate::agent_data::Gate>,
    pub leftovers: Option<super::leftovers::Access<'a, C>>,
}

/// Why a run did not act: an answer to give without storing it, or a
/// refusal.
pub(super) enum Refused {
    Reply(RunReply),
    Error(ErrorBody),
}

/// What a run does once its preview's version matched.
pub(super) type Act<'a> = Box<dyn FnOnce() -> Result<RunReply, Refused> + 'a>;

/// A preview, and the write a run of it makes while it is available.
pub(super) struct Plan<'a> {
    pub preview: Preview,
    pub act: Option<Act<'a>>,
    delete: Option<Deletion<'a>>,
}

impl<'a> Plan<'a> {
    pub(super) fn available(preview: Preview, act: Act<'a>) -> Self {
        Self {
            preview,
            act: Some(act),
            delete: None,
        }
    }

    pub(super) fn permanent(preview: Preview, delete: Deletion<'a>) -> Self {
        Self {
            preview,
            act: None,
            delete: Some(delete),
        }
    }

    pub(super) fn unavailable(version: String, reason: &str) -> Self {
        let mut preview = Preview::new(version, false);
        preview.reason = Some(reason.to_owned());
        Self {
            preview,
            act: None,
            delete: None,
        }
    }
}

pub(super) enum Deletion<'a> {
    Memories {
        db: &'a ContextDb,
        owner: OwnerRef,
        rows: Vec<DeleteTarget>,
    },
    Notes {
        db: &'a ContextDb,
        gate: Option<&'a crate::agent_data::Gate>,
        project: String,
        rows: Vec<super::notes::Note>,
    },
    Leftovers(super::leftovers::Target),
}

impl Deletion<'_> {
    fn targets(&self) -> Targets<'_> {
        match self {
            Self::Memories { owner, rows, .. } => Targets::Memories(owner, rows),
            Self::Notes { project, rows, .. } => Targets::Notes(project, rows),
            Self::Leftovers(target) => Targets::Leftovers(target),
        }
    }

    fn apply(&self, approval: Approval<'_>, request_id: &str) -> Result<RunReply, Refused> {
        match (self, approval) {
            (Self::Memories { db, owner, rows }, Approval::Memories(approval)) => {
                super::memories::apply_delete(db, owner, rows, approval, request_id)
            }
            (
                Self::Notes {
                    db,
                    gate,
                    project,
                    rows,
                },
                Approval::Notes(approval),
            ) => super::notes::delete(db, *gate, project, rows, approval, request_id),
            _ => Err(Refused::Reply(RunReply::new("preview_stale"))),
        }
    }
}

/// The memory levels, each with the subject kind that names it.
pub(super) const LEVELS: [(&str, SubjectKind); 4] = [
    ("global", SubjectKind::Computer),
    ("workspace", SubjectKind::Workspace),
    ("project", SubjectKind::Project),
    ("agent", SubjectKind::Agent),
];

/// The verbs every level's memories take.
const MEMORY_VERBS: [&str; 5] = ["edit", "archive", "restore", "delete", "undo"];

/// The choice value that keeps a memory's category in an edit.
pub(super) const KEEP: &str = "keep";
/// The importance that keeps a memory's importance in an edit.
pub(super) const KEEP_IMPORTANCE: i64 = -1;
/// The most ids one bulk command takes.
pub(super) const MAX_IDS: usize = 200;

/// A category of the bundled memory profile, in profile order.
pub(super) struct Category {
    pub id: String,
    pub tag: String,
    pub label: String,
    pub levels: Vec<String>,
}

/// A tag as a person reads it: `PROJECT_RULES` is "Project rules".
fn label_of(tag: &str) -> String {
    let words = tag.to_lowercase().replace('_', " ");
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The bundled profile's categories, in its order. ck-mc installs only this
/// profile, so it is every owner's profile; a describe answer names no
/// subject, so the choices can't follow one owner anyway.
pub(super) fn categories() -> &'static [Category] {
    static CATEGORIES: std::sync::OnceLock<Vec<Category>> = std::sync::OnceLock::new();
    CATEGORIES.get_or_init(|| {
        let profile = crate::memory_profile::bundled_swe().expect("the bundled profile loads");
        profile.body["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|category| {
                let id = category["id"].as_str()?;
                let tag = category["tag"].as_str()?;
                Some(Category {
                    id: id.to_owned(),
                    tag: tag.to_owned(),
                    label: label_of(tag),
                    levels: category["allowed_levels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                })
            })
            .collect()
    })
}

/// The category with this id, when memories of `level` may be filed under it.
pub(super) fn category_for(level: &str, id: &str) -> Option<&'static Category> {
    categories()
        .iter()
        .find(|category| category.id == id && category.levels.iter().any(|l| l == level))
}

fn category_options(level: &str) -> Vec<ChoiceOption> {
    categories()
        .iter()
        .filter(|category| category.levels.iter().any(|l| l == level))
        .map(|category| ChoiceOption::new(&category.id, &category.label))
        .collect()
}

/// The dreamer task kinds this build runs for a project, in the order it
/// registers them. A task of the person's own memories runs once for the
/// machine, not for one project; a task that runs once per workspace has no
/// schedule to start early; and a task of a workspace's shared memories is
/// scheduled for the workspace, not for the project. A project's run-now
/// offers none of them.
pub(super) fn task_kinds() -> Vec<&'static str> {
    crate::dreamer::tasks()
        .iter()
        .filter(|task| !task.global() && !task.once() && !task.workspace())
        .map(|task| task.kind())
        .filter(|kind| {
            crate::routing::DREAM_DEMANDS
                .iter()
                .any(|demand| demand.kind == *kind)
        })
        .collect()
}

fn ids_arg(label: &str) -> Arg {
    Arg::new("ids", ArgKind::Text, label)
}

fn command(
    id: String,
    title: String,
    summary: String,
    subject: SubjectKind,
    args: Vec<Arg>,
    effect: &str,
) -> Command {
    Command::new(
        id,
        title,
        summary,
        subject,
        args,
        vec![effect.into()],
        Some(wire::Run::new()),
    )
}

/// The owner commands' declarations, after the session commands.
pub(super) fn declarations() -> Vec<Command> {
    let mut commands = Vec::new();
    for (level, kind) in LEVELS {
        let id = |verb: &str| format!("{level}_memory_{verb}");
        let mut category = Arg::new("category", ArgKind::Choice, "Category");
        let mut options = vec![ChoiceOption::new(KEEP, "Keep current")];
        options.extend(category_options(level));
        category.options = Some(options);
        category.default = Some(KEEP.into());
        let mut content = Arg::new("content", ArgKind::Text, "New text (empty keeps it)");
        content.default = Some("".into());
        let mut importance = Arg::new(
            "importance",
            ArgKind::Number,
            "Importance 0-100 (-1 keeps it)",
        );
        importance.default = Some(KEEP_IMPORTANCE.into());
        for verb in MEMORY_VERBS {
            let (title, summary, args, effect) = match verb {
                "edit" => (
                    format!("Edit {level} memory"),
                    format!("Changes a {level} memory's text, category or importance. History keeps the old row, and undo restores it."),
                    vec![
                        Arg::new("id", ArgKind::Number, "Memory id"),
                        content.clone(),
                        category.clone(),
                        importance.clone(),
                    ],
                    "reversible",
                ),
                "archive" => (
                    format!("Archive {level} memories"),
                    format!("Archives {level} memories, so agents no longer see them. Restore brings them back."),
                    vec![ids_arg("Memory ids, comma-separated")],
                    "reversible",
                ),
                "restore" => (
                    format!("Restore {level} memories"),
                    format!("Brings archived {level} memories back, so agents see them again."),
                    vec![ids_arg("Memory ids, comma-separated")],
                    "reversible",
                ),
                "delete" => (
                    format!("Delete {level} memories"),
                    format!("Deletes {level} memories for good, with their history, embeddings and search entries. There is no undo."),
                    vec![ids_arg("Memory ids, comma-separated")],
                    "destroys",
                ),
                _ => (
                    format!("Undo a {level} memory change"),
                    format!("Restores a {level} memory as it was before one revision in its history."),
                    vec![
                        Arg::new("id", ArgKind::Number, "Memory id"),
                        Arg::new("revision", ArgKind::Number, "Revision to undo"),
                    ],
                    "reversible",
                ),
            };
            commands.push(command(id(verb), title, summary, kind, args, effect));
        }
        if level == "project" {
            commands.push(command(
                super::leftovers::ID.into(),
                "Delete a removed project's data".into(),
                "Deletes the selected data in this computer's removal review. There is no undo."
                    .into(),
                SubjectKind::Project,
                vec![
                    Arg::new("review_digest", ArgKind::Text, "Review digest"),
                    Arg::new(
                        "groups",
                        ArgKind::Text,
                        "Reviewed group IDs, comma-separated",
                    ),
                ],
                "destroys",
            ));
        }
    }
    let mut promote_category = Arg::new("category", ArgKind::Choice, "Category");
    promote_category.options = Some(category_options("global"));
    commands.push(command(
        "observation_promote".into(),
        "Save observation as memory".into(),
        "Saves an observation about you as a global memory in the category you pick. The review task skips it.".into(),
        SubjectKind::Computer,
        vec![Arg::new("id", ArgKind::Number, "Observation id"), promote_category],
        "reversible",
    ));
    commands.push(command(
        "observation_dismiss".into(),
        "Dismiss observations".into(),
        "Takes observations about you out of review without saving a memory. The review task never sees them.".into(),
        SubjectKind::Computer,
        vec![ids_arg("Observation ids, comma-separated")],
        "reversible",
    ));
    let mut task = Arg::new("task", ArgKind::Choice, "Task");
    task.options = Some(
        task_kinds()
            .into_iter()
            .map(|kind| ChoiceOption::new(kind, super::dreamer::task_title(kind)))
            .collect(),
    );
    commands.push(command(
        "dreamer_run_now".into(),
        "Run dreamer task now".into(),
        "Starts one of the project's dreamer tasks now, unless the project's lock is held. The run counts as the task's scheduled run.".into(),
        SubjectKind::Project,
        vec![task],
        "reversible",
    ));
    commands.push(command(
        super::dreamer::RUN_ALL.into(),
        "Run all project dreamer tasks now".into(),
        "Checks each enabled nightly task in this project for work and counts each as its scheduled run.".into(),
        SubjectKind::Project,
        vec![],
        "reversible",
    ));
    commands.push(command(
        "dreamer_undo_run".into(),
        "Undo dreamer run".into(),
        "Reverts every memory change a dreamer run made, as one undo. A memory changed again since the run is left as it is.".into(),
        SubjectKind::Project,
        vec![Arg::new("run_id", ArgKind::Number, "Dreamer run id")],
        "reversible",
    ));
    commands.push(command(
        "docs_proposal_dismiss".into(),
        "Dismiss docs proposal".into(),
        "Sets the dreamer's proposed edits to the project's ARCHITECTURE.md and STRUCTURE.md aside, so neither the dreamer page nor the project's head agent offers them again. The documents stay as they are.".into(),
        SubjectKind::Project,
        vec![Arg::new("proposal_id", ArgKind::Number, "Docs proposal id")],
        "reversible",
    ));
    commands.push(command(
        "note_edit".into(),
        "Edit note".into(),
        "Replaces the text of one of the project's notes.".into(),
        SubjectKind::Project,
        vec![
            Arg::new("id", ArgKind::Number, "Note id"),
            Arg::new("content", ArgKind::Text, "New text"),
        ],
        "reversible",
    ));
    commands.push(command(
        "note_dismiss".into(),
        "Dismiss notes".into(),
        "Dismisses the project's notes, so agents stop seeing them.".into(),
        SubjectKind::Project,
        vec![ids_arg("Note ids, comma-separated")],
        "reversible",
    ));
    commands.push(command(
        "note_delete".into(),
        "Delete notes".into(),
        "Deletes the project's notes for good.".into(),
        SubjectKind::Project,
        vec![ids_arg("Note ids, comma-separated")],
        "destroys",
    ));
    commands
}

/// A refusal for arguments that name rows outside the subject. It names the
/// ids, so the app can say which rows it no longer holds.
pub(super) fn not_here(field: &str, message: String, ids: &[i64]) -> ErrorBody {
    ErrorBody::new(wire::INVALID_PARAMS, message)
        .with_detail(json!({"field": format!("args.{field}"), "ids": ids}))
}

/// Read `mc.db` for a preview or a run's planning. A failed read is
/// refused as `unavailable`: nothing ran.
pub(super) fn read<T>(
    db: &ContextDb,
    read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> Result<T, ErrorBody> {
    db.with_connection(|conn| read(conn)).map_err(|error| {
        tracing::warn!(%error, "ck-mc: user command read failed");
        unavailable_error()
    })
}

/// `ids` as English: `12`, `12 and 14`, `12, 14 and 15`.
pub(super) fn joined(ids: &[i64]) -> String {
    let text: Vec<String> = ids.iter().map(i64::to_string).collect();
    match text.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A positive integer id argument.
pub(super) fn id(args: &Map<String, Value>, key: &str) -> Result<i64, ErrorBody> {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.fract() == 0.0 && *value >= 1.0 && *value <= 9_007_199_254_740_991.0)
        .map(|value| value as i64)
        .ok_or_else(|| invalid(&format!("args.{key}")))
}

/// A comma-separated list of 1 to [`MAX_IDS`] distinct positive integer ids.
pub(super) fn ids(args: &Map<String, Value>, key: &str) -> Result<Vec<i64>, ErrorBody> {
    let field = format!("args.{key}");
    let text = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&field))?;
    let mut ids = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        let id = Some(part)
            .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|part| part.parse::<i64>().ok())
            .filter(|id| *id > 0 && !ids.contains(id))
            .ok_or_else(|| invalid(&field))?;
        ids.push(id);
    }
    if !(1..=MAX_IDS).contains(&ids.len()) {
        return Err(invalid(&field));
    }
    Ok(ids)
}

/// A count fact.
pub(super) fn count(label: &str, value: usize, noun: Option<super::Noun>) -> Fact {
    let mut data = FactValue::number(value as f64);
    data.unit = Some("count".into());
    data.noun = noun.map(|noun| noun.for_count(value as u64).to_owned());
    Fact::new(label, data)
}

/// A plain number cell or fact value, with no unit word.
pub(super) fn plain(value: i64) -> FactValue {
    let mut data = FactValue::number(value as f64);
    data.unit = Some("count".into());
    data
}

/// A table of rows the command changes, each with its value now and after.
pub(super) fn before_after(rows: Vec<(String, FactValue, FactValue)>) -> Option<Table> {
    (!rows.is_empty()).then(|| {
        Table::new(
            vec!["Now".into(), "After".into()],
            rows.into_iter()
                .take(32)
                .map(|(label, now, after)| TableRow::new(label, vec![now, after]))
                .collect(),
        )
    })
}

/// The version of a preview: the command, its subject and arguments, and
/// what the state of the rows it targets is now. Nothing else, so other
/// rows changing (or time passing) never makes a preview stale.
pub(super) fn version(
    id: &str,
    subject: &Subject,
    args: &Map<String, Value>,
    state: Value,
) -> String {
    let stamp = json!([id, subject, args, state]);
    format!(
        "{:x}",
        Sha256::digest(serde_jcs::to_vec(&stamp).unwrap_or_default())
    )
}

/// The refusal for a run that could not take its write now: nothing ran, so
/// repeating the same request is safe.
pub(crate) fn unavailable_error() -> ErrorBody {
    ErrorBody::new(
        "unavailable",
        "The command could not run now; nothing changed. Retry with the same request_id.",
    )
}

/// A person's write that did not happen, as its run answers it.
pub(super) fn person_refused(command: &str, error: PersonError) -> Refused {
    match error {
        PersonError::Stale => Refused::Reply(RunReply::new("preview_stale")),
        PersonError::Duplicate => Refused::Reply(RunReply::new("duplicate_content")),
        PersonError::Unrecordable => Refused::Reply(RunReply::new("history_unavailable")),
        PersonError::Store(error) => store_failed(command, &error),
    }
}

/// A store error during a run's write: its transaction rolled back.
pub(super) fn store_failed(command: &str, error: &str) -> Refused {
    tracing::warn!(%command, %error, "ck-mc: user command failed");
    Refused::Error(unavailable_error())
}

/// The level and owner a memory command's subject names, once the store is
/// known to hold it.
fn memory_owner(
    db: &ContextDb,
    subject: &Subject,
    project_known: bool,
) -> Result<OwnerRef, ErrorBody> {
    let unknown = || ErrorBody::new(wire::UNKNOWN_SUBJECT, "The store holds no such subject.");
    let held = |level: &str, owner: &str, also: &str| {
        db.with_connection(|conn| {
            conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM memories WHERE level = ?1 AND owner_id = ?2){also}"
                ),
                rusqlite::params![level, owner],
                |row| row.get::<_, bool>(0),
            )
        })
        .unwrap_or(false)
    };
    let (level, owner) = match subject {
        Subject::Computer {} => return Ok(crate::memory_writes::person::global()),
        Subject::Project { project_id } => {
            if !project_known && !holds(db, project_id)? {
                return Err(unknown());
            }
            ("project", project_id.as_str())
        }
        Subject::Workspace { workspace_id } => {
            // A workspace is known by its memories, or by Entorhinal's
            // workspace rows when it has none yet.
            if !held(
                "workspace",
                workspace_id,
                " OR EXISTS(SELECT 1 FROM workspaces WHERE CAST(id AS TEXT) = ?2 OR name = ?2)",
            ) {
                return Err(unknown());
            }
            ("workspace", workspace_id.as_str())
        }
        Subject::Agent { agent_id } => {
            if !held("agent", agent_id, "") {
                return Err(unknown());
            }
            ("agent", agent_id.as_str())
        }
        _ => return Err(unknown()),
    };
    Ok(OwnerRef {
        level: level.into(),
        owner_id: owner.into(),
    })
}

/// Whether the store holds memories or notes of the project.
fn holds(db: &ContextDb, project: &str) -> Result<bool, ErrorBody> {
    db.with_connection(|conn| crate::memory_levels::holds_project(conn, project))
        .map_err(|error| {
            tracing::warn!(%error, "ck-mc: user command failed to look up its project");
            unavailable_error()
        })
}

/// The project a project command names, when it's `project_known`.
fn project_of(subject: &Subject, project_known: bool) -> Result<String, ErrorBody> {
    match subject {
        Subject::Project { project_id } if project_known => Ok(project_id.clone()),
        _ => Err(ErrorBody::new(
            wire::UNKNOWN_SUBJECT,
            "The store holds no such subject.",
        )),
    }
}

/// The command's own declaration.
fn declared(id: &str) -> Result<Command, ErrorBody> {
    describe()
        .commands
        .into_iter()
        .find(|command| command.id == id)
        .ok_or_else(|| ErrorBody::new(wire::UNKNOWN_COMMAND, "Unknown command."))
}

/// Plan a command: its preview, and the write a run makes while available.
fn plan<'a, C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static>(
    context: &'a Context<'a, C>,
    id: &str,
    subject: &Subject,
    args: &Map<String, Value>,
) -> Result<Plan<'a>, ErrorBody> {
    let project = match id {
        "dreamer_run_now"
        | super::dreamer::RUN_ALL
        | "dreamer_undo_run"
        | "docs_proposal_dismiss" => Some(project_of(subject, context.project_known)?),
        "note_edit" | "note_dismiss" | "note_delete" => {
            let known = context.project_known
                || match (subject, context.db) {
                    (Subject::Project { project_id }, Some(db)) => holds(db, project_id)?,
                    // Without the store nobody can tell: the plan below is
                    // refused as unavailable.
                    (_, store) => store.is_none(),
                };
            Some(project_of(subject, known)?)
        }
        // A memory command's owner is looked up in the store, further down.
        _ => None,
    };
    let Some(db) = context.db else {
        return Ok(Plan::unavailable(
            version(id, subject, args, Value::Null),
            "store_unavailable",
        ));
    };
    let stamp = |state: Value| version(id, subject, args, state);
    match (id, project) {
        (super::leftovers::ID, _) => super::leftovers::plan(
            db,
            context
                .leftovers
                .as_ref()
                .and_then(|access| access.computer.as_deref()),
            context
                .leftovers
                .as_ref()
                .and_then(|access| access.project_exists),
            subject,
            args,
            &stamp,
        ),
        ("observation_promote", _) => super::memories::promote(db, args, &stamp),
        ("observation_dismiss", _) => super::memories::dismiss(db, args, &stamp),
        ("dreamer_run_now", Some(project)) => {
            super::dreamer::run_now(context, db, project, args, &stamp)
        }
        (super::dreamer::RUN_ALL, Some(project)) => {
            super::dreamer::run_all(context, db, project, &stamp)
        }
        ("dreamer_undo_run", Some(project)) => super::dreamer::undo_run(db, project, args, &stamp),
        ("docs_proposal_dismiss", Some(project)) => super::docs::dismiss(db, project, args, &stamp),
        ("note_edit" | "note_dismiss" | "note_delete", Some(project)) => {
            super::notes::plan(db, context.gate, id, project, args, &stamp)
        }
        _ => {
            let verb = LEVELS
                .iter()
                .find_map(|(level, _)| id.strip_prefix(&format!("{level}_memory_")))
                .ok_or_else(|| ErrorBody::new(wire::UNKNOWN_COMMAND, "Unknown command."))?;
            let owner = memory_owner(db, subject, context.project_known)?;
            super::memories::plan(db, owner, verb, args, &stamp)
        }
    }
}

/// `commands.preview` for an owner command.
pub(crate) fn preview<
    C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
>(
    context: &Context<'_, C>,
    request: &ModulePreviewRequest,
) -> Result<Preview, ErrorBody> {
    let command = declared(&request.id)?;
    let args = command
        .resolve_args(&request.args)
        .map_err(|e| e.refusal())?;
    Ok(plan(context, &request.id, &request.subject, &args)?.preview)
}

/// `commands.run` for an owner command: replay a stored answer, or plan
/// again, check the preview's version and write.
pub(crate) async fn run<
    C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
>(
    context: &Context<'_, C>,
    request: &ModuleRunRequest,
    deletes: &PendingDelete,
    check: Check<'_>,
) -> Result<RunReply, ErrorBody> {
    let command = declared(&request.id)?;
    let args = command
        .resolve_args(&request.args)
        .map_err(|e| e.refusal())?;
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_jcs::to_vec(request).map_err(|_| invalid("request"))?)
    );
    let subject =
        String::from_utf8(serde_jcs::to_vec(&request.subject).map_err(|_| invalid("subject"))?)
            .map_err(|_| invalid("subject"))?;
    let Some(store) = context.store else {
        return Err(unavailable_error());
    };
    let key = OwnerRequest {
        subject: &subject,
        request_id: &request.request_id,
        digest: &digest,
        principal: wire::ADMITTED_CALLER,
        caller: &request.caller,
    };
    if let Some(command) = DeleteCommand::from_id(&request.id) {
        return deletes
            .run(
                context,
                store,
                DeleteRun {
                    request,
                    args: &args,
                    key,
                    command,
                },
                check,
            )
            .await;
    }
    let answer = store.owner_command(&key, crate::memory_writes::now_ms(), || {
        let plan = run_plan(context, request, &args)?;
        let act = plan
            .act
            .ok_or_else(|| store_failed(&request.id, "an available preview had no write"))?;
        act()
    });
    owner_result(answer)
}

fn run_plan<'a, C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static>(
    context: &'a Context<'a, C>,
    request: &ModuleRunRequest,
    args: &Map<String, Value>,
) -> Result<Plan<'a>, Refused> {
    let plan = plan(context, &request.id, &request.subject, args).map_err(Refused::Error)?;
    if plan.preview.version != request.preview_version {
        return Err(Refused::Reply(RunReply::new("preview_stale")));
    }
    if let Some(reason) = &plan.preview.reason {
        return Err(Refused::Reply(RunReply::new(reason.clone())));
    }
    Ok(plan)
}

fn owner_result(answer: OwnerAnswer<Refused>) -> Result<RunReply, ErrorBody> {
    match answer {
        OwnerAnswer::Replayed(reply)
        | OwnerAnswer::Ran(reply)
        | OwnerAnswer::RanUnrecorded(reply) => Ok(reply),
        OwnerAnswer::NotRun(Some(Refused::Reply(reply))) => Ok(reply),
        OwnerAnswer::NotRun(Some(Refused::Error(error))) => Err(error),
        OwnerAnswer::NotRun(None) => Err(unavailable_error()),
    }
}

type DeleteReply = Result<RunReply, ErrorBody>;

/// Only one check can be in flight, with a bounded number of identical retries
/// listening for its terminal reply. This mutex never covers a daemon call or a join.
#[derive(Default)]
pub(crate) struct PendingDelete {
    waiting: Mutex<Option<Waiting>>,
    #[cfg(test)]
    pub(crate) crash: Mutex<Option<DeleteCrash>>,
    #[cfg(test)]
    pub(crate) joins: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum DeleteCrash {
    AfterMarker,
    AfterDelete,
    LeftoversApproved,
}

struct Waiting {
    subject: String,
    request_id: String,
    digest: String,
    reply: watch::Sender<Option<DeleteReply>>,
}

struct DeleteRun<'a> {
    request: &'a ModuleRunRequest,
    args: &'a Map<String, Value>,
    key: OwnerRequest<'a>,
    command: DeleteCommand,
}

enum StartDelete<'a> {
    Ask(Deletion<'a>, Leader<'a>),
    Join(watch::Receiver<Option<DeleteReply>>),
    Answer(DeleteReply),
}

struct Leader<'a> {
    pending: &'a PendingDelete,
    reply: watch::Sender<Option<DeleteReply>>,
}

/// An excess repeat starts no run. A run reply here could differ from the
/// first run's eventual stored answer, breaking replay for this request id.
fn excess_delete_repeat() -> ErrorBody {
    unavailable_error()
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        // A dropped request leaves the committed marker for retries after a
        // restart. Closing the sender also lets any existing listeners go.
        self.pending.waiting.lock().expect("pending delete").take();
    }
}

impl PendingDelete {
    fn start<
        'a,
        C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
    >(
        &'a self,
        context: &'a Context<'a, C>,
        store: &crate::store::Store,
        run: &DeleteRun<'_>,
        marker: &RunReply,
    ) -> StartDelete<'a> {
        let mut pending = self.waiting.lock().expect("pending delete");
        let key = &run.key;
        if let Some(waiting) = &*pending {
            if waiting.subject == key.subject && waiting.request_id == key.request_id {
                if waiting.digest != key.digest {
                    return StartDelete::Answer(Ok(RunReply::new("request_conflict")));
                }
                // Only six repeats can join a pending check. A cancelled
                // listener drops its receiver and frees its place.
                const MAX_REPEAT_JOINS: usize = 6;
                if waiting.reply.receiver_count() >= MAX_REPEAT_JOINS {
                    return StartDelete::Answer(Err(excess_delete_repeat()));
                }
                let listener = waiting.reply.subscribe();
                #[cfg(test)]
                if let Some(joined) = &*self.joins.lock().unwrap() {
                    let _ = joined.send(());
                }
                return StartDelete::Join(listener);
            }
        }
        let mut delete = None;
        let saved = store.owner_command(key, crate::memory_writes::now_ms(), || {
            let planned = match run_plan(context, run.request, run.args) {
                Ok(plan) => plan.delete.ok_or_else(|| {
                    store_failed(&run.request.id, "an available delete preview had no write")
                })?,
                Err(Refused::Reply(refusal)) => return Ok(refusal),
                Err(error) => return Err(error),
            };
            if pending.is_some() {
                return Ok(RunReply::new(delete_approval::APPROVAL_BUSY));
            }
            delete = Some(planned);
            Ok(marker.clone())
        });
        match (saved, delete) {
            (OwnerAnswer::Ran(_), Some(delete)) => {
                let (reply, _) = watch::channel(None);
                *pending = Some(Waiting {
                    subject: key.subject.to_owned(),
                    request_id: key.request_id.to_owned(),
                    digest: key.digest.to_owned(),
                    reply: reply.clone(),
                });
                StartDelete::Ask(
                    delete,
                    Leader {
                        pending: self,
                        reply,
                    },
                )
            }
            (OwnerAnswer::RanUnrecorded(_), _) => StartDelete::Answer(Err(unavailable_error())),
            (answer, _) => StartDelete::Answer(owner_result(answer)),
        }
    }

    async fn run<
        C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
    >(
        &self,
        context: &Context<'_, C>,
        store: &crate::store::Store,
        run: DeleteRun<'_>,
        check: Check<'_>,
    ) -> DeleteReply {
        let marker = RunReply::new(delete_approval::APPROVAL_UNAVAILABLE);
        if run.command == DeleteCommand::ProjectLeftovers {
            if let Some(answer) = self.resume_leftovers(context, &run.key).await? {
                return Ok(answer);
            }
        }
        let (delete, leader) = match self.start(context, store, &run, &marker) {
            StartDelete::Ask(delete, leader) => (delete, leader),
            StartDelete::Answer(answer) => return answer,
            StartDelete::Join(mut reply) => {
                return tokio::select! {
                    answer = reply.wait_for(Option::is_some) => {
                        answer.ok().and_then(|value| value.clone()).unwrap_or(Ok(marker))
                    }
                    _ = check.cancelled() => Ok(marker),
                };
            }
        };
        let key = &run.key;
        let targets = delete.targets();
        let row_count = targets.count();
        let started = tokio::time::Instant::now();
        let checked = delete_approval::ask(check, run.command, key.request_id, targets).await;
        let prompt_ms = started.elapsed().as_millis() as u64;
        let checked = match (&delete, checked) {
            (Deletion::Leftovers(target), Ok(Approval::Leftovers(approval))) => {
                // The approval store, not the prompt marker, owns replay
                // once the reviewed work has been committed.
                Err(self
                    .approve_leftovers(context, key, target, &approval)
                    .await?)
            }
            (_, checked) => checked,
        };
        // The marker means the prompt was interrupted, not that a completed
        // deletion failed. It must be gone even if the answer write crashes.
        let saved = store.finish_owner_prompt(
            key,
            &marker,
            crate::memory_writes::now_ms(),
            || {
                #[cfg(test)]
                self.crash_at(DeleteCrash::AfterMarker);
            },
            || match checked {
                Err(no) => Ok(no),
                Ok(approval) => match delete.apply(approval, key.request_id) {
                    Err(Refused::Reply(stale)) => Ok(stale),
                    // A store failure keeps its existing unrecorded refusal.
                    // After a disk failure, a retry plans again and must ask
                    // anew before deleting any rows that are still present.
                    answer => {
                        #[cfg(test)]
                        if answer.is_ok() {
                            self.crash_at(DeleteCrash::AfterDelete);
                        }
                        answer
                    }
                },
            },
        );
        let answer = owner_result(saved);
        let outcome = match &answer {
            Ok(reply) => reply.outcome.as_str(),
            Err(error) => error.code.as_str(),
        };
        tracing::info!(
            command_id = run.command.id(),
            row_kind = run.command.row_kind(),
            row_count,
            outcome,
            prompt_ms,
            "ck-mc: permanent delete finished"
        );
        leader.reply.send_replace(Some(answer.clone()));
        answer
    }

    async fn resume_leftovers<
        C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
    >(
        &self,
        context: &Context<'_, C>,
        key: &OwnerRequest<'_>,
    ) -> Result<Option<RunReply>, ErrorBody> {
        use crate::app_read::project_removal::leftovers;
        let (Some(db), Some(access)) = (context.db, &context.leftovers) else {
            return Ok(None);
        };
        let Some(computer) = access.computer.as_deref() else {
            return Ok(None);
        };
        // Avoid joining the apply mutex for a request that has not been approved.
        if leftovers::load(db, computer, key.request_id)
            .map_err(|_| unavailable_error())?
            .is_none()
        {
            return Ok(None);
        }
        let _apply = access.module.lock_project_leftovers().await;
        let Some(mut job) =
            leftovers::load(db, computer, key.request_id).map_err(|_| unavailable_error())?
        else {
            return Ok(None);
        };
        match job.answer(key.digest) {
            Ok(Some(answer)) => Ok(Some(answer)),
            Ok(None) => {
                access
                    .module
                    .apply_project_leftovers(db, &mut job, true)
                    .await;
                self.save_leftovers_answer(db, &mut job).map(Some)
            }
            Err(reason) => Ok(Some(RunReply::new(reason))),
        }
    }

    async fn approve_leftovers<
        C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
    >(
        &self,
        context: &Context<'_, C>,
        key: &OwnerRequest<'_>,
        target: &super::leftovers::Target,
        approval: &delete_approval::LeftoversApproval<'_>,
    ) -> DeleteReply {
        use crate::app_read::project_removal::leftovers;
        let (Some(db), Some(access)) = (context.db, &context.leftovers) else {
            return Err(unavailable_error());
        };
        let Some(computer) = access.computer.as_deref() else {
            return Err(unavailable_error());
        };
        let _apply = access.module.lock_project_leftovers().await;
        match leftovers::project_exists(context.client.as_ref(), &target.project).await {
            Some(false) => {}
            Some(true) => return Ok(RunReply::new("project_exists")),
            None => return Ok(RunReply::new("unavailable")),
        }
        let request = leftovers::Request {
            computer,
            id: key.request_id,
            project: &target.project,
            digest: &target.digest,
            groups: &target.groups,
            fingerprint: key.digest,
        };
        let mut job =
            match leftovers::approve(db, request, approval, crate::memory_writes::now_ms()) {
                Ok(Ok(job)) => job,
                Ok(Err(reason)) => return Ok(RunReply::new(reason)),
                Err(_) => return Err(unavailable_error()),
            };
        access.module.wake_project_leftovers();
        #[cfg(test)]
        self.crash_at(DeleteCrash::LeftoversApproved);
        access
            .module
            .apply_project_leftovers(db, &mut job, false)
            .await;
        self.save_leftovers_answer(db, &mut job)
    }

    fn save_leftovers_answer(
        &self,
        db: &ContextDb,
        job: &mut crate::app_read::project_removal::leftovers::Job,
    ) -> DeleteReply {
        let answer = super::leftovers::answer(db, job)?;
        crate::app_read::project_removal::leftovers::update(
            db,
            job,
            false,
            Some(answer.clone()),
            crate::memory_writes::now_ms(),
        )
        .map_err(|_| unavailable_error())?;
        Ok(answer)
    }

    #[cfg(test)]
    fn crash_at(&self, point: DeleteCrash) {
        let armed = *self.crash.lock().unwrap();
        assert_ne!(armed, Some(point), "simulated stop at {point:?}");
    }
}
