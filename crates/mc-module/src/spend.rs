//! Metered retrieval calls are reported to Astrocyte independently of search.

use std::collections::{hash_map::RandomState, VecDeque};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;

use crate::vault::ApiKey;

pub(crate) const MODULE: &str = "astrocyte";
const INGEST: &str = "spend.event.ingest";
const CAPACITY: usize = 10_000;
pub(crate) const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests;

/// A producer's end of the queue, shared by every settings snapshot.
#[derive(Clone, Debug)]
pub struct Reporter(Arc<Queue>);

impl PartialEq for Reporter {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Reporter {}

#[derive(Debug)]
struct Queue {
    cap: usize,
    ready: Notify,
    state: Mutex<State>,
}

#[derive(Default, Debug)]
struct State {
    // The queue is deliberately in memory. Reports still queued at shutdown
    // are lost; recovering this small amount of spend does not warrant a store migration.
    pending: VecDeque<Report>,
    dropped: u64,
}

#[async_trait::async_trait]
pub(crate) trait Route: Send + 'static {
    async fn push(&self, body: Vec<u8>) -> Delivery;
}

pub(crate) enum Delivery {
    Delivered,
    Dropped(&'static str),
    Retry,
}

impl Delivery {
    pub(crate) fn reply(bytes: &[u8]) -> Self {
        let Ok(reply) = serde_json::from_slice::<Value>(bytes) else {
            return Self::Retry;
        };
        match reply.pointer("/result/disposition").and_then(Value::as_str) {
            Some("recorded" | "exact_redelivery") => Self::Delivered,
            Some("quarantined_redelivery") => Self::Dropped("quarantined_redelivery"),
            _ if reply.pointer("/error/code").and_then(Value::as_str) == Some("malformed") => {
                Self::Dropped("malformed")
            }
            _ => Self::Retry,
        }
    }
}

impl Default for Reporter {
    fn default() -> Self {
        Self::bounded(CAPACITY)
    }
}

impl Reporter {
    fn bounded(cap: usize) -> Self {
        Self(Arc::new(Queue {
            cap,
            ready: Notify::new(),
            state: Mutex::default(),
        }))
    }

    fn enqueue(&self, report: Report) {
        let mut state = self.0.state.lock().expect("spend queue");
        if state.pending.len() == self.0.cap {
            state.pending.pop_front();
            state.dropped += 1;
        }
        state.pending.push_back(report);
        drop(state);
        self.0.ready.notify_one();
    }

