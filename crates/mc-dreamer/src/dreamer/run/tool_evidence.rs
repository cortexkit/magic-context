//! Ground a primer answer in the runner's record, not in how many model
//! steps the investigation took. A failed or refused call can take a step
//! and leave a stored result without providing any evidence.

use std::sync::atomic::{AtomicBool, Ordering};

use cortexkit_role_llm_runner::tool_calls::{outcomes, ToolCallsPage, ToolCallsRequest};
use tokio::time::{timeout_at, Duration, Instant};

use crate::client::{Child, RunnerClient};

const MAX_PAGES: usize = 20;
const PAGE_SIZE: u64 = 100;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
static WARNED_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

fn page_has_evidence(page: &ToolCallsPage) -> bool {
    // Success means the runner got a non-error result, including an image.
    // Size is optional metadata; even a refusal can have a stored size.
    page.calls
        .iter()
        .any(|call| call.outcome == outcomes::SUCCEEDED)
}

pub(super) async fn confirmed(
    client: &impl RunnerClient,
    child: &Child,
    run_id: &str,
    deadline: Instant,
) -> bool {
    let deadline = deadline.min(Instant::now() + LOOKUP_TIMEOUT);
    let reason = match timeout_at(deadline, investigate(client, child, run_id)).await {
        Ok(Ok(())) => return true,
        Ok(Err(reason)) => reason,
        Err(_) => "tool_calls_failed",
    };
    if reason != "tool_calls_unavailable" || !WARNED_UNAVAILABLE.swap(true, Ordering::Relaxed) {
        tracing::warn!(target: "mc_module::dreamer::run::tool_evidence", %reason, "ck-mc: dreamer: primer refresh has no confirmed tool result");
    }
    false
}

async fn investigate(
    client: &impl RunnerClient,
    child: &Child,
    run_id: &str,
) -> Result<(), &'static str> {
    if !client.child_tool_calls_available(child).await {
        return Err("tool_calls_unavailable");
    }

    let mut request = ToolCallsRequest::new(run_id);
    request.limit = Some(PAGE_SIZE);
    for _ in 0..MAX_PAGES {
        let page = client
            .child_tool_calls(child, request.clone())
            .await
            .map_err(|error| {
                if error.code.is_some() && !error.outcome_unknown {
                    "tool_calls_refused"
                } else {
                    "tool_calls_failed"
                }
            })?;
        if page.run_id != run_id {
            return Err("tool_calls_failed");
        }
        if page_has_evidence(&page) {
            return Ok(());
        }
        let Some(cursor) = page.next else {
            break;
        };
        request.after = Some(cursor);
    }
    Err("no_tool_result")
}

#[cfg(test)]
#[path = "tool_evidence_tests.rs"]
mod tests;
