//! Acknowledge ready installs as Magic Context, not as the user or a chat.
//! Entorhinal uses the module identity to decide which acknowledgements count.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use subc_client_rs::{
    async_trait, ModuleHandle, RestartSelfError, RESTART_SELF_DECLARATION_CHANGED,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::entorhinal_packs::{EntorhinalPacks, READ_DEADLINE};
use crate::bus::Bus;
use crate::client::{EntorhinalRefusal, RunnerClient};
use crate::context_db::ContextDb;
use crate::entorhinal_changes::{spawn_marker, MarkerTask, WatchState};
use crate::memory_profile::consumer::{self, HoldError, Package, Trim, KIND};
#[cfg(any(test, feature = "managed-settings"))]
use crate::memory_profile::installed_task_kinds;
use crate::memory_profile::{task_kinds, Loader};

const READ: &str = "catalog.install_generation";
const ACK: &str = "catalog.ack_activation";
const INSTALL_MARKER: &str = "catalog.install";
const STATUS_MARKER: &str = "catalog.status";
const RETRY: Duration = Duration::from_secs(3 * 60);

/// Keeps the background activation worker and its catalog watches alive.
#[must_use = "dropping this handle stops memory pack activation"]
pub struct ActivationTask {
    worker: JoinHandle<()>,
    _watches: [MarkerTask; 2],
    #[cfg(test)]
    install_watch: Arc<WatchState>,
}

#[cfg(test)]
impl ActivationTask {
    pub(crate) async fn install_marker_processed(&self) {
        self.install_watch.observed.notified().await;
    }
}

