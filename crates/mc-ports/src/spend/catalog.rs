//! Background price reads for Voyage's pre-call budget estimates.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use fusiform_protocol::{
    read_catalog_trust, CatalogTrust, CatalogUse, CatalogWithdrawnDetail, RateValue,
    CODE_CATALOG_WITHDRAWN, NANO_EXPONENT,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

mod latch;
use latch::{LatchStore, Withdrawal};

pub const MODULE: &str = "fusiform";
const VOYAGE: &str = "voyage";
const REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const TRUST_INTERVAL: Duration = Duration::from_secs(1);
const TRUST_DEADLINE: Duration = Duration::from_millis(150);

#[async_trait::async_trait]
pub trait Route: Send + Sync + 'static {
    async fn read(&self, body: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, ReadFailure>;
}

#[derive(Debug)]
pub enum ReadFailure {
    Unavailable,
    Withdrawn(Option<String>),
}

impl ReadFailure {
    pub fn refused(code: &str, detail: Option<Value>) -> Self {
        if code == CODE_CATALOG_WITHDRAWN {
            let id = detail
                .and_then(|detail| serde_json::from_value::<CatalogWithdrawnDetail>(detail).ok())
                .map(|detail| detail.trust.id);
            Self::Withdrawn(id)
        } else {
            Self::Unavailable
        }
    }
}

#[derive(Deserialize)]
struct Status {
    rates_version: u64,
    trust: Option<CatalogTrust>,
}

// Price reads do not use curation or routing metadata. Those fields have
// changed shape across catalog releases and must not hide an otherwise valid rate.
#[derive(Deserialize)]
struct PriceReply {
    trust_id: Option<String>,
    models: BTreeMap<String, BTreeMap<String, Value>>,
}

#[derive(Clone, Copy, Debug)]
struct Price {
    units: u64,
    exponent: u8,
}

#[derive(Clone, Copy, Debug)]
enum Fallback {
    Unreachable,
    Unpriced,
    OtherCurrency,
}

impl Fallback {
    fn reason(self) -> &'static str {
        match self {
            Self::Unreachable => "catalog_unreachable",
            Self::Unpriced => "unpriced",
            Self::OtherCurrency => "other_currency",
        }
    }
}

impl Price {
    fn input(fact: Value) -> Result<Self, Fallback> {
        match serde_json::from_value(fact) {
            Ok(RateValue::Priced { amount, .. }) if amount.currency.as_str() != "USD" => {
                Err(Fallback::OtherCurrency)
            }
            Ok(RateValue::Priced { amount, .. }) => Ok(Self {
                units: amount.units.try_into().map_err(|_| Fallback::Unpriced)?,
                exponent: amount.exponent,
            }),
            _ => Err(Fallback::Unpriced),
        }
    }

    fn estimate(self, tokens: u64) -> u64 {
        // The catalog prices a million tokens in dollars; the verdict prices
        // one request in nanodollars. Round up once, after counting all tokens.
        let total = u128::from(tokens) * u128::from(self.units);
        let scale = i16::from(NANO_EXPONENT) - 6 - i16::from(self.exponent);
        let nanos = if scale >= 0 {
            total.saturating_mul(10_u128.pow(scale as u32))
        } else if let Some(divisor) = 10_u128.checked_pow((-scale) as u32) {
            total.div_ceil(divisor)
        } else {
            u128::from(total != 0)
        };
        nanos.min(u128::from(cortexkit_role_budget::MAX_NANOS)) as u64
    }
}

type Prices = HashMap<String, Result<Price, Fallback>>;

#[derive(Clone, Debug, Default)]
pub(super) struct Catalog(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    state: Mutex<State>,
    path: OnceLock<Option<PathBuf>>,
    checked: Notify,
    refresh: Notify,
    persist: Notify,
}

#[derive(Debug)]
struct PriceCopy {
    version: u64,
    id: Option<String>,
    prices: Prices,
}

#[derive(Debug)]
enum StatusTrust {
    Unavailable,
    Legacy,
    Known(CatalogTrust),
}

