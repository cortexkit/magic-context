use std::{collections::BTreeSet, future::Future, time::Duration};

use cortexkit_role_tool_provider::PROVIDES;
use subc_client_rs::CatalogEntry;
use subc_control::CatalogState;
use subc_protocol::manifest::ProviderRole;
use tokio::time::{interval_at, sleep, timeout_at, Instant, MissedTickBehavior};

use crate::client::{ClientError, RunnerClient};
use mc_ports::runner_capabilities::ready_participants;

const POLL: Duration = Duration::from_secs(2);
const LIMIT: Duration = Duration::from_secs(120);
/// How a provider refuses a confined reader while the store that holds its
/// confinement rules is still opening. It ends by itself, and the daemon
/// lists the provider as running meanwhile, so [`retry`] wouldn't wait for it.
const CONFINE_UNAVAILABLE: &str = "confine_policy_unavailable";

/// Repeat the same request while the provider can't confine yet. Any other
/// answer, and the refusal left when the time is up, is the caller's.
pub(super) async fn for_confinement<T, F>(
    deadline: Option<Instant>,
    mut ask: impl FnMut() -> F,
) -> Result<T, ClientError>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let limit = Instant::now() + LIMIT;
    let end = deadline.map_or(limit, |deadline| deadline.min(limit));
    loop {
        match ask().await {
            Err(error)
                if error.code.as_deref() == Some(CONFINE_UNAVAILABLE)
                    && Instant::now() + POLL < end =>
            {
                sleep(POLL).await;
            }
            answer => return answer,
        }
    }
}

/// A state check is only a reason to wait. Every retry still selects from
/// providers that the daemon says are both ready and nonce-verified.
pub(super) async fn retry<C, T, F>(
    client: &C,
    target: Option<&str>,
    deadline: Option<Instant>,
    original_error: String,
    mut select: impl FnMut(Vec<String>) -> F,
) -> Result<T, String>
where
    C: RunnerClient,
    F: Future<Output = Option<T>>,
{
    let start = Instant::now();
    let end = deadline.map_or(start + LIMIT, |deadline| deadline.min(start + LIMIT));
    let Ok(Ok(catalog)) = timeout_at(end, client.tool_provider_catalog()).await else {
        return Err(original_error);
    };
    let modules = catalog
        .iter()
        .filter(|entry| in_transition(entry, target))
        .map(|entry| entry.module_id.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    if modules.is_empty() || Instant::now() >= end {
        return Err(original_error);
    }
    tracing::info!(target: "mc_module::dreamer::plan::provider_wait", %modules, "ck-mc: dreamer: waiting for tool providers to start or restart");
    let mut polls = interval_at(Instant::now() + POLL, POLL);
    polls.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let retry = timeout_at(end, async {
        loop {
            polls.tick().await;
            if Instant::now() >= end {
                break (None, "timed_out");
            }
            // An unreadable reply does not show that a provider stopped.
            let Ok(entries) = client.tool_provider_catalog().await else {
                continue;
            };
            if let Some(selected) = select(ready_participants(&entries, PROVIDES)).await {
                break (Some(selected), "ready");
            }
            if !entries.iter().any(|entry| in_transition(entry, target)) {
                break (None, "no_longer_starting_or_restarting");
            }
        }
    })
    .await;
    let (selected, outcome) = retry.unwrap_or((None, "timed_out"));
    let waited_s = start.elapsed().as_secs();
    tracing::info!(
        target: "mc_module::dreamer::plan::provider_wait",
        %modules,
        outcome,
        waited_s,
        "ck-mc: dreamer: finished waiting for tool providers"
    );
    selected.ok_or_else(|| {
        format!("{original_error} after waiting {waited_s} s for {modules} to finish restarting")
    })
}

fn in_transition(entry: &CatalogEntry, target: Option<&str>) -> bool {
    if !matches!(
        entry.state,
        Some(CatalogState::Starting | CatalogState::Restarting)
    ) {
        return false;
    }
    if let Some(target) = target {
        return entry.module_id == target;
    }
    entry.module_id != crate::MODULE_ID
        && (entry
            .capabilities
            .as_ref()
            .is_some_and(|claims| claims.provides.iter().any(|claim| claim == PROVIDES))
            || entry
                .roles
                .iter()
                .any(|role| matches!(role, ProviderRole::ToolProvider { .. })))
}