    pub(crate) async fn drain(self, route: impl Route) {
        let mut retry = RETRY_FIRST;
        let mut delivered = None;
        let mut reported_drops = 0;
        loop {
            let (next, dropped) = {
                let mut state = self.0.state.lock().expect("spend queue");
                (state.pending.pop_front(), state.dropped)
            };
            let Some(report) = next else {
                if let Some(delivered) = delivered.take() {
                    tracing::info!(
                        delivered,
                        dropped = dropped - reported_drops,
                        "ck-mc: Spending Tracker is reachable; queued spend reports drained"
                    );
                    reported_drops = dropped;
                }
                self.0.ready.notified().await;
                continue;
            };

            let outcome = tokio::time::timeout(PUSH_TIMEOUT, route.push(report.wire()))
                .await
                .unwrap_or(Delivery::Retry);
            match outcome {
                Delivery::Delivered => {
                    if let Some(count) = &mut delivered {
                        *count += 1;
                    }
                    retry = RETRY_FIRST;
                }
                Delivery::Dropped(disposition) => {
                    tracing::warn!(
                        producer_ref = %report.producer_ref, disposition,
                        "ck-mc: Spending Tracker rejected a spend report; dropping it"
                    );
                    self.0.state.lock().expect("spend queue").dropped += 1;
                    retry = RETRY_FIRST;
                }
                Delivery::Retry => {
                    {
                        let mut state = self.0.state.lock().expect("spend queue");
                        if state.pending.len() == self.0.cap {
                            // The failed send is older than every waiting report.
                            state.dropped += 1;
                        } else {
                            state.pending.push_front(report);
                        }
                    }
                    if delivered.is_none() {
                        delivered = Some(0u64);
                        tracing::warn!(
                            "ck-mc: Spending Tracker is not accepting spend reports; retrying in the background"
                        );
                    }
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }
}

/// Attribution is captured when the request is sent, not when it is reported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Context {
    pub(crate) reporter: Option<Reporter>,
    pub(crate) owner: Owner,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Owner {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent_id: Option<String>,
}

impl Owner {
    fn is_empty(&self) -> bool {
        self.project_id.is_none() && self.agent_id.is_none()
    }
}

#[derive(Debug, Serialize)]
struct Report {
    producer: &'static str,
    producer_ref: String,
    charge_basis: &'static str,
    occurred_at_ms: u64,
    provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    account_ref: String,
    #[serde(skip_serializing_if = "Owner::is_empty")]
    owner: Owner,
    measurements: [Measurement; 1],
}

#[derive(Debug, Serialize)]
struct Measurement {
    role: &'static str,
    unit: &'static str,
    kind: &'static str,
    source: &'static str,
    #[serde(flatten)]
    quantity: Option<Quantity>,
}

#[derive(Debug, Serialize)]
struct Quantity {
    quantity_units: i64,
    quantity_exponent: u8,
}

impl Report {
    fn wire(&self) -> Vec<u8> {
        cortexkit_role_compaction::wire::encode(INGEST, self)
    }
}

fn new_ref() -> String {
    static PROCESS: OnceLock<u64> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let process = PROCESS
        .get_or_init(|| RandomState::new().hash_one((std::process::id(), SystemTime::now())));
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{process:016x}-{sequence:016x}")
}

impl Context {
    fn attempt(
        &self,
        endpoint: &str,
        model: Option<&str>,
        key: Option<&ApiKey>,
    ) -> Option<Receipt> {
        let reporter = self.reporter.clone()?;
        // Only a vault-backed request is metered here. Label Voyage by its exact
        // API host and other endpoints by their host, not their wire protocol.
        let account_ref = key?.credential_id()?.to_owned();
        let url = reqwest::Url::parse(endpoint).ok()?;
        let provider = match url.host_str()? {
            "api.voyageai.com" => "voyage",
            host => host,
        };
        Some(Receipt {
            reporter,
            successful: false,
            report: Some(Report {
                producer: "magic-context",
                producer_ref: new_ref(),
                charge_basis: "metered_api",
                occurred_at_ms: crate::clock_note::now_ms(),
                provider: provider.to_owned(),
                model: model.map(str::to_owned),
                account_ref,
                owner: self.owner.clone(),
                measurements: [Measurement {
                    role: "input",
                    unit: "token",
                    kind: "billed",
                    source: "provider",
                    quantity: None,
                }],
            }),
        })
    }

    /// One actual HTTP send, including each send after a vault key refresh.
    pub(crate) async fn send(
        &self,
        endpoint: &str,
        model: Option<&str>,
        key: Option<&ApiKey>,
        request: reqwest::RequestBuilder,
    ) -> Result<Reply, reqwest::Error> {
        let mut receipt = self.attempt(endpoint, model, key);
        let response = request.send().await?;
        if let Some(receipt) = &mut receipt {
            receipt.successful = response.status().is_success();
        }
        Ok(Reply { response, receipt })
    }
}

struct Receipt {
    reporter: Reporter,
    successful: bool,
    report: Option<Report>,
}

impl Receipt {
    fn finish(&mut self, usage: Option<i64>) {
        if let Some(mut report) = self
            .report
            .take()
            .filter(|_| self.successful || usage.is_some())
        {
            report.measurements[0].quantity = usage.map(|quantity_units| Quantity {
                quantity_units,
                quantity_exponent: 0,
            });
            self.reporter.enqueue(report);
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        // A success header proves the call went through even if the body
        // never arrives or the search caller no longer needs it.
        self.finish(None);
    }
}

pub(crate) struct Reply {
    response: reqwest::Response,
    receipt: Option<Receipt>,
}

impl Reply {
    pub(crate) fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    pub(crate) async fn json(self) -> Result<Option<Value>, reqwest::Error> {
        let Self {
            response,
            mut receipt,
        } = self;
        let raw = response.bytes().await?;
        let body = serde_json::from_slice::<Value>(&raw).ok();
        if let Some(receipt) = &mut receipt {
            let usage = body
                .as_ref()
                .and_then(|body| body.pointer("/usage/total_tokens"))
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0);
            receipt.finish(usage);
        }
        Ok(body)
    }

    pub(crate) fn discard(self) {
        if self.receipt.is_some() {
            // Return the status immediately (e.g. 429 backpressure or a 401
            // key refresh), but still look for usage before the HTTP deadline.
            tokio::spawn(async move {
                let _ = self.json().await;
            });
        }
    }
}
