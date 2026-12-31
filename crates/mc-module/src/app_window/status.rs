//! Count-only projection for a chat's own window. Keep this on the desktop
//! replica so it can read the same served request without waking the chat.

use super::{memories, pages, summarizer, unavailable, AppRead, Command, Replica, SessionRef};
use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use tokio::sync::oneshot;

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;

/// Internal checkpoint counts, not part of the desktop header.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Counts {
    pub queued_tokens: u64,
    pub through_message: Option<i64>,
}

impl AppRead {
    pub(crate) async fn chat_status(&self, key: SessionRef) -> Result<Value, Refusal> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(Command::ChatStatus(key, reply))
            .map_err(|_| unavailable())?;
        answer.await.map_err(|_| unavailable())?
    }
}

impl Replica {
    pub(super) fn chat_status(&self, key: &SessionRef) -> Result<Value, Refusal> {
        let now = summarizer::status_now();
        let saved;
        let (meta, breakdown, newest, window) = if let Some(snapshot) = self.snapshots.get(key) {
            (
                &snapshot.meta,
                snapshot.breakdown.without_summaries(),
                snapshot.newest,
                snapshot.window,
            )
        } else {
            // Read only the header fields; the desktop transcript loader would
            // deserialize every message and every rendered summary item.
            saved = self.status_header(key)?;
            (
                &saved["meta"],
                &saved["breakdown"],
                saved["newest"].as_u64().unwrap_or(0),
                serde_json::from_value(saved["window"].clone()).ok(),
            )
        };
        let project = self
            .apps
            .projects
            .iter()
            .find_map(|(id, project)| project.sessions.contains(key).then(|| id.clone()));
        let project = match project {
            Some(project) => Some(project),
            None => self.status_saved_project(key)?,
        };
        let (stored, notes, nightly) = if let Some(project) = project.as_deref() {
            let counts = memories::memory_counts(self.context()?, "project", project)?;
            let notes = self
                .note_counts(project, &[key])?
                .remove(&(key.harness.clone(), key.session.clone()))
                .unwrap_or(0);
            let nightly = nightly(&self.dreamer_status_for(project, now)?);
            (Some(memories::memory_total(&counts)), Some(notes), nightly)
        } else {
            (None, None, Value::Null)
        };
        let summary = self.status_summarizer(key, now)?;
        let (waiting, problems) = summary_wait(&summary["summarizer"]);
        let wrap = &summary["summarizer"]["wrapup"];
        let wrap_up = if wrap.is_object() {
            json!({"done":wrap["done_messages"], "total":wrap["total_messages"]})
        } else {
            Value::Null
        };
        let (count, through) = self.status_summary_extent(key, meta, window)?;
        let usage = usage(meta, breakdown);
        let parts = if usage.is_null() {
            Vec::new()
        } else {
            parts(breakdown)
        };
        Ok(json!({
            "schema": 1,
            "as_of_ms": now,
            "manages": "context",
            "usage": usage,
            "parts": parts,
            "summaries": {
                "count": count,
                "newest_message": newest,
                "through_message": through,
                "running": summary["summarizer"]["state"] == "running",
                "waiting": waiting,
                "wrap_up": wrap_up,
            },
            "queue": {
                "parts": meta["queued_stamp_count"].as_u64().unwrap_or(0),
                "tokens": window.map(|counts| counts.queued_tokens),
            },
            "memories": {"in_prompt":meta["memory_block_count"], "stored":stored},
            "notes": {"open":notes},
            "nightly": nightly,
            "problems": problems,
        }))
    }

