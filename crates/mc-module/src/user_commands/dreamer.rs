//! The person's dreamer commands for a project: start a task now, and undo
//! every memory change one run made.

use std::sync::Arc;

use cortexkit_role_user_commands::{Fact, FactValue, Preview, Table, TableRow};
use rusqlite::OptionalExtension;
use serde_json::{json, Map};

use super::owner::{count, id, not_here, person_refused, plain, read, Context, Plan, Refused};
use super::*;
use crate::context_db::ContextDb;
use crate::dreamer::engine::RunNowRefused;
use crate::dreamer::store::{self as dream_store, OwnerKey};
use crate::memory_writes::person::{self, LeftAlone, OwnerRef};

type Stamp<'s> = &'s dyn Fn(Value) -> String;

const LAB_RUN: &str = "dreamer_lab_run";
pub(crate) const SUMMARY_LAB: &str = "summary_lab_run";

/// Recognize only the envelope; admission must precede decoding any path.
pub(crate) fn lab_requested(body: &[u8]) -> Option<&'static str> {
    #[derive(serde::Deserialize)]
    struct Method {
        method: String,
        params: Id,
    }
    #[derive(serde::Deserialize)]
    struct Id {
        id: String,
    }
    let request = serde_json::from_slice::<Method>(body).ok()?;
    if request.method != "commands.run" {
        return None;
    }
    [LAB_RUN, SUMMARY_LAB]
        .into_iter()
        .find(|id| *id == request.params.id)
}

pub(crate) fn lab_path(body: &[u8]) -> Result<std::path::PathBuf, ErrorBody> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        #[serde(rename = "method")]
        _method: String,
        params: Params,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Params {
        #[serde(rename = "id")]
        _id: String,
        args: Args,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        spec: std::path::PathBuf,
    }
    if body.len() > 64 * 1024 {
        return Err(invalid("request"));
    }
    serde_json::from_slice::<Envelope>(body)
        .map(|request| request.params.args.spec)
        .map_err(|error| {
            let id = lab_requested(body).unwrap_or(LAB_RUN);
            ErrorBody::new("invalid_params", format!("{id}: {error}"))
        })
}

#[test]
fn review_1201_bad_lab_spec_names_the_requested_command() {
    for id in [LAB_RUN, SUMMARY_LAB] {
        let body = serde_json::to_vec(
            &json!({"method":"commands.run","params":{"id":id,"args":{"spec":42}}}),
        )
        .unwrap();
        let error = lab_path(&body).unwrap_err();
        assert_eq!(error.code, "invalid_params");
        assert!(
            error.message.starts_with(&format!("{id}:")),
            "{}",
            error.message
        );
    }
}

/// A task kind as a person reads it: the title the app read `dreamer.status`
/// shows on the task's row (`classify-memories` is "Rate how important memories are"), so a
/// person who picks a task to run finds it under the name they already know.
/// A kind without a title is spelled out from its name instead
/// (`some-kind` is "Some kind"), so a label is never blank.
pub(crate) fn task_title(kind: &str) -> String {
    if let Some((title, _)) = crate::dreamer::engine::task_words(kind) {
        return title.to_owned();
    }
    let words = kind.replace('-', " ");
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// One task in the preview of [`RUN_ALL`]. A task that was interrupted goes on
/// from there.
pub(crate) fn task_fact(kind: &str, continues: bool) -> Fact {
    let title = task_title(kind);
    let label = if continues {
        format!("{title} (continues)")
    } else {
        title
    };
    Fact::new(label, FactValue::state("ready"))
}

const RECOVERING: &str = "Nightly maintenance is still recovering. Try again shortly.";
const RESTART_RETRY: &str = "Continues the interrupted task using its remaining budget.";

fn refused_reason(refused: &RunNowRefused) -> Option<&'static str> {
    Some(match refused {
        RunNowRefused::Recovering => RECOVERING,
        RunNowRefused::SlotChanged => "preview_stale",
        RunNowRefused::NotSeen => "project_not_seen",
        RunNowRefused::NotDeclared => "task_not_declared",
        RunNowRefused::Disabled => "task_disabled",
        RunNowRefused::NotScheduled => "not_scheduled",
        RunNowRefused::Locked => "locked",
        RunNowRefused::Evidence(_) => "evidence_missing",
        RunNowRefused::Store(_) => return None,
    })
}

