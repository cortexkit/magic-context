//! Explain why a successful `models.list` has no admitted lane or no default,
//! using the same module's `models.catalog`.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use tokio::time::Instant;

/// The Synapse module a search reranks with when `rerank.module` names none.
pub const SYNAPSE_MODULE: &str = "synapse";

/// `rerank.module` as a module id ck-mc may call, surrounding whitespace
/// aside: a plain subc module id such as `synapse`, or the id Callosum gives
/// a module it re-exports from another paired computer,
/// `fed:<fingerprint>:<module id>`, where the fingerprint is that
/// computer's 32 lowercase hex characters. Anything else is `None`.
pub fn module_id(value: &str) -> Option<&str> {
    let id = value.trim();
    let valid = match id.strip_prefix("fed:") {
        Some(federated) => federated
            .split_once(':')
            .is_some_and(|(fingerprint, module)| {
                fingerprint.len() == 32
                    && fingerprint
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    && plain_module_id(module)
            }),
        None => plain_module_id(id),
    };
    valid.then_some(id)
}

/// A module id the daemon registers, without the `:` that separates a
/// federated id's parts and without whitespace.
fn plain_module_id(id: &str) -> bool {
    subc_protocol::manifest::validate_module_id(id).is_ok()
        && !id.contains(':')
        && !id.chars().any(char::is_whitespace)
}

/// The log line for a user file whose `<setting>.module` (`rerank.module`
/// or `embedding.module`) names no module ck-mc may call, so the default
/// applies; `None` when it is absent or usable.
/// A value with `{env:}` or `{file:}` in it is checked only once expanded,
/// by the setting's reader, and is not named here.
pub fn module_note(user: &Value, setting: &str) -> Option<String> {
    let value = user.get(setting)?.get("module")?;
    let usable = match value {
        Value::Null => true,
        Value::String(text) => {
            module_id(text).is_some() || text.contains("{env:") || text.contains("{file:")
        }
        _ => false,
    };
    (!usable).then(|| {
        format!(
            "{setting}.module must be a module id such as \"{SYNAPSE_MODULE}\" or fed:<fingerprint>:<module id> with a fingerprint of 32 lowercase hex characters, not {value}; the default of {SYNAPSE_MODULE} applies"
        )
    })
}

/// A task default names one lane, not a model family or a backend preference.
pub fn default_row<'a>(rows: &'a [Value], task: &str) -> Option<&'a Value> {
    let mut defaults = rows.iter().filter(|row| row["default_for_task"] == task);
    let row = defaults.next()?;
    defaults.next().is_none().then_some(row)
}

/// An empty catalog does not say whether the engine supports default marks.
pub fn unmarked(rows: &[Value]) -> bool {
    !rows.is_empty() && rows.iter().all(|row| !row["default_for_task"].is_string())
}

pub fn report_unmarked(module: &str) {
    static LOGGED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    if LOGGED
        .lock()
        .expect("Synapse default log")
        .insert(module.to_owned())
    {
        tracing::info!(%module, "ck-mc: the Synapse module does not mark default models");
    }
}

/// `models.catalog` diagnostics use a model family ID, not a serving lane ID.
pub fn model_family<'a>(lane: &'a str, backends: &[&str]) -> &'a str {
    lane.rsplit_once('-')
        .filter(|(_, suffix)| backends.contains(suffix))
        .map_or(lane, |(family, _)| family)
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// The reason a wanted model has no admitted lane.
pub enum Cause {
    /// No specific cause; carries a runnable lane's self-check state if known.
    General(Option<String>),
    NotInstalled,
    NoBackend(String),
}

/// Explain an answered listing with no admitted lane. Returns `General(None)`
/// on a refused or timed-out lookup, a deadline already passed, or a reply
/// without a recognizable entry for the model.
pub async fn diagnose<E>(
    request: impl Future<Output = Result<Value, E>>,
    deadline: Instant,
    model: &str,
    order: &[&str],
) -> Cause {
    explain(answered(request, deadline).await.as_ref(), model, order)
}

/// The catalog `request` brings by `deadline`, unless the lookup failed.
pub async fn answered<E>(
    request: impl Future<Output = Result<Value, E>>,
    deadline: Instant,
) -> Option<Value> {
    if Instant::now() >= deadline {
        return None;
    }
    let reply = tokio::time::timeout_at(deadline, request).await;
    reply.ok()?.ok()
}