    fn status_header(&self, key: &SessionRef) -> Result<Value, Refusal> {
        let Some(conn) = &self.store else {
            return Ok(Value::Null);
        };
        let saved: Option<String> = conn
            .query_row(
                "SELECT json_object('newest', json_extract(header,'$.newest'),
                    'meta', json_extract(header,'$.meta'), 'window', json_extract(header,'$._app_window'),
                    'breakdown', json_object(
                     'total', json_extract(header,'$.breakdown.total'),
                     'context_window', json_extract(header,'$.breakdown.context_window'),
                     'parts', json_extract(header,'$.breakdown.parts')))
                   FROM app_read_headers WHERE runner=?1 AND harness=?2 AND session=?3",
                params![key.runner, key.harness, key.session],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| pages::store_unavailable())?;
        saved.as_deref().map_or(Ok(Value::Null), |text| {
            serde_json::from_str(text).map_err(|_| pages::store_unavailable())
        })
    }

    fn status_saved_project(&self, key: &SessionRef) -> Result<Option<String>, Refusal> {
        let Some(conn) = &self.store else {
            return Ok(None);
        };
        let project = conn
            .query_row(
                "SELECT json_extract(state,'$.setup_scope.project.id') FROM sessions
              WHERE runner=?1 AND harness=?2 AND session=?3",
                params![key.runner, key.harness, key.session],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|_| pages::store_unavailable())?
            .flatten();
        Ok(project.filter(|id| !crate::memory_levels::is_reserved_project_key(id)))
    }

    fn status_summary_extent(
        &self,
        key: &SessionRef,
        meta: &Value,
        window: Option<Counts>,
    ) -> Result<(u64, Value), Refusal> {
        let count = meta["compartment_count"].as_u64();
        let through = window.and_then(|counts| counts.through_message);
        if count == Some(0) || through.is_some() {
            return Ok((
                count.unwrap_or(0),
                if count == Some(0) {
                    json!(0)
                } else {
                    json!(through)
                },
            ));
        }
        let stored = self
            .context
            .as_ref()
            .map(|conn| {
                crate::context_db::ContextDb::newest_compartment_in(
                    conn,
                    &key.harness,
                    &key.session,
                )
            })
            .transpose()
            .map_err(|_| pages::store_unavailable())?;
        let count = count
            .or_else(|| stored.as_ref().map(|stored| stored.count))
            .unwrap_or(0);
        // A legacy header may precede the newest saved summaries. Don't pair
        // its on-screen count with an ordinal from a different projection.
        let through = stored
            .filter(|stored| count == stored.count)
            .and_then(|stored| stored.end_message);
        Ok((count, if count == 0 { json!(0) } else { json!(through) }))
    }
}

/// A chat for which Magic Context is switched off. Numbers from before would
/// look as if it still looked after the chat.
pub(crate) fn switched_off() -> Value {
    json!({
        "schema": 1,
        "as_of_ms": summarizer::status_now(),
        "manages": "nothing",
        "usage": null,
        "parts": [],
        "summaries": null,
        "queue": null,
        "memories": null,
        "notes": null,
        "nightly": null,
        "problems": [],
    })
}

/// A chat that gets memories, project documents and the profile, while its
/// app shortens it: it has no summaries, no threshold, and nothing queued
/// with `ctx_reduce`.
pub(crate) fn host_compacts(status: &mut Value) {
    status["manages"] = json!("head");
    status["summaries"] = Value::Null;
    status["queue"] = Value::Null;
    if let Some(usage) = status["usage"].as_object_mut() {
        usage.insert("threshold".into(), Value::Null);
    }
}

fn usage(meta: &Value, breakdown: &Value) -> Value {
    if meta["last_response_time_ms"].is_null() && meta["last_input_tokens"].is_null() {
        return Value::Null;
    }
    let total = &breakdown["total"];
    let source = match total["source"].as_str() {
        Some(source @ ("provider" | "estimate")) => source,
        _ => return Value::Null,
    };
    json!({
        "tokens": total["tokens"],
        "source": source,
        "window": breakdown["context_window"]["tokens"],
        "threshold": meta["execute_threshold"]["tokens"],
    })
}

fn parts(breakdown: &Value) -> Vec<Value> {
    let mut groups = Vec::<(&str, Option<u64>)>::new();
    for row in breakdown["parts"].as_array().into_iter().flatten() {
        let Some(name) = row["part"].as_str() else {
            continue;
        };
        let name = match name {
            "memory" => "memories",
            "history_summaries" => "summaries",
            "history_raw" | "reasoning" | "last_user_message" | "user_messages" | "notices" => {
                "conversation"
            }
            "tool_calls_results" => "tool_calls",
            other => other,
        };
        let tokens = row["tokens"].as_u64();
        if let Some((_, sum)) = groups.iter_mut().find(|(item, _)| *item == name) {
            *sum = sum.zip(tokens).map(|(one, two)| one + two);
        } else {
            groups.push((name, tokens));
        }
    }
    groups
        .into_iter()
        .map(|(item, tokens)| json!({"item":item, "tokens":tokens}))
        .collect()
}