impl StatusTrust {
    fn permits(&self, id: Option<&str>) -> bool {
        match self {
            Self::Unavailable => false,
            Self::Legacy => true,
            Self::Known(trust) => trust.permits(id) == CatalogUse::Current,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    prices: Option<PriceCopy>,
    logged: HashSet<String>,
    checking: bool,
    last_check: Option<Instant>,
    file: Option<CatalogTrust>,
    status: Option<StatusTrust>,
    loaded: bool,
    withdrawal: Option<Withdrawal>,
    saved: bool,
    recovery: Option<String>,
    withdrawal_reported: bool,
    unreadable_reported: bool,
}

impl Catalog {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().expect("Voyage price cache")
    }

    pub(super) async fn estimate(
        &self,
        provider: &str,
        model: Option<&str>,
        tokens: u64,
    ) -> Option<u64> {
        if provider != VOYAGE {
            return None;
        }
        let loaded = self.state().loaded;
        if loaded
            && tokio::time::timeout(TRUST_DEADLINE, self.check_file(None, true))
                .await
                .is_err()
        {
            return None;
        }
        let mut state = self.state();
        let price = match state
            .prices
            .as_ref()
            .filter(|copy| state.permits(copy.id.as_deref()))
        {
            Some(copy) => model
                .and_then(|model| copy.prices.get(model))
                .copied()
                .unwrap_or(Err(Fallback::Unpriced)),
            None => Err(Fallback::Unreachable),
        };
        match price {
            Ok(price) => Some(price.estimate(tokens)),
            Err(fallback) => {
                let first = state.withdrawal.is_none()
                    && !state.unreadable_reported
                    && state.logged.insert(model.unwrap_or("").to_owned());
                drop(state);
                if first {
                    tracing::warn!(
                        target: "mc_module::spend::catalog",
                        model,
                        reason = fallback.reason(),
                        "ck-mc: no Voyage price is known; spending checks go out without one"
                    );
                }
                None
            }
        }
    }

    pub(super) async fn run_db(&self, route: impl Route, db: PathBuf) {
        let path = crate::storage_paths::cortexkit_data_root()
            .as_deref()
            .map(fusiform_protocol::catalog_trust_path);
        self.run(route, latch::McDb(db), path).await;
    }

    async fn run(&self, route: impl Route, store: impl LatchStore, path: Option<PathBuf>) {
        self.0.path.set(path).expect("catalog already started");
        tokio::join!(self.persist(&store), self.refresh_forever(route));
    }

    async fn refresh_forever(&self, route: impl Route) {
        let mut tick =
            tokio::time::interval_at(Instant::now() + REFRESH_INTERVAL, REFRESH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {},
                _ = self.0.refresh.notified() => {},
            }
            if self.state().loaded {
                self.refresh(&route).await;
            }
        }
    }

    async fn refresh(&self, route: &impl Route) {
        self.check_file(None, false).await;
        let status: Result<Status, _> = read(route, "catalog.status", json!({"polls": 0})).await;
        let rates_version = status.as_ref().ok().map(|status| status.rates_version);
        let status = match status {
            Ok(Status {
                trust: Some(trust), ..
            }) => StatusTrust::Known(trust),
            Ok(_) => StatusTrust::Legacy,
            Err(ReadFailure::Withdrawn(id)) => {
                self.withdraw(&mut self.state(), id);
                return;
            }
            Err(ReadFailure::Unavailable) => StatusTrust::Unavailable,
        };
        {
            let mut state = self.state();
            state.status = Some(status);
            self.trust_changed(&mut state);
            if state.withdrawal.is_some()
                || rates_version.is_none()
                || state
                    .prices
                    .as_ref()
                    .is_some_and(|copy| Some(copy.version) == rates_version)
            {
                return;
            }
        }
        let reply: Result<PriceReply, _> = read(
            route,
            "catalog.get",
            json!({"provider_id": VOYAGE, "fact_prefixes": ["rate."]}),
        )
        .await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(ReadFailure::Withdrawn(id)) => {
                self.withdraw(&mut self.state(), id);
                return;
            }
            Err(ReadFailure::Unavailable) => return,
        };
        // Wait for a file check that is at least as new as the data reply.
        // The provider request does not wait for this background validation.
        let arrived = Instant::now();
        self.check_file(Some(arrived), false).await;
        let id = reply.trust_id.clone();
        let prices = voyage_prices(reply);
        let mut state = self.state();
        if state.permits(id.as_deref())
            && state
                .status
                .as_ref()
                .is_some_and(|status| status.permits(id.as_deref()))
        {
            state.prices = Some(PriceCopy {
                version: rates_version.expect("successful status"),
                id,
                prices,
            });
            if std::mem::take(&mut state.withdrawal_reported) {
                tracing::info!(target: "mc_module::spend::catalog", "ck-mc: using Voyage prices again after Model Catalog recovery");
            }
        }
    }

    async fn check_file(&self, after: Option<Instant>, estimate: bool) {
        loop {
            let checked = self.0.checked.notified();
            tokio::pin!(checked);
            checked.as_mut().enable();
            let mut wait_until = None;
            let launch = {
                let mut state = self.state();
                if state.checking {
                    false
                } else if let Some(last) = state
                    .last_check
                    .filter(|last| last.elapsed() < TRUST_INTERVAL)
                {
                    if after.is_none_or(|after| last > after) {
                        return;
                    }
                    wait_until = Some(last + TRUST_INTERVAL);
                    false
                } else {
                    state.checking = true;
                    true
                }
            };
            if launch {
                let catalog = self.clone();
                // The shared reader retries Windows sharing violations. Keep it
                // off the async executor, and finish even if an estimate times out.
                tokio::spawn(async move {
                    let started = Instant::now();
                    let path = catalog.0.path.get().cloned().flatten();
                    let trust =
                        tokio::task::spawn_blocking(move || read_catalog_trust(&path?).ok())
                            .await
                            .ok()
                            .flatten();
                    let mut state = catalog.state();
                    let changed = state.file != trust;
                    if changed {
                        state.status = None;
                    }
                    state.file = trust;
                    state.last_check = Some(started);
                    state.checking = false;
                    catalog.trust_changed(&mut state);
                    let file_withdrawn = state
                        .file
                        .as_ref()
                        .is_some_and(|trust| trust.permits(None) == CatalogUse::Withdrawn);
                    let needs_refresh =
                        state.file.is_none() || (state.prices.is_none() && !file_withdrawn);
                    if (estimate && needs_refresh) || (after.is_some() && changed) {
                        catalog.0.refresh.notify_one();
                    }
                    catalog.0.checked.notify_waiters();
                });
            }
            if let Some(until) = wait_until {
                tokio::time::sleep_until(until).await;
            } else {
                checked.await;
            }
        }
    }

    fn withdraw(&self, state: &mut State, id: Option<String>) {
        let held_id = state.prices.take().and_then(|copy| copy.id);
        state.status = None;
        state.recovery = None;
        let record = state.withdrawal.get_or_insert_with(|| Withdrawal {
            id: None,
            held_id,
            seen_at_ms: crate::wall_clock::now_ms(),
        });
        if id.is_some() && id != record.id {
            record.id = id;
            state.saved = false;
        }
        if !state.withdrawal_reported {
            tracing::warn!(
                target: "mc_module::spend::catalog",
                "ck-mc: stopped using Voyage prices because Model Catalog was withdrawn"
            );
            state.withdrawal_reported = true;
        }
        if !state.saved {
            self.0.persist.notify_one();
        }
    }

    fn trust_changed(&self, state: &mut State) {
        let remote = match &state.status {
            Some(StatusTrust::Known(trust)) => Some(trust),
            _ => None,
        };
        let withdrawn = [state.file.as_ref(), remote]
            .into_iter()
            .flatten()
            .find(|trust| trust.permits(None) == CatalogUse::Withdrawn)
            .map(|trust| trust.id.clone());
        if let Some(id) = withdrawn {
            self.withdraw(state, Some(id));
            return;
        }
        let trust = state.file.as_ref().or(remote);
        if let Some(withdrawal) = &state.withdrawal {
            state.recovery = trust
                .filter(|trust| state.saved && withdrawal.permits(trust))
                .map(|trust| trust.id.clone());
            if state.recovery.is_some() {
                self.0.persist.notify_one();
            }
        } else if let Some(trust) = trust {
            if state
                .prices
                .as_ref()
                .is_some_and(|copy| trust.permits(copy.id.as_deref()) == CatalogUse::Refresh)
            {
                state.prices = None;
            }
        }
        if state.withdrawal.is_none() {
            let unreadable =
                state.file.is_none() && matches!(state.status, Some(StatusTrust::Unavailable));
            if unreadable != state.unreadable_reported {
                if unreadable {
                    tracing::warn!(
                        target: "mc_module::spend::catalog",
                        "ck-mc: cannot verify Model Catalog trust; using the fixed Voyage estimate"
                    );
                } else {
                    tracing::info!(target: "mc_module::spend::catalog", "ck-mc: can verify Model Catalog trust again");
                }
                state.unreadable_reported = unreadable;
            }
        }
    }
}