/// `dreamer_run_now {task}`: start the project's task of this kind now,
/// unless the project's lock is held. The run counts as the task's run.
pub(super) fn run_now<'a, C>(
    context: &'a Context<'a, C>,
    db: &'a Arc<ContextDb>,
    project: String,
    args: &Map<String, Value>,
    stamp: Stamp<'_>,
) -> Result<Plan<'a>, ErrorBody>
where
    C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
{
    let kind = args
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let now = crate::memory_writes::now_ms();
    let owner = OwnerKey::project(&project);
    // Recovery can move the due time, which is part of the preview version.
    if context.personal_chat.is_none()
        && context.dreamer_settings.is_some()
        && context.dreamer.is_some_and(|engine| !engine.start(db, now))
    {
        return Ok(Plan::unavailable(
            stamp(json!({"reason": RECOVERING})),
            RECOVERING,
        ));
    }
    // The version covers what decides whether and how the task starts: the
    // project's lock, its newest run and its schedules.
    let state = read(db, |conn| dream_store::manual_run_state(conn, &owner, now))?;
    let (Some(engine), Some(settings)) = (context.dreamer, context.dreamer_settings.clone()) else {
        return Ok(Plan::unavailable(
            stamp(json!({"state": state, "reason": "dreamer_off"})),
            "dreamer_off",
        ));
    };
    if context.personal_chat.is_some() && crate::dreamer::engine::Engine::personal_tools_task(&kind)
    {
        let reason = "own_app_tools_hold";
        let mut plan = Plan::unavailable(stamp(json!({"state": state, "reason": reason})), reason);
        plan.preview.effect =
            Some("This task does not run in your app yet because it needs tools.".into());
        return Ok(plan);
    }
    let checked = engine.run_now_check(db, &project, &kind, now);
    let reason = match &checked {
        Ok(_) => None,
        Err(refused) => Some(refused_reason(refused).ok_or_else(|| {
            tracing::warn!(
                refusal = ?refused,
                "ck-mc: user command dreamer_run_now was refused"
            );
            super::owner::unavailable_error()
        })?),
    };
    let mut stamp_state = json!({"state": state, "reason": reason});
    let slot = match checked {
        Ok(slot) => slot,
        Err(_) => {
            return Ok(Plan::unavailable(
                stamp(stamp_state),
                reason.unwrap_or("locked"),
            ))
        }
    };
    let continuing = slot.retry.is_some();
    if let Some(seed) = &slot.seed {
        stamp_state["schedule_seed"] = json!(seed);
    }
    if let Some(retry) = slot.retry {
        stamp_state["restart_retry"] = json!(retry);
    }
    let mut preview = Preview::new(stamp(stamp_state), true);
    preview.effect = Some(if continuing {
        RESTART_RETRY.to_owned()
    } else {
        format!(
            "Runs the task \"{}\" for this project now; it counts as the task's scheduled run.",
            task_title(&kind)
        )
    });
    preview.facts = Some(vec![count(
        "Failures in a row",
        slot.due.failures.max(0) as usize,
        None,
    )]);
    let client = context.client;
    Ok(Plan::available(
        preview,
        Box::new(move || {
            let started = if let Some(chat) = context.personal_chat {
                let app = Arc::new(mc_ports::own_app::OwnApp::new(
                    client.clone(),
                    mc_ports::own_app::Target::Chat(chat.clone()),
                    crate::routing::dream_consumer(&kind),
                ));
                engine.run_now(db, &app, &settings, &project, &kind, Some(&slot))
            } else {
                engine.run_now(db, client, &settings, &project, &kind, Some(&slot))
            };
            match started {
                Ok((_, run)) => {
                    let mut reply = RunReply::new("started");
                    let mut facts = vec![Fact::new("Dreamer run", plain(run))];
                    if continuing {
                        facts.push(Fact::new(RESTART_RETRY, FactValue::state("building")));
                    }
                    reply.facts = Some(facts);
                    Ok(reply)
                }
                Err(refused) => match refused_reason(&refused) {
                    Some(reason) => Err(Refused::Reply(RunReply::new(reason))),
                    None => Err(super::owner::store_failed(
                        "dreamer_run_now",
                        &format!("{refused:?}"),
                    )),
                },
            }
        }),
    ))
}

pub(crate) const RUN_ALL: &str = "dreamer_run_all";

