use std::collections::VecDeque;

use super::*;
use crate::embedding::circuit_tests::Endpoint;
use crate::spend::test_support::{tracker, Answer, ALLOW};
use crate::spend::{Context, Reporter, Retrieval};
use crate::vault::{ApiKey, Vault};

mod samples;
mod transitions;

// The response for “catalog.get — a rate published as zero” from Fusiform's
// crates/fusiform-module/fixtures/served-payloads.json at commit a09bc6cfe3195faef62f590103d71a234c28c735.
// The golden has no Voyage row, but uses the same priced input fact shape.
#[test]
fn decodes_fusiforms_golden_rate_reply() {
    let response: PriceReply = decode_reply(
        br#"{
          "catalog_version": 0,
          "models": {
            "greenpt/green-s": {
              "rate.input": {
                "currency": "USD",
                "exponent": 9,
                "state": "priced",
                "unit_provenance": {"kind": "assumed_by_policy", "policy": "models-dev-usd-v1"},
                "units": 4370000
              },
              "rate.output": {"state": "stated_zero"}
            }
          },
          "resolved_at_ms": -1,
          "source": "models.dev"
        }"#,
    )
    .unwrap();
    let model = &response.models["greenpt/green-s"];
    assert_eq!(
        Price::input(model["rate.input"].clone())
            .unwrap()
            .estimate(1000),
        4370
    );
    assert!(matches!(
        Price::input(model["rate.output"].clone()),
        Err(Fallback::Unpriced)
    ));
}

#[test]
fn estimates_round_once_to_nanodollars_and_keep_the_wire_cap() {
    let price = Price {
        units: 5,
        exponent: 4,
    };
    assert_eq!(price.estimate(3), 2);
    assert_eq!(price.estimate(10), 5);
    assert_eq!(
        Price {
            units: 2,
            exponent: 1
        }
        .estimate(1),
        200
    );
    assert_eq!(
        Price {
            units: i64::MAX as u64,
            exponent: 0
        }
        .estimate(u64::MAX),
        cortexkit_role_budget::MAX_NANOS
    );
}

fn priced(units: u64, currency: &str) -> Value {
    json!({
        "state": "priced", "units": units, "currency": currency, "exponent": 9,
        "unit_provenance": {"kind": "stated"}
    })
}

fn rates(rerank: Value) -> Value {
    json!({
        "source": "models.dev", "catalog_version": 4, "resolved_at_ms": 12,
        "models": {
            "voyage/voyage-4": {"rate.input": priced(60_000_000, "USD")},
            "voyage/rerank-2.5": {"rate.input": rerank}
        },
        "curated": [{"model": "voyage/rerank-2.5", "future_detail": "ignored"}]
    })
}

fn status(catalog_version: u64, rates_version: u64) -> Value {
    json!({"catalog_version": catalog_version, "rates_version": rates_version})
}

