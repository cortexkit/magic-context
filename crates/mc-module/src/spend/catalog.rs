//! Background price reads for Voyage's pre-call budget estimates.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use fusiform_protocol::{CatalogGetResponse, RateValue, NANO_EXPONENT};
use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) const MODULE: &str = "fusiform";
const VOYAGE: &str = "voyage";
const FALLBACK_NANODOLLARS_PER_INPUT_TOKEN: u64 = 60;
const REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(5);

#[async_trait::async_trait]
pub(crate) trait Route: Send + Sync + 'static {
    async fn read(&self, body: Vec<u8>, timeout: Duration) -> Option<Vec<u8>>;
}

// Only this status field controls refreshes. The overall catalog version can
// move without a change to prices.
#[derive(Deserialize)]
struct Status {
    rates_version: u64,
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

#[derive(Debug, Default)]
pub(super) struct Catalog(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    prices: Option<(u64, Prices)>,
    logged: HashSet<String>,
}

impl Catalog {
    pub(super) fn estimate(&self, provider: &str, model: Option<&str>, tokens: u64) -> u64 {
        if provider == VOYAGE {
            let mut state = self.0.lock().expect("Voyage price cache");
            let price = match &state.prices {
                Some((_, prices)) => model
                    .and_then(|model| prices.get(model))
                    .copied()
                    .unwrap_or(Err(Fallback::Unpriced)),
                None => Err(Fallback::Unreachable),
            };
            match price {
                Ok(price) => return price.estimate(tokens),
                Err(fallback) => {
                    let model_key = model.unwrap_or("");
                    let first = !state.logged.contains(model_key);
                    if first {
                        state.logged.insert(model_key.to_owned());
                    }
                    drop(state);
                    if first {
                        tracing::warn!(
                            model,
                            reason = fallback.reason(),
                            "ck-mc: using the fixed estimate for Voyage input tokens"
                        );
                    }
                }
            }
        }
        tokens
            .saturating_mul(FALLBACK_NANODOLLARS_PER_INPUT_TOKEN)
            .min(cortexkit_role_budget::MAX_NANOS)
    }

    pub(super) async fn refresh_forever(&self, route: impl Route) {
        let mut tick = tokio::time::interval(REFRESH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            self.refresh(&route).await;
        }
    }

    async fn refresh(&self, route: &impl Route) {
        let Some(Status { rates_version }) =
            read(route, "catalog.status", json!({"polls": 0})).await
        else {
            return;
        };
        if self
            .0
            .lock()
            .expect("Voyage price cache")
            .prices
            .as_ref()
            .is_some_and(|(version, _)| *version == rates_version)
        {
            return;
        }
        let reply = read(
            route,
            "catalog.get",
            json!({"provider_id": VOYAGE, "fact_prefixes": ["rate."]}),
        )
        .await;
        if let Some(reply) = reply {
            // Keep the last good prices during an outage. Only remember the
            // version after its provider read succeeds, so a failed read retries.
            self.0.lock().expect("Voyage price cache").prices =
                Some((rates_version, voyage_prices(reply)));
        }
    }
}

fn voyage_prices(reply: CatalogGetResponse) -> Prices {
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
) -> Option<T> {
    let body = serde_json::to_vec(&json!({"name": name, "arguments": arguments}))
        .expect("catalog requests serialize");
    let bytes = tokio::time::timeout(READ_TIMEOUT, route.read(body, READ_TIMEOUT))
        .await
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests;