impl Drop for ActivationTask {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

/// The CortexKit service, which takes the settings schema only when ck-mc
/// starts.
#[async_trait]
pub(crate) trait Restart: Send + Sync {
    /// Ask for a planned restart. `false` means that the service is too old.
    async fn restart(&self) -> Result<bool, RestartSelfError>;
}

#[async_trait]
impl Restart for ModuleHandle {
    async fn restart(&self) -> Result<bool, RestartSelfError> {
        self.restart_self(RESTART_SELF_DECLARATION_CHANGED).await
    }
}

pub(crate) fn spawn<C: RunnerClient>(
    client: Arc<C>,
    loader: Arc<Loader>,
    wake: Arc<Notify>,
    bus: Arc<Bus>,
    db: Option<Arc<ContextDb>>,
    service: Option<Arc<dyn Restart>>,
    refresh_live_projects: impl Fn() + Send + Sync + 'static,
) -> ActivationTask {
    let install_watch = Arc::new(WatchState::for_marker_revision(
        "live project packs and ready memory pack installations are checked again",
    ));
    let install = spawn_marker(
        Arc::clone(&bus),
        Arc::clone(&install_watch),
        INSTALL_MARKER,
        {
            let wake = Arc::clone(&wake);
            move || {
                // Activation itself advances the install marker, not the registry
                // marker. Re-read project records once Entorhinal can serve the pack.
                refresh_live_projects();
                wake.notify_one();
            }
        },
    );
    let status = spawn_marker(
        bus,
        Arc::new(WatchState::for_marker_revision(
            "ready memory pack installations are checked again",
        )),
        STATUS_MARKER,
        {
            let wake = Arc::clone(&wake);
            move || wake.notify_one()
        },
    );
    let worker = tokio::spawn(async move {
        let mut state = State::default();
        let source = Arc::new(EntorhinalPacks::new(Arc::clone(&client)));
        loop {
            let mut retry = state
                .poll(client.as_ref(), &loader, &source, db.as_deref())
                .await;
            retry |= state.ask_for_restart(service.as_deref()).await;
            if retry {
                tokio::select! {
                    () = wake.notified() => {},
                    () = tokio::time::sleep(RETRY) => {},
                }
            } else {
                wake.notified().await;
            }
        }
    });
    ActivationTask {
        worker,
        _watches: [install, status],
        #[cfg(test)]
        install_watch,
    }
}

#[derive(Deserialize)]
struct Generation {
    generation_id: String,
    state: String,
    target: String,
    closure: Vec<Package>,
}

#[derive(Deserialize)]
struct Snapshot {
    active: Option<Generation>,
    ready: Vec<Generation>,
}

#[derive(Deserialize)]
struct Acknowledged {
    generation: Generation,
}

#[derive(Debug)]
enum CallError {
    NoReply,
    InvalidReply,
    Refused(EntorhinalRefusal),
}

impl CallError {
    fn code(&self) -> &str {
        match self {
            Self::NoReply => "not_answering",
            Self::InvalidReply => "invalid_reply",
            Self::Refused(refusal) => &refusal.code,
        }
    }
}

async fn call<T: DeserializeOwned>(
    client: &impl RunnerClient,
    method: &str,
    params: Value,
) -> Result<T, CallError> {
    let request = json!({"method": method, "params": params});
    let bytes = match tokio::time::timeout(
        READ_DEADLINE,
        client.catalog_call(request.to_string().into_bytes()),
    )
    .await
    {
        Ok(Some(Ok(bytes))) => bytes,
        Ok(Some(Err(refusal))) => return Err(CallError::Refused(refusal)),
        _ => return Err(CallError::NoReply),
    };
    let mut reply = crate::strict_json::from_slice(&bytes).map_err(|_| CallError::InvalidReply)?;
    if reply.get("code").is_some() {
        return Err(CallError::InvalidReply);
    }
    let result = reply
        .as_object_mut()
        .and_then(|object| object.remove("result"))
        .ok_or(CallError::InvalidReply)?;
    serde_json::from_value(result).map_err(|_| CallError::InvalidReply)
}

async fn read(client: &impl RunnerClient) -> Result<Snapshot, CallError> {
    let snapshot: Snapshot = call(client, READ, json!({})).await?;
    if snapshot
        .ready
        .iter()
        .any(|g| g.target != "install" || g.state != "ready")
        || snapshot.active.as_ref().is_some_and(|g| {
            g.target != "install" || !matches!(g.state.as_str(), "active" | "degraded")
        })
    {
        return Err(CallError::InvalidReply);
    }
    Ok(snapshot)
}

/// A fresh read of what this computer is using, not what is selected or ready.
pub(crate) async fn active_packages(client: &impl RunnerClient) -> Option<Vec<Package>> {
    let snapshot = read(client).await.ok()?;
    Some(
        snapshot
            .active
            .map(|generation| generation.closure)
            .unwrap_or_default(),
    )
}

#[derive(Default)]
struct Progress {
    done: bool,
    warned: BTreeSet<(Option<String>, String)>,
}

impl Progress {
    fn warn(&mut self, generation: &str, package: Option<String>, reason: String) {
        if self.warned.insert((package.clone(), reason.clone())) {
            tracing::warn!(target: "mc_module::memory_profile::activation", %generation, package = package.as_deref(), %reason, "ck-mc: memory pack: install generation cannot be held; not acknowledging");
        }
    }
}

#[derive(Default)]
struct State {
    ready: BTreeMap<String, Progress>,
    /// The install accepted last changed which nightly tasks have settings.
    restart_due: bool,
}

impl State {
    /// Return whether to retry on a timer as well as a marker. A failed
    /// read may have missed a ready generation, including on startup.
    async fn poll<C: RunnerClient>(
        &mut self,
        client: &C,
        loader: &Arc<Loader>,
        source: &Arc<EntorhinalPacks<C>>,
        db: Option<&ContextDb>,
    ) -> bool {
        let snapshot = match read(client).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::debug!(
                    target: "mc_module::memory_profile::activation",
                    code = error.code(),
                    "ck-mc: memory pack: install generation read failed"
                );
                return true;
            }
        };
        self.ready
            .retain(|id, _| snapshot.ready.iter().any(|g| &g.generation_id == id));
        let mut retry = false;
        for generation in snapshot.ready {
            let id = generation.generation_id;
            let progress = self.ready.entry(id.clone()).or_default();
            if progress.done {
                continue;
            }
            let empty = generation.closure.is_empty();
            let packages: Vec<_> = generation
                .closure
                .into_iter()
                .filter(|p| p.pin.kind == KIND)
                .collect();
            if !empty && packages.is_empty() {
                continue;
            }
            let _trim = Trim(loader);
            // An empty filtered closure can be a removal that still needs
            // this consumer's ack. Entorhinal checks the caller's ack row
            // before it records anything, and refuses unrelated consumers.
            let held = if empty {
                Vec::new()
            } else {
                match consumer::hold_all(loader, source.clone(), &packages).await {
                    Ok(held) => held,
                    Err(error) => {
                        match error {
                            HoldError::Request(refusal) => {
                                progress.warn(&id, None, refusal.message)
                            }
                            HoldError::Packs(refusals) => {
                                for refusal in refusals {
                                    progress.warn(&id, Some(refusal.package), refusal.reason);
                                }
                            }
                        }
                        retry = true;
                        continue;
                    }
                }
            };
            let reply =
                call::<Acknowledged>(client, ACK, json!({"target": "install", "generation": id}))
                    .await;
            let outcome = ack_outcome(client, &id, empty, reply).await;
            if outcome == AckOutcome::Accepted {
                if let Some(db) = db {
                    record_task_kinds(db, &id, &consumer::task_kinds(&held));
                    self.restart_due = settings_name_other_tasks(db);
                }
            }
            progress.done = outcome != AckOutcome::Retry;
            retry |= !matches!(outcome, AckOutcome::Done | AckOutcome::Accepted);
        }
        retry
    }

    /// Ask for the restart after which Settings shows the installed tasks.
    /// Returns whether to ask again on the timer.
    async fn ask_for_restart(&mut self, service: Option<&dyn Restart>) -> bool {
        let Some(service) = service.filter(|_| self.restart_due) else {
            return false;
        };
        match service.restart().await {
            Ok(true) => {
                tracing::info!(target: "mc_module::memory_profile::activation", "ck-mc: memory pack: the installed nightly tasks changed; restarting so that Settings shows them");
            }
            // An old service, or one that won't restart this process: it is
            // about to end, or wasn't started by the service.
            Ok(false) => {
                tracing::info!(target: "mc_module::memory_profile::activation", "ck-mc: memory pack: the installed nightly tasks changed; Settings shows them from the next start on");
            }
            Err(RestartSelfError::Refused(refusal)) => {
                tracing::info!(target: "mc_module::memory_profile::activation", code = %refusal.code, "ck-mc: memory pack: the restart after a change of the nightly tasks was refused; Settings shows them from the next start on");
            }
            Err(error) => {
                tracing::debug!(target: "mc_module::memory_profile::activation", %error, "ck-mc: memory pack: the restart after a change of the nightly tasks was not confirmed; asking again");
                return true;
            }
        }
        self.restart_due = false;
        false
    }
}