impl State {
    fn permits(&self, id: Option<&str>) -> bool {
        self.loaded
            && self.withdrawal.is_none()
            && if let Some(file) = &self.file {
                file.permits(id) == CatalogUse::Current
            } else {
                self.status
                    .as_ref()
                    .is_some_and(|status| status.permits(id))
            }
    }
}

fn voyage_prices(reply: PriceReply) -> Prices {
    reply
        .models
        .into_iter()
        .filter_map(|(id, mut facts)| {
            let (provider, model) = id.split_once('/')?;
            (provider == VOYAGE).then(|| {
                let price = Price::input(facts.remove("rate.input").unwrap_or(Value::Null));
                (model.to_owned(), price)
            })
        })
        .collect()
}

async fn read<T: serde::de::DeserializeOwned>(
    route: &impl Route,
    name: &str,
    arguments: Value,
) -> Result<T, ReadFailure> {
    let body = serde_json::to_vec(&json!({"name": name, "arguments": arguments}))
        .expect("catalog requests serialize");
    let bytes = tokio::time::timeout(READ_TIMEOUT, route.read(body, READ_TIMEOUT))
        .await
        .map_err(|_| ReadFailure::Unavailable)??;
    decode_reply(&bytes)
}

fn decode_reply<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ReadFailure> {
    let reply: Value = serde_json::from_slice(bytes).map_err(|_| ReadFailure::Unavailable)?;
    let refusal = reply.get("error").unwrap_or(&reply);
    if let Some(code) = refusal.get("code").and_then(Value::as_str) {
        return Err(ReadFailure::refused(code, refusal.get("detail").cloned()));
    }
    if let Some(trust) = reply.get("trust").filter(|trust| !trust.is_null()).cloned() {
        let trust: CatalogTrust =
            serde_json::from_value(trust).map_err(|_| ReadFailure::Unavailable)?;
        if trust.permits(None) == CatalogUse::Withdrawn {
            return Err(ReadFailure::Withdrawn(Some(trust.id)));
        }
    }
    serde_json::from_value(reply).map_err(|_| ReadFailure::Unavailable)
}

#[cfg(test)]
mod tests;
