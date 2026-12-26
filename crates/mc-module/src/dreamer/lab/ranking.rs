use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::client::RunnerClient;
use crate::search::lab::PreparedHistory;
use crate::search::rerank::{self, Pinned, Reranker, Skipped};

type SynapseFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
type SynapseCall =
    dyn Fn(SessionRef, String, &'static str, Value, Duration) -> SynapseFuture + Send + Sync;

const LAB_SCORE_LIMIT: Duration = Duration::from_secs(5);
const LAB_QUEUE_LIMIT: Duration = Duration::from_secs(3);

fn timeout() -> Skipped {
    Skipped("timeout".into())
}

pub(super) struct Runtime {
    settings: Reranker,
    synapse: Option<Box<SynapseCall>>,
    session: Mutex<Option<SessionRef>>,
    calls: AtomicU64,
    failures: AtomicU64,
    pin_failures: AtomicU64,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            settings: Reranker::Off,
            synapse: None,
            session: Mutex::default(),
            calls: AtomicU64::default(),
            failures: AtomicU64::default(),
            pin_failures: AtomicU64::default(),
        }
    }
}

impl Runtime {
    #[cfg(test)]
    pub(super) fn scripted(module: &str, call: Box<SynapseCall>) -> Self {
        Self {
            settings: Reranker::Synapse(module.to_owned()),
            synapse: Some(call),
            ..Self::default()
        }
    }

    pub(super) fn new(client: Arc<impl RunnerClient>, settings: Reranker) -> Self {
        let synapse: Box<SynapseCall> = Box::new(move |session, module, method, input, timeout| {
            let client = client.clone();
            Box::pin(async move {
                client
                    .synapse_lab_call(&session, &module, method, input, timeout)
                    .await
            })
        });
        Self {
            settings,
            synapse: Some(synapse),
            ..Self::default()
        }
    }

    pub(super) fn bind(&self, child: &SessionRef) {
        if matches!(self.settings, Reranker::Synapse(_)) {
            *self.session.lock().expect("lab rerank session") = Some(child.clone());
        }
    }

    pub(super) fn report(&self, enabled: bool) -> Value {
        json!({"configured":self.settings != Reranker::Off, "enabled":enabled && self.settings != Reranker::Off,
            "calls":self.calls.load(Ordering::Relaxed), "failures":self.failures.load(Ordering::Relaxed),
            "pin_failures":self.pin_failures.load(Ordering::Relaxed)})
    }

    pub(super) async fn prepare(
        &self,
        query: &str,
        deadline: Instant,
    ) -> Result<Scorer<'_>, Skipped> {
        if !rerank::is_prose_query(query) {
            return Err(Skipped("not_prose".into()));
        }
        let pinned = match &self.settings {
            Reranker::Off => return Err(Skipped("not_configured".into())),
            Reranker::Remote(_) => None,
            Reranker::Synapse(module) => {
                let call = self
                    .synapse
                    .as_ref()
                    .ok_or_else(|| Skipped("missing_synapse".into()))?;
                let session = self
                    .session
                    .lock()
                    .expect("lab rerank session")
                    .clone()
                    .ok_or_else(|| Skipped("not_bound".into()))?;
                let pin_deadline = deadline.min(Instant::now() + rerank::SYNAPSE_DEADLINE);
                // The listing and, when no lane is admitted, the cause lookup
                // share this one deadline: each call gets what is left of it.
                let result = rerank::pin_synapse(module, pin_deadline, |method| {
                    let session = session.clone();
                    async move {
                        let left = pin_deadline.saturating_duration_since(Instant::now());
                        tokio::time::timeout_at(
                            pin_deadline,
                            call(session, module.clone(), method, json!({}), left),
                        )
                        .await
                        .unwrap_or_else(|_| Err(timeout().0))
                    }
                })
                .await;
                match result {
                    Ok(pin) => Some((session, pin)),
                    Err(failure) => {
                        self.pin_failures.fetch_add(1, Ordering::Relaxed);
                        failure.log(module);
                        // The search log names why no group was scored.
                        return Err(match failure {
                            rerank::PinFailure::Unadmitted => Skipped("no_admitted_lane".into()),
                            rerank::PinFailure::Failed(skipped) => skipped,
                        });
                    }
                }
            }
        };
        Ok(Scorer {
            runtime: self,
            pinned,
        })
    }
}

pub(super) struct Scorer<'a> {
    runtime: &'a Runtime,
    pinned: Option<(SessionRef, Pinned)>,
}

impl Scorer<'_> {
    pub(super) fn pool(&self) -> usize {
        self.runtime.settings.pool()
    }

    pub(super) async fn apply(
        &self,
        query: &str,
        prepared: &mut PreparedHistory,
        deadline: Instant,
    ) -> Option<crate::spend::Limit> {
        // Score groups one at a time so a search does not compete with itself
        // for the scorer. Give the person's words first use of the time budget.
        for group in prepared.scoring_order() {
            if group.documents.is_empty() {
                continue;
            }
            let now = Instant::now();
            let stop = if self.pinned.is_some() {
                deadline.min(now + LAB_SCORE_LIMIT)
            } else {
                deadline
            };
            let budget = stop.saturating_duration_since(now);
            if budget.as_millis() == 0 {
                group.rerank_skip = Some(timeout().0);
                continue;
            }
            self.runtime.calls.fetch_add(1, Ordering::Relaxed);
            let scored = self.score(query, &group.documents, stop, budget).await;
            match scored {
                Ok(scores) => group.reorder(&scores),
                Err(Skipped(reason)) => {
                    self.runtime.failures.fetch_add(1, Ordering::Relaxed);
                    if let Some(limit) = crate::spend::Limit::from_reason(&reason) {
                        // The caller discards the entire semantic and reranked pool.
                        return Some(limit);
                    }
                    if matches!(self.runtime.settings, Reranker::Remote(_)) {
                        rerank::log_fallback(&reason);
                    }
                    group.rerank_skip = Some(reason);
                }
            }
        }
        None
    }

    async fn score(
        &self,
        query: &str,
        documents: &[String],
        stop: Instant,
        budget: Duration,
    ) -> Result<Vec<f64>, Skipped> {
        match (&self.runtime.settings, &self.pinned) {
            (Reranker::Synapse(module), Some((session, pin))) => {
                let call = self
                    .runtime
                    .synapse
                    .as_ref()
                    .expect("a pinned module has a client");
                rerank::synapse_scores(
                    module,
                    pin,
                    query,
                    documents,
                    rerank::ScoreWindow {
                        deadline: stop,
                        first_budget: budget,
                        max_queue: LAB_QUEUE_LIMIT,
                        timeout_reason: "timeout",
                    },
                    |request, left| async move {
                        tokio::time::timeout_at(
                            stop,
                            call(
                                session.clone(),
                                module.clone(),
                                "rerank.score",
                                request,
                                left,
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| Err(timeout().0))
                    },
                )
                .await
            }
            (Reranker::Remote(remote), _) => {
                tokio::time::timeout_at(stop, rerank::remote_scores(remote, query, documents))
                    .await
                    .unwrap_or_else(|_| Err(timeout()))
            }
            _ => unreachable!("only configured rerankers make a scoring plan"),
        }
    }
}