struct Script(Mutex<VecDeque<(&'static str, Option<Value>)>>);

impl Script {
    fn new(replies: impl IntoIterator<Item = (&'static str, Option<Value>)>) -> Self {
        Self(Mutex::new(replies.into_iter().collect()))
    }

    fn assert_finished(&self) {
        assert!(self.0.lock().unwrap().is_empty(), "missing catalog call");
    }
}

#[async_trait::async_trait]
impl Route for Script {
    async fn read(&self, body: Vec<u8>, _: Duration) -> Result<Vec<u8>, ReadFailure> {
        let (op, reply) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra catalog call");
        let arguments = match op {
            "catalog.get" => json!({"provider_id": "voyage", "fact_prefixes": ["rate."]}),
            "catalog.status" => json!({"polls": 0}),
            _ => panic!("unknown catalog operation"),
        };
        assert_eq!(
            body,
            serde_json::to_vec(&json!({"name": op, "arguments": arguments})).unwrap()
        );
        reply
            .map(|value| serde_json::to_vec(&value).unwrap())
            .ok_or(ReadFailure::Unavailable)
    }
}

fn legacy(cache: &Catalog) {
    cache.0.path.set(None).unwrap();
    cache.state().loaded = true;
}

#[tokio::test(start_paused = true)]
async fn refresh_reads_rates_only_for_a_new_version_and_retries_failed_reads() {
    let cache = Catalog::default();
    legacy(&cache);
    let route = Script::new([
        ("catalog.status", Some(status(1, 1))),
        ("catalog.get", Some(rates(priced(50_000_000, "USD")))),
        ("catalog.status", Some(status(2, 1))),
        ("catalog.status", None),
        ("catalog.status", Some(status(3, 3))),
        ("catalog.get", None),
        ("catalog.status", Some(status(4, 3))),
        ("catalog.get", Some(rates(priced(70_000_000, "USD")))),
        ("catalog.status", Some(status(5, 3))),
    ]);
    // The failed status hides the held copy until status answers again;
    // this producer has no local trust file to verify it during the outage.
    for estimate in [Some(150), Some(150), None, Some(150), Some(210), Some(210)] {
        cache.refresh(&route).await;
        assert_eq!(
            cache.estimate("voyage", Some("rerank-2.5"), 3).await,
            estimate
        );
    }
    route.assert_finished();
}

#[tokio::test(start_paused = true)]
async fn unusable_rates_fall_back_and_log_each_model_only_once() {
    let cache = Catalog::default();
    let capture = crate::test_log::capture();
    let model = Some("rerank-2.5");
    for _ in 0..2 {
        assert_eq!(cache.estimate("voyage", model, 3).await, None);
    }
    assert_eq!(capture.count("reason=\"catalog_unreachable\""), 1);

    for (fact, reason) in [
        (
            json!({"state": "unpriced", "reason": "missing_rate"}),
            "unpriced",
        ),
        (priced(50_000_000, "EUR"), "other_currency"),
    ] {
        let cache = Catalog::default();
        legacy(&cache);
        let route = Script::new([
            ("catalog.status", Some(status(1, 1))),
            ("catalog.get", Some(rates(fact))),
        ]);
        cache.refresh(&route).await;
        route.assert_finished();
        for _ in 0..2 {
            assert_eq!(cache.estimate("voyage", model, 3).await, None);
        }
        assert_eq!(
            cache.estimate("voyage", Some("voyage-4"), 3).await,
            Some(180)
        );
        assert_eq!(capture.count(&format!("reason=\"{reason}\"")), 1);
    }
}

/// The estimate a verdict request carries. A request without one leaves the
/// member out; the tracker refuses `null`.
fn estimate_of(request: &Value) -> Option<u64> {
    let member = request["params"]
        .as_object()
        .unwrap()
        .get("est_cost_nanos")?;
    Some(member.as_u64().expect("an estimate is a number"))
}

async fn voyage_rerank(reporter: &Reporter) {
    voyage_send(
        reporter,
        Retrieval::Rerank {
            query: "query",
            documents: &["doc".into()],
        },
    )
    .await;
}

async fn voyage_send(reporter: &Reporter, work: Retrieval<'_>) {
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, "{}", false);
    let key = ApiKey::Vault(Vault::none().key("apikey:voyage"));
    let context = Context {
        reporter: Some(reporter.clone()),
        owner: crate::spend::Owner::new(Some("pj-example"), Some("agent-example")),
        ..Context::default()
    };
    let request = crate::embedding::client_for(&endpoint.url)
        .unwrap()
        .post(&endpoint.url);
    let (attribution, model) = match &work {
        Retrieval::Embedding { .. } => ("https://api.voyageai.com/v1/embeddings", "voyage-4"),
        Retrieval::Rerank { .. } => ("https://api.voyageai.com/v1/rerank", "rerank-2.5"),
    };
    let reply = context
        .send(
            // Attribute the paid call to Voyage while sending the test HTTP
            // request to loopback.
            attribution,
            Some(model),
            Some(&key),
            work,
            request,
        )
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
}

#[tokio::test]
async fn voyage_rerank_verdict_uses_cached_rate_instead_of_fixed_estimate() {
    let reporter = Reporter::default();
    legacy(&reporter.0.catalog);
    let route = Script::new([
        ("catalog.status", Some(status(1, 1))),
        ("catalog.get", Some(rates(priced(50_000_000, "USD")))),
    ]);
    reporter.0.catalog.refresh(&route).await;
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW)]);
    voyage_rerank(&reporter).await;
    let params = &budget.try_recv().unwrap()["params"];
    assert_eq!(params["kind"], "embedding");
    assert_eq!(params["est_cost_nanos"], 150);
    assert_eq!(params["project_id"], "pj-example");
    assert_eq!(params["agent_id"], "agent-example");
    route.assert_finished();
}

struct Hanging(std::sync::Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl Route for Hanging {
    async fn read(&self, _: Vec<u8>, _: Duration) -> Result<Vec<u8>, ReadFailure> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn voyage_rerank_does_not_wait_for_a_hanging_catalog() {
    let reporter = Reporter::default();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let (dir, store) = transitions::temp_store();
    let refresh = reporter.0.catalog.run(
        Hanging(started.clone()),
        store,
        Some(fusiform_protocol::catalog_trust_path(dir.path())),
    );
    tokio::pin!(refresh);
    tokio::select! {
        started = tokio::time::timeout(Duration::from_secs(2), started.notified()) => started.unwrap(),
        () = &mut refresh => panic!("the catalog refresh loop exited"),
    }
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW)]);
    tokio::time::timeout(Duration::from_secs(2), voyage_rerank(&reporter))
        .await
        .expect("a hanging catalog must not delay the paid call");
    assert_eq!(estimate_of(&budget.try_recv().unwrap()), None);
}