/// [`diagnose`] for a catalog already read.
pub fn explain(reply: Option<&Value>, model: &str, order: &[&str]) -> Cause {
    reply
        .and_then(|reply| from_catalog(reply, model, order))
        .unwrap_or(Cause::General(None))
}

/// Why a task has no default lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MissingDefault {
    /// The default model for this computer, not downloaded yet.
    Download(String),
    Downloading(String),
    /// No model of the task runs on this computer.
    NothingRuns,
}

/// What the catalog of the models that run on this computer says about the
/// `task`'s default. A catalog row marks a default with `true`, where a row of
/// `models.list` names the task ([`default_row`]). `None` when the reply
/// explains nothing: an error, no default among the rows, or one that is
/// downloaded already.
pub fn missing_default(reply: &Value, task: &str) -> Option<MissingDefault> {
    let mut rows = models(reply)?
        .iter()
        .filter(|row| row["task"].as_str().is_none_or(|of| of == task) && runs(row))
        .peekable();
    if rows.peek().is_none() {
        return Some(MissingDefault::NothingRuns);
    }
    let default = rows.find(|row| row["default_for_task"] == true)?;
    let id = default["id"].as_str()?.to_owned();
    if default["download_job_id"].is_string() {
        Some(MissingDefault::Downloading(id))
    } else if default["install_state"] == "installed" {
        None
    } else {
        Some(MissingDefault::Download(id))
    }
}

/// Whether one of the model's backends runs on this computer.
fn runs(row: &Value) -> bool {
    row["backends"]
        .as_array()
        .is_none_or(|backends| backends.iter().any(|backend| backend["runnable"] == true))
}

/// The model rows of a `models.catalog` reply, unless it carries an error.
fn models(reply: &Value) -> Option<&Vec<Value>> {
    let body = reply.get("result").unwrap_or(reply);
    if reply.get("error").is_some() || body.get("error").is_some() {
        return None;
    }
    body["models"].as_array()
}

fn from_catalog(reply: &Value, model: &str, order: &[&str]) -> Option<Cause> {
    let entry = models(reply)?.iter().find(|entry| entry["id"] == model)?;
    match entry["install_state"].as_str()? {
        "not_installed" => return Some(Cause::NotInstalled),
        "installed" => {}
        _ => return None,
    }
    let rows = entry["backends"].as_array()?;
    let mut unavailable = Vec::new();
    let mut runnable = false;
    let mut self_check = None;
    for backend in order {
        let Some(row) = rows.iter().find(|row| row["backend"] == *backend) else {
            continue;
        };
        if row["runnable"].as_bool()? {
            runnable = true;
            if self_check.is_none() {
                self_check = row["self_check"]["state"].as_str().map(str::to_owned);
            }
        } else {
            let reason = row["reason"].as_str().unwrap_or("unknown");
            unavailable.push(format!("{backend}: {reason}"));
        }
    }
    Some(if runnable {
        Cause::General(self_check)
    } else {
        Cause::NoBackend(unavailable.join(", "))
    })
}

/// Compare the full reasons when deduplicating; only the log field is capped.
pub fn log_backends(reasons: &str) -> &str {
    reasons
        .char_indices()
        .nth(200)
        .map_or(reasons, |(end, _)| &reasons[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_not_installed_entry_takes_precedence_over_runnable_backends() {
        let sample: Value = serde_json::from_str(include_str!(
            "../../../mc-module/testdata/synapse-models-list-v1/macos-models-catalog.json"
        ))
        .unwrap();
        assert_eq!(
            from_catalog(
                &sample["response"],
                "qwen3-reranker-0.6b",
                &["ane", "metal", "cuda", "vulkan"]
            ),
            Some(Cause::NotInstalled),
        );
    }

    #[test]
    fn reported_backend_reasons_are_capped_at_two_hundred_characters() {
        let reason = format!("cuda: {}", "é".repeat(220));
        assert_eq!(log_backends(&reason), format!("cuda: {}", "é".repeat(194)));
        assert_eq!(log_backends("cuda: probe_failed"), "cuda: probe_failed");
    }
}
