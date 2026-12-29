//! Optional runner features are discovered on the session's runner route. A
//! missing or unreadable declaration keeps older runners usable.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::time::{Duration, Instant};

use crate::client::ClientError;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_llm_runner::session_retention::{Keep, RetentionPolicy};

/// The ids of the modules in `catalog` that claim `capability` and would
/// answer a route now: `ready`, which is the condition the daemon checks
/// before it opens a route to a module, and `nonce_verified`, so the module
/// is the one the daemon launched under that id and not another process
/// using its name. A module that is stopped or not yet reconnected is not
/// in the catalog at all.
pub fn ready_participants(
    catalog: &[subc_client_rs::CatalogEntry],
    capability: &str,
) -> Vec<String> {
    let mut ids: Vec<String> = catalog
        .iter()
        .filter(|entry| {
            entry.ready
                && entry.nonce_verified
                && entry
                    .capabilities
                    .as_ref()
                    .is_some_and(|claims| claims.provides.iter().any(|claim| claim == capability))
        })
        .map(|entry| entry.module_id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// A runner's discovered features, with the time of the failure when
/// discovery failed and the features are only a stand-in.
type Discovered = (Features, Option<Instant>);
type Declaration = (u64, Arc<OnceCell<Discovered>>);

/// How long a failed discovery stands in for "declares nothing" before the
/// runner is asked again. An older runner refuses every describe, so the
/// failure is kept rather than repeated on each call. But a new Setup is the
/// only other thing that clears it, and none arrives during a night of
/// maintenance: without this limit one transient error would switch plans and
/// caching off for every child session until morning.
const FAILED_DISCOVERY_RETRY: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
struct Features {
    capabilities: HashSet<String>,
    capabilities_readable: bool,
    delivery_order_modes: HashSet<String>,
    /// The describe carries a `delivery_order_modes` list, which narrows the
    /// list modes `delivery_order` declares to the ones it names.
    delivery_order_modes_listed: bool,
    /// `session_retention.max_days` from the describe, when it is readable.
    retention_max_days: Option<u32>,
}

/// What a runner declaring the `session_retention` group lets the send that
/// creates a child ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionRetention {
    /// The most days a policy may keep a session, when the runner states a
    /// usable limit. The contract requires one with the group; a declaration
    /// without it still gets a policy, unfitted, because a runner declaring
    /// the group expects one on every send that creates a session.
    pub max_days: Option<u32>,
}

impl SessionRetention {
    /// A policy keeping the session `days` days after its last activity, or
    /// the runner's maximum when that is shorter: a longer keep is refused.
    /// Nothing is archived, backed up or dumped; the transcript only has to
    /// stay readable for that long.
    pub fn keep_for(self, days: u32) -> RetentionPolicy {
        let days = self.max_days.map_or(days, |max| days.min(max));
        RetentionPolicy::new(Keep::days(days), 0, false, false)
    }

    /// A policy for a session nobody reads after its run: the runner deletes
    /// it once released, or once its hold for unreleased sessions ends.
    pub fn keep_none(self) -> RetentionPolicy {
        RetentionPolicy::new(Keep::none(), 0, false, false)
    }
}

/// Who a declaration speaks for: a runner can host several harnesses, and
/// they differ in what they can do. OpenCode takes a system note that later
/// requests drop again; Antigravity takes no system note at all.
pub fn declarer(chat: &SessionRef) -> String {
    format!("{}/{}", chat.runner, chat.harness)
}

/// In-memory declarations by [`declarer`], shared by the chats and summaries
/// that use the same consumer connection. Negative answers are cached too, to avoid repeated
/// discovery calls and warnings on older runners; a failed discovery is
/// cached only for [`FAILED_DISCOVERY_RETRY`].
#[derive(Default)]
pub struct RunnerCapabilities {
    runners: Mutex<HashMap<String, Declaration>>,
}

impl RunnerCapabilities {
    pub async fn billing_owner(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Option<bool> {
        let (features, failed_at) = self.discovery(runner, connection_epoch, describe).await;
        failed_at
            .is_none()
            .then(|| features.capabilities.contains("billing_owner"))
    }

    /// A new Setup may follow a runner restart or upgrade even when the
    /// consumer connection stayed open, so its previous declarations expire,
    /// those of all its harnesses.
    pub fn forget(&self, runner: &str) {
        self.runners
            .lock()
            .expect("runner capabilities")
            .retain(|declarer, _| {
                declarer
                    .strip_prefix(runner)
                    .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('/'))
            });
    }

    /// Read only the feature names ck-mc needs, without validating the entire
    /// describe. Unknown capability groups and delivery modes must not disable
    /// unrelated features such as notice_keep (automatic notice reclaim).
    pub async fn cache_policy(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains("cache_policy")
    }

    pub async fn notice_keep(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        let declared = self.declared(runner, connection_epoch, describe).await;
        // The runner contract requires message_marks alongside notice_keep.
        declared.capabilities.contains("notice_keep")
            && declared.capabilities.contains("message_marks")
    }

    pub async fn session_class(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::SESSION_CLASS)
    }

    /// A send can ask that its run ends at a spending limit instead of
    /// waiting for the person.
    pub async fn on_spend_limit(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::ON_SPEND_LIMIT)
    }

    pub async fn decision_accounts_only(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Option<bool> {
        let features = self.declared(runner, connection_epoch, describe).await;
        features.capabilities_readable.then(|| {
            features
                .capabilities
                .contains(cortexkit_role_llm_runner::capabilities::DECISION_ACCOUNTS_ONLY)
        })
    }

    pub async fn temperature(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::TEMPERATURE)
    }

    /// A child created with a fetch plan (tools from providers, system text
    /// from a provider) needs a runner declaring `plans`.
    pub async fn plans(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::PLANS)
    }

    /// `run.cancel` is served only by a runner declaring the `run_cancel`
    /// group.
    pub async fn run_cancel(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::RUN_CANCEL)
    }

    pub async fn run_tool_calls(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::RUN_TOOL_CALLS)
    }

    pub async fn retract(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::RETRACT)
    }

    /// `Some` only for a runner declaring the `session_retention` group. Any
    /// other runner refuses a `retention_policy` member, so it is sent
    /// nothing new.
    pub async fn session_retention(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Option<SessionRetention> {
        let declared = self.declared(runner, connection_epoch, describe).await;
        declared
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::SESSION_RETENTION)
            .then_some(SessionRetention {
                max_days: declared.retention_max_days,
            })
    }

    /// Clearing system notes are opt-in, never implied by delivery_order.
    pub async fn turn_system_cleared(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> bool {
        self.declared(runner, connection_epoch, describe)
            .await
            .delivery_order_modes
            .contains("turn_system_cleared")
    }

    pub async fn send_status(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Option<bool> {
        let (declared, failed_at) = self.discovery(runner, connection_epoch, describe).await;
        failed_at.is_none().then(|| {
            declared
                .capabilities
                .contains(cortexkit_role_llm_runner::capabilities::SEND_STATUS)
        })
    }

    /// The delivery order of a clock note (see [`crate::clock_note`]), or
    /// `None` when the runner does not declare `template_datetime` and so
    /// gets no note. `turn_system` is listed first when the runner declares
    /// it: `delivery_order` declares it unless a `delivery_order_modes` list
    /// leaves it out.
    pub async fn clock_note_delivery(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Option<Vec<cortexkit_role_llm_runner::delivery_order::Mode>> {
        let declared = self.declared(runner, connection_epoch, describe).await;
        if !declared
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::TEMPLATE_DATETIME)
        {
            return None;
        }
        let turn_system = declared
            .capabilities
            .contains(cortexkit_role_llm_runner::capabilities::DELIVERY_ORDER)
            && (!declared.delivery_order_modes_listed
                || declared.delivery_order_modes.contains("turn_system"));
        Some(crate::clock_note::delivery(turn_system))
    }

    async fn declared(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Features {
        self.discovery(runner, connection_epoch, describe).await.0
    }

    async fn discovery(
        &self,
        runner: &str,
        connection_epoch: u64,
        describe: impl Future<Output = Result<Value, ClientError>>,
    ) -> Discovered {
        let cell = {
            let mut runners = self.runners.lock().expect("runner capabilities");
            let declaration = runners
                .entry(runner.to_owned())
                .or_insert_with(|| (connection_epoch, Arc::new(OnceCell::new())));
            if declaration.0 != connection_epoch {
                *declaration = (connection_epoch, Arc::new(OnceCell::new()));
            }
            let failure_expired = declaration
                .1
                .get()
                .and_then(|(_, failed_at)| *failed_at)
                .is_some_and(|failed_at| failed_at.elapsed() >= FAILED_DISCOVERY_RETRY);
            if failure_expired {
                declaration.1 = Arc::new(OnceCell::new());
            }
            Arc::clone(&declaration.1)
        };
        cell
            .get_or_init(|| async {
                match describe.await {
                    Ok(value) => {
                        let names = |field: &str| {
                            value[field]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|name| name.as_str().map(str::to_owned))
                                .collect()
                        };
                        let declared = Features {
                            capabilities: names("capabilities"),
                            capabilities_readable: readable_capabilities(&value),
                            delivery_order_modes: names("delivery_order_modes"),
                            delivery_order_modes_listed: value["delivery_order_modes"]
                                .is_array(),
                            // The contract's limits start at one day, so a
                            // zero can't be fitted to and counts as unstated.
                            retention_max_days: value["session_retention"]["max_days"]
                                .as_u64()
                                .filter(|days| *days > 0)
                                .map(|days| u32::try_from(days).unwrap_or(u32::MAX)),
                        };
                        if !declared.capabilities.contains("cache_policy") {
                            tracing::info!(target: "mc_module::runner_capabilities", runner, "summarizer cache omitted: runner does not declare cache_policy");
                        }
                        let unreadable = (!declared.capabilities_readable).then(Instant::now);
                        (declared, unreadable)
                    }
                    Err(error) => {
                        tracing::warn!(target: "mc_module::runner_capabilities", runner, reason = %error.message, "summarizer cache omitted: runner discovery failed");
                        (Features::default(), Some(Instant::now()))
                    }
                }
            })
            .await
            .clone()
    }
}

pub(crate) fn readable_capabilities(value: &Value) -> bool {
    value.is_object()
        && value.get("capabilities").is_none_or(|groups| {
            groups
                .as_array()
                .is_some_and(|groups| groups.iter().all(Value::is_string))
        })
}

#[cfg(test)]
#[path = "runner_capabilities_tests.rs"]
mod tests;
