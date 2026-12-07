//! Explain why a successful `models.list` has no admitted lane, using the
//! same module's `models.catalog`.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use tokio::time::Instant;

/// A task default names one lane, not a model family or a backend preference.
pub(crate) fn default_row<'a>(rows: &'a [Value], task: &str) -> Option<&'a Value> {
    let mut defaults = rows.iter().filter(|row| row["default_for_task"] == task);
    let row = defaults.next()?;
    defaults.next().is_none().then_some(row)
}

/// An empty catalog does not say whether the engine supports default marks.
pub(crate) fn unmarked(rows: &[Value]) -> bool {
    !rows.is_empty() && rows.iter().all(|row| !row["default_for_task"].is_string())
}

pub(crate) fn report_unmarked(module: &str) {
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
pub(crate) fn model_family<'a>(lane: &'a str, backends: &[&str]) -> &'a str {
    lane.rsplit_once('-')
        .filter(|(_, suffix)| backends.contains(suffix))
        .map_or(lane, |(family, _)| family)
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// The reason a wanted model has no admitted lane.
pub(crate) enum Cause {
    /// No specific cause; carries a runnable lane's self-check state if known.
    General(Option<String>),
    NotInstalled,
    NoBackend(String),
}

/// Explain an answered listing with no admitted lane. Returns `General(None)`
/// on a refused or timed-out lookup, a deadline already passed, or a reply
/// without a recognizable entry for the model.
pub(crate) async fn diagnose<E>(
    request: impl Future<Output = Result<Value, E>>,
    deadline: Instant,
    model: &str,
    order: &[&str],
) -> Cause {
    if Instant::now() < deadline {
        if let Ok(Ok(reply)) = tokio::time::timeout_at(deadline, request).await {
            if let Some(cause) = from_catalog(&reply, model, order) {
                return cause;
            }
        }
    }
    Cause::General(None)
}

fn from_catalog(reply: &Value, model: &str, order: &[&str]) -> Option<Cause> {
    let body = reply.get("result").unwrap_or(reply);
    if reply.get("error").is_some() || body.get("error").is_some() {
        return None;
    }
    let entry = body["models"]
        .as_array()?
        .iter()
        .find(|entry| entry["id"] == model)?;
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
pub(crate) fn log_backends(reasons: &str) -> &str {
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
            "../../testdata/synapse-models-list-v1/macos-models-catalog.json"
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
