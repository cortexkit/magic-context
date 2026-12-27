use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use cortexkit_restore::run::{Phase, RestoreRunReply};
use cortexkit_restore::What;
use serde_json::Value;

pub async fn unavailable(_run: String, _limit: Duration) -> Result<Value, &'static str> {
    Err("the module SDK cannot ask restore.run yet")
}

/// Ask after module registration with CortexKit, when an outbound connection
/// can be opened. Without a verified plan, keep all Fonsos.
pub async fn ask<E: std::fmt::Display, F: Future<Output = Result<Value, E>>>(
    run: Option<&str>,
    module: &str,
    request: impl FnOnce(String, Duration) -> F,
) -> BTreeSet<String> {
    let Some(run) = run else {
        return BTreeSet::new();
    };
    let limit = Duration::from_secs(10);
    match tokio::time::timeout(limit, request(run.to_owned(), limit)).await {
        Ok(Ok(reply)) => lost_fonsos(reply, run, module),
        Ok(Err(error)) => {
            tracing::warn!(%error, "ck-mc: the restore plan could not be requested; keeping all local Fonsos");
            BTreeSet::new()
        }
        Err(_) => {
            tracing::warn!(
                "ck-mc: the restore plan did not answer in ten seconds; keeping all local Fonsos"
            );
            BTreeSet::new()
        }
    }
}

fn lost_fonsos(reply: Value, run: &str, module: &str) -> BTreeSet<String> {
    // The shared restore crate cannot decode a plan with a deletion row
    // without IDs. Check for that case so we can log why all Fonsos stay.
    if reply["plan"]["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|module| module["lost_here"].as_array().into_iter().flatten())
        .any(|row| row["what"] == What::FONSOS && row["ids"].as_array().is_none_or(Vec::is_empty))
    {
        tracing::warn!(
            "ck-mc: the restore plan did not name every lost Fonso; keeping all local Fonsos"
        );
        return BTreeSet::new();
    }
    let reply = match RestoreRunReply::from_value(reply) {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(%error, "ck-mc: the restore plan could not be read; keeping all local Fonsos");
            return BTreeSet::new();
        }
    };
    // This also checks that the answer is about our run, and that it is running.
    let (plan, step) = match reply.verify_step_for(run, module) {
        Ok(verified) => verified,
        Err(error) => {
            tracing::warn!(%error, "ck-mc: the restore plan could not be read; keeping all local Fonsos");
            return BTreeSet::new();
        }
    };
    if step.phase != Phase::Start {
        return BTreeSet::new();
    }
    plan.modules
        .iter()
        .flat_map(|module| &module.lost_here)
        .filter(|row| row.what.as_str() == What::FONSOS)
        .flat_map(|row| row.ids.iter().cloned())
        .collect()
}