#[derive(PartialEq, Eq)]
enum AckOutcome {
    /// Entorhinal took this acknowledgement: the install is what this
    /// computer uses from now on.
    Accepted,
    Done,
    ReplacedByReady,
    Retry,
}

/// Whether Settings names other nightly tasks than the installed packs declare
/// now. A build that reads its settings from files declares no settings to the
/// service, so a restart would change nothing there.
fn settings_name_other_tasks(db: &ContextDb) -> bool {
    #[cfg(any(test, feature = "managed-settings"))]
    return crate::config::review::names_other_tasks(&installed_task_kinds(db));
    #[cfg(not(any(test, feature = "managed-settings")))]
    {
        let _ = db;
        false
    }
}

/// Record the task kinds of the install Entorhinal just accepted, which the
/// settings schema lists from the next start on. A failed write keeps the
/// record before it; the tasks themselves run either way.
fn record_task_kinds(db: &ContextDb, generation: &str, kinds: &BTreeSet<String>) {
    if let Err(error) = db.with_connection(|conn| task_kinds::record(conn, kinds)) {
        tracing::warn!(target: "mc_module::memory_profile::activation", %generation, %error, "ck-mc: memory pack: the installed task kinds could not be recorded; settings keep the list recorded before");
    }
}

async fn ack_outcome(
    client: &impl RunnerClient,
    generation: &str,
    empty: bool,
    reply: Result<Acknowledged, CallError>,
) -> AckOutcome {
    match reply {
        Ok(reply)
            if reply.generation.generation_id == generation
                && reply.generation.target == "install"
                && matches!(
                    reply.generation.state.as_str(),
                    "ready" | "active" | "degraded"
                ) =>
        {
            tracing::info!(target: "mc_module::memory_profile::activation", %generation, outcome = %reply.generation.state, "ck-mc: memory pack: install acknowledgement accepted");
            AckOutcome::Accepted
        }
        Err(CallError::Refused(refusal))
            if matches!(refusal.code.as_str(), "invalid_transition" | "plan_stale") =>
        {
            let (outcome, next) = match read(client).await {
                Ok(snapshot) if !snapshot.ready.iter().any(|g| g.generation_id == generation) => {
                    let outcome = if snapshot
                        .active
                        .as_ref()
                        .is_some_and(|g| g.generation_id == generation)
                    {
                        "already_active"
                    } else {
                        "replaced"
                    };
                    let next = if snapshot.ready.is_empty() {
                        AckOutcome::Done
                    } else {
                        AckOutcome::ReplacedByReady
                    };
                    (outcome, next)
                }
                Ok(_) => ("still_ready", AckOutcome::Retry),
                Err(_) => ("unconfirmed", AckOutcome::Retry),
            };
            tracing::info!(target: "mc_module::memory_profile::activation", %generation, %outcome, code = %refusal.code, "ck-mc: memory pack: install acknowledgement was stale");
            next
        }
        // Asked only in case the installation removes a memory pack; it doesn't.
        Err(CallError::Refused(refusal)) if empty && refusal.code == "caller_forbidden" => {
            tracing::debug!(target: "mc_module::memory_profile::activation", %generation, "ck-mc: memory pack: the installation neither brings nor removes one");
            AckOutcome::Done
        }
        Err(CallError::Refused(refusal)) => {
            let detail = refusal.detail.as_ref();
            tracing::info!(target: "mc_module::memory_profile::activation", %generation, code = %refusal.code, name = detail.and_then(|d| d["name"].as_str()), version = detail.and_then(|d| d["version"].as_str()), reason = detail.and_then(|d| d["reason"].as_str()), "ck-mc: memory pack: install acknowledgement refused");
            if matches!(
                refusal.code.as_str(),
                "activation_blocked" | "caller_forbidden"
            ) {
                AckOutcome::Done
            } else {
                AckOutcome::Retry
            }
        }
        other => {
            let code = other.err().unwrap_or(CallError::InvalidReply);
            tracing::info!(target: "mc_module::memory_profile::activation", %generation, code = code.code(), "ck-mc: memory pack: install acknowledgement not confirmed");
            AckOutcome::Retry
        }
    }
}

#[cfg(test)]
#[path = "activation_tests.rs"]
mod tests;
