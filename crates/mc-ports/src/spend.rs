//! Metered retrieval calls require admission and report usage to Astrocyte.

use std::borrow::Cow;
use std::collections::{hash_map::RandomState, VecDeque};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;

use crate::vault::ApiKey;

pub const MODULE: &str = "astrocyte";
const INGEST: &str = "spend.event.ingest";
const CAPACITY: usize = 10_000;
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

mod away;
mod budget;
mod catalog;
pub mod limit_status;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
#[path = "spend/tests.rs"]
mod tests;
pub use budget::{too_old, Blocked, Limit, Retrieval, Route as BudgetRoute, RouteFailure};
pub use catalog::{
    ReadFailure as CatalogReadFailure, Route as CatalogRoute, MODULE as CATALOG_MODULE,
};

pub fn with_notice(mut answer: String, limited_by: Option<Limit>) -> String {
    if let Some(limit) = limited_by {
        answer.push('\n');
        answer.push_str(limit.notice());
    }
    answer
}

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
    budget: OnceLock<budget::Budget>,
    catalog: catalog::Catalog,
}

#[derive(Default, Debug)]
struct State {
    // The queue is deliberately in memory. Reports still queued at shutdown
    // are lost; recovering this small amount of spend does not warrant a store migration.
    pending: VecDeque<Report>,
    dropped: u64,
}

#[async_trait::async_trait]
pub trait Route: Send + 'static {
    async fn push(&self, body: Vec<u8>) -> Delivery;
}

pub enum Delivery {
    Delivered,
    Dropped(&'static str),
    Retry,
}

impl Delivery {
    pub fn reply(bytes: &[u8]) -> Self {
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
            budget: OnceLock::new(),
            catalog: catalog::Catalog::default(),
        }))
    }

    pub fn bind_budget(&self, route: impl BudgetRoute) {
        assert!(
            self.0.budget.set(budget::Budget::new(route)).is_ok(),
            "budget route already bound"
        );
    }

    /// Keep over a restart whether spending limits exist.
    pub async fn keep_limits(self, db: std::path::PathBuf) {
        if let Some(budget) = self.0.budget.get() {
            budget.away.keep(db).await;
        }
    }

    pub async fn refresh_catalog(self, route: impl CatalogRoute, db: std::path::PathBuf) {
        self.0.catalog.run_db(route, db).await;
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

    pub async fn drain(self, route: impl Route) {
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
                        target: "mc_module::spend",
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
                        target: "mc_module::spend",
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
                            target: "mc_module::spend",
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
pub struct Context {
    pub(crate) reporter: Option<Reporter>,
    pub(crate) owner: Owner,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct Owner {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent_id: Option<String>,
    #[serde(skip)]
    personal: bool,
}

impl Owner {
    pub fn new(project: Option<&str>, agent: Option<&str>) -> Self {
        Self {
            project_id: project.map(str::to_owned),
            agent_id: agent.map(str::to_owned),
            personal: false,
        }
    }

    pub fn personal() -> Self {
        Self {
            personal: true,
            ..Self::default()
        }
    }

    pub fn is_personal(&self) -> bool {
        self.personal
    }

    fn is_empty(&self) -> bool {
        self.project_id.is_none() && self.agent_id.is_none()
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct Report {
    producer: Cow<'static, str>,
    producer_ref: String,
    occurred_at_ms: u64,
    provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    account_ref: String,
    /// The vault credential that paid. The Spending Tracker values the call
    /// by the vault's charge basis for this credential, so the record sends
    /// no `charge_basis` of its own; without this member it stays unpriced.
    /// Records captured before this member existed decode with it empty.
    #[cfg_attr(test, serde(default))]
    auth_selection: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_request_id: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Owner::is_empty")]
    owner: Owner,
    measurements: [Measurement; 1],
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct Measurement {
    role: Cow<'static, str>,
    unit: Cow<'static, str>,
    kind: Cow<'static, str>,
    source: Cow<'static, str>,
    #[serde(flatten)]
    quantity: Option<Quantity>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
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
            hold: None,
            report: Some(Report {
                producer: "magic-context".into(),
                producer_ref: new_ref(),
                occurred_at_ms: crate::wall_clock::now_ms(),
                provider: provider.to_owned(),
                model: model.map(str::to_owned),
                auth_selection: account_ref.clone(),
                account_ref,
                budget_request_id: None,
                owner: self.owner.clone(),
                measurements: [Measurement {
                    role: "input".into(),
                    unit: "token".into(),
                    kind: "billed".into(),
                    source: "provider".into(),
                    quantity: None,
                }],
            }),
        })
    }

    /// One actual HTTP send, including each send after a vault key refresh.
    pub async fn send(
        &self,
        endpoint: &str,
        model: Option<&str>,
        key: Option<&ApiKey>,
        work: Retrieval<'_>,
        request: reqwest::RequestBuilder,
    ) -> Result<Reply, SendError> {
        let mut receipt = self.attempt(endpoint, model, key);
        // A personal search may report the credential that paid, but it
        // never asks for a budget and never names a project or an agent.
        if let Some(receipt) = receipt.as_mut().filter(|_| !self.owner.personal) {
            if let Some(budget) = receipt.reporter.0.budget.get() {
                let report = receipt.report.as_mut().expect("new spend report");
                if let Some(allow) = budget
                    .check(report, work, &receipt.reporter.0.catalog)
                    .await
                    .map_err(SendError::Budget)?
                {
                    report.budget_request_id = Some(allow.request_id);
                    receipt.hold = allow.hold;
                }
            }
        }
        let response = request.send().await.map_err(SendError::Http)?;
        if let Some(receipt) = &mut receipt {
            receipt.successful = response.status().is_success();
            if let Some(mut hold) = receipt.hold.take() {
                if receipt.successful {
                    // A success header proves the provider did the paid work,
                    // even if the body is lost or the search is cancelled.
                    hold.spent();
                }
            }
        }
        Ok(Reply { response, receipt })
    }
}

#[derive(Debug)]
pub enum SendError {
    Budget(Blocked),
    Http(reqwest::Error),
}

struct Receipt {
    reporter: Reporter,
    successful: bool,
    hold: Option<budget::Hold>,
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

pub struct Reply {
    response: reqwest::Response,
    receipt: Option<Receipt>,
}

impl Reply {
    pub fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    pub async fn json(self) -> Result<Option<Value>, reqwest::Error> {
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

    pub fn discard(self) {
        if self.receipt.is_some() {
            // Return the status immediately (e.g. 429 backpressure or a 401
            // key refresh), but still look for usage before the HTTP deadline.
            tokio::spawn(async move {
                let _ = self.json().await;
            });
        }
    }
}