fn summary_wait(row: &Value) -> (Value, Vec<Value>) {
    let cause = &row["cause"];
    // Without a model that works the chat keeps growing, so the person has to
    // know. The causes' own messages can name paths and accounts; they stay out.
    let no_model = match cause["code"].as_str() {
        Some("no_model") => Some("No model is available for summaries."),
        Some("cost_unknown") => Some("No model is chosen for summaries."),
        Some("not_runnable" | "tools_unsupported") => {
            Some("The model chosen for summaries can't be used in this app.")
        }
        Some("tried_out") => {
            Some("No model could write the last summary. Magic Context tries again by itself.")
        }
        _ => None,
    };
    if let Some(text) = no_model {
        return (
            json!({"code":cause["code"], "text":text}),
            vec![
                json!({"code":"summaries_waiting", "text":"New summaries wait for a model. The chat keeps growing until then."}),
            ],
        );
    }
    let (code, text) = match (cause["code"].as_str(), row["on"].as_str(), row["state"].as_str()) {
        (Some(crate::summary::placement::CODE), _, _) => (
            crate::summary::placement::CODE,
            crate::summary::placement::SUMMARY_MESSAGE,
        ),
        (Some("totals_unsynced"), _, _) => ("totals_unsynced", "A chat's summary waits because what the person's other computers spent isn't added up yet. It goes on by itself."),
        (_, Some("account"), _) => ("account", "New summaries are waiting for the account."),
        (_, Some("spend_limit"), _) => ("spend_limit", "New summaries are waiting for the spending limit."),
        (_, Some("person"), _) => ("person", "New summaries are waiting for your action."),
        (_, Some("capacity"), _) => ("capacity", "New summaries are waiting for capacity."),
        (_, _, Some("paused")) => ("paused", "New summaries are paused."),
        _ => return (Value::Null, Vec::new()),
    };
    (json!({"code":code, "text":text}), Vec::new())
}

fn nightly(desktop: &Value) -> Value {
    let tasks = desktop["tasks"].as_array().into_iter().flatten();
    let task_name = |task: &Value| {
        task["kind"]
            .as_str()
            .or_else(|| task["task"].as_str())
            .map(str::to_owned)
    };
    let last = tasks
        .clone()
        .filter_map(|task| task["last"]["at"].as_i64())
        .max();
    let next = tasks
        .clone()
        .filter(|task| task["enabled"] == true)
        .filter_map(|task| task["next_due_at"].as_i64())
        .min();
    let failing: Vec<_> = tasks
        .filter_map(|task| {
            let last = &task["last"];
            let cause = last["error"]
                .as_str()
                .and_then(|error| error.split(':').next());
            let (code, text) = match (last["status"].as_str()?, cause) {
                ("waiting" | "failed", Some("cost_unknown")) => {
                    ("cost_unknown", "No model is chosen for nightly work.")
                }
                ("waiting", Some("tried_out")) => (
                    "tried_out",
                    "No model could do this nightly task. It tries again the next night.",
                ),
                ("waiting", _) => ("waiting", "Nightly work is waiting to run."),
                ("failed", _) => ("failed", "The last run of this nightly task failed."),
                _ => return None,
            };
            Some(json!({"task": task_name(task)?, "code":code, "text":text}))
        })
        .collect();
    let running = desktop["lock"]["task"].as_str().map(|task| {
        let kind = desktop["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["task"] == task)
            .and_then(task_name);
        // A lease names the task, but batch records aren't a progress pair:
        // their unit and number depend on what the task finds as it goes.
        json!({"task":kind.as_deref().unwrap_or(task), "done":null, "total":null})
    });
    json!({
        "on": desktop["enabled"] == true && desktop["included"] != false,
        "last_run_ms": last,
        "next_run_ms": next,
        "running": running,
        "failing": failing,
    })
}