pub(super) fn run_all<'a, C>(
    context: &'a Context<'a, C>,
    db: &'a Arc<ContextDb>,
    project: String,
    stamp: Stamp<'_>,
) -> Result<Plan<'a>, ErrorBody>
where
    C: crate::client::RunnerClient + crate::routing::Router + Send + Sync + 'static,
{
    let (Some(engine), Some(settings)) = (context.dreamer, context.dreamer_settings.clone()) else {
        return Ok(Plan::unavailable(
            stamp(json!({"reason":"dreamer_off"})),
            "dreamer_off",
        ));
    };
    let approved =
        match engine.run_all_check(db, &settings, &project, crate::memory_writes::now_ms()) {
            Ok(approved) => approved,
            Err(refused) => {
                let reason =
                    refused_reason(&refused).ok_or_else(super::owner::unavailable_error)?;
                return Ok(Plan::unavailable(stamp(json!({"reason":reason})), reason));
            }
        };
    let mut stamp_state = json!({"state": approved.state, "tasks": approved.tasks});
    if !approved.restarts.is_empty() {
        stamp_state["restarts"] = json!(approved.restarts);
    }
    if let Some(seed) = &approved.seed {
        stamp_state["schedule_seed"] = json!(seed);
    }
    let mut preview = Preview::new(stamp(stamp_state), true);
    let count = approved.tasks.len();
    let label = if count == 1 { "task" } else { "tasks" };
    preview.effect = Some(format!("Checks {count} nightly {label} for work and runs them as scheduled using the models chosen for nightly work."));
    preview.facts = Some(
        approved
            .tasks
            .iter()
            .map(|(task, kind)| {
                let continues = approved.restarts.contains_key(task);
                task_fact(kind, continues)
            })
            .collect(),
    );
    Ok(Plan::available(
        preview,
        Box::new(move || {
            let started = if let Some(chat) = context.personal_chat {
                engine.run_all_on_app(db, context.client, &settings, &project, &approved, chat)
            } else {
                engine.run_all(db, context.client, &settings, &project, &approved)
            };
            match started {
                Ok(()) => Ok(RunReply::new("started")),
                Err(refused) => match refused_reason(&refused) {
                    Some(reason) => Err(Refused::Reply(RunReply::new(reason))),
                    None => Err(super::owner::store_failed(RUN_ALL, &format!("{refused:?}"))),
                },
            }
        }),
    ))
}

/// How the apps word a memory an undo leaves alone, and the state its row
/// shows.
fn left_alone(id: i64, why: LeftAlone) -> (String, &'static str, &'static str) {
    match why {
        LeftAlone::ChangedAfter => (
            format!("Memory {id} changed after the run"),
            "changed_after_run",
            "stale",
        ),
        LeftAlone::Deleted => (format!("Memory {id} was deleted"), "deleted", "unavailable"),
        LeftAlone::Moved => (
            format!("Memory {id} belongs to another owner now"),
            "moved",
            "off",
        ),
        LeftAlone::Duplicate => (
            format!("Memory {id} would repeat a live memory"),
            "duplicate",
            "unavailable",
        ),
    }
}

/// The most facts a run's answer carries.
const MAX_FACTS: usize = 16;

/// `dreamer_undo_run {run_id}`: revert every memory change the run made, and
/// every mapping of a memory to its files, as one undo. A memory changed
/// again since the run is left as it is, and the answer names it with the
/// reason.
pub(super) fn undo_run<'a>(
    db: &'a ContextDb,
    project: String,
    args: &Map<String, Value>,
    stamp: Stamp<'_>,
) -> Result<Plan<'a>, ErrorBody> {
    let run = id(args, "run_id")?;
    let found: Option<(String, String, Option<i64>)> = read(db, |conn| {
        conn.query_row(
            "SELECT level, owner_id, ended_at FROM dream_task_runs WHERE id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
    })?;
    let Some((_, _, ended)) =
        found.filter(|(level, owner, _)| level == "project" && *owner == project)
    else {
        return Err(not_here(
            "run_id",
            format!("Dreamer run {run} is not one of this project's runs."),
            &[run],
        ));
    };
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: project,
    };
    let plan = read(db, |conn| person::plan_run_undo(conn, &owner, run))?;
    let mut stamped = json!({
        "ended": ended.is_some(),
        "restore": plan.restore.iter().map(|(target, _)| [target.id, target.revision]).collect::<Vec<_>>(),
        "left": plan.left.iter().map(|(id, why)| json!([id, left_alone(*id, *why).1])).collect::<Vec<_>>(),
    });
    // Only a run that wrote mappings names them, so every other run's
    // version stays what it was.
    if !plan.mappings.is_empty() {
        stamped["mappings"] = json!(plan
            .mappings
            .iter()
            .map(|mapping| mapping.id)
            .collect::<Vec<_>>());
    }
    let version = stamp(stamped);
    if ended.is_none() {
        return Ok(Plan::unavailable(version, "run_running"));
    }
    if plan.restore.is_empty() && plan.mappings.is_empty() {
        return Ok(Plan::unavailable(version, "nothing_to_undo"));
    }
    let (restoring, mapping, leaving) = (plan.restore.len(), plan.mappings.len(), plan.left.len());
    let mut preview = Preview::new(version, true);
    let memories = match restoring {
        0 => None,
        1 => Some("1 memory change".to_owned()),
        _ => Some(format!("{restoring} memory changes")),
    };
    let mappings = match mapping {
        0 => None,
        1 => Some("1 mapping".to_owned()),
        _ => Some(format!("{mapping} mappings")),
    };
    let changes = match (memories, mappings) {
        (Some(memories), Some(mappings)) => format!("{memories} and {mappings}"),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => unreachable!("a plan with nothing to undo is unavailable"),
    };
    preview.effect = Some(match leaving {
        0 => format!("Reverts {changes} of dreamer run {run} as one undo."),
        1 => format!(
            "Reverts {changes} of dreamer run {run} as one undo; 1 changed since stays as it is."
        ),
        _ => format!(
            "Reverts {changes} of dreamer run {run} as one undo; {leaving} changed since stay as they are."
        ),
    });
    // The counts: memories and, when the run wrote any, mappings restored,
    // then the memories left alone.
    let counts = move |restored, mapped| {
        let mut facts = vec![count(
            "Memories restored",
            restored,
            Some(super::Noun::Memory),
        )];
        if mapping > 0 {
            facts.push(count(
                "Mappings restored",
                mapped,
                Some(super::Noun::Memory),
            ));
        }
        facts.push(count("Left alone", leaving, Some(super::Noun::Memory)));
        facts
    };
    preview.facts = Some(counts(restoring, mapping));
    let mut rows: Vec<TableRow> = plan
        .restore
        .iter()
        .map(|(target, _)| {
            TableRow::new(
                format!("Memory {}", target.id),
                vec![FactValue::state("ready")],
            )
        })
        .collect();
    rows.extend(plan.mappings.iter().map(|mapping| {
        TableRow::new(
            format!("Mapping of memory {}", mapping.id),
            vec![FactValue::state("ready")],
        )
    }));
    rows.extend(plan.left.iter().map(|(id, why)| {
        let (label, _, state) = left_alone(*id, *why);
        TableRow::new(label, vec![FactValue::state(state)])
    }));
    rows.truncate(32);
    preview.table = Some(Table::new(vec!["Undo".into()], rows));
    Ok(Plan::available(
        preview,
        Box::new(move || {
            let decision = db
                .with_connection(|conn| person::undo_run(conn, &owner, run, &plan))
                .map_err(|error| person_refused("dreamer_undo_run", error))?;
            if !decision.is_null() {
                db.changed(crate::app_read::Change::project_memories(&owner.owner_id));
            }
            let restored = decision["rows"].as_array().map_or(0, Vec::len);
            let mapped = decision["evidence"]["mappings"]
                .as_array()
                .map_or(0, Vec::len);
            let mut facts = counts(restored, mapped);
            // Each memory left alone, with why, while the answer has room;
            // the last fact counts any it had no room to name.
            let room = MAX_FACTS - facts.len();
            let named = if leaving > room { room - 1 } else { leaving };
            for (id, why) in plan.left.iter().take(named) {
                let (label, _, state) = left_alone(*id, *why);
                facts.push(Fact::new(label, FactValue::state(state)));
            }
            if named < leaving {
                facts.push(count(
                    "More left alone",
                    leaving - named,
                    Some(super::Noun::Memory),
                ));
            }
            let mut reply = RunReply::new("applied");
            reply.facts = Some(facts);
            Ok(reply)
        }),
    ))
}
