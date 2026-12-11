use super::*;
use crate::config::{Config, Loader};
use crate::embedding::{circuit_tests::Endpoint, Provider};
use crate::search::rerank::{remote_scores, Reranker};
use crate::vault::{Credential, ReadError, Secret, Source, Vault};
use serde_json::json;
use tokio::sync::mpsc;

mod samples;

const EMBED: &str = r#"{"data":[{"embedding":[1,0]}],"usage":{"total_tokens":12}}"#;
const RERANK: &str = r#"{"data":[{"index":0,"relevance_score":0.5}],"usage":{"total_tokens":23}}"#;
const NO_USAGE: &str = r#"{"data":[{"embedding":[1,0]}]}"#;
const ACCOUNT: &str = "apikey:voyage";
const PROJECT: &str = "pj-search";
const AGENT: &str = "ag-alfonso";

struct TestVault(Notify, &'static str);

#[async_trait::async_trait]
impl Source for TestVault {
    async fn read(&self, id: &str) -> Result<Credential, ReadError> {
        assert_eq!(id, self.1);
        self.0.notify_one();
        Ok(Credential {
            secret: Secret::new("fixture-secret".into()),
            version: "fixture-version".into(),
        })
    }

    async fn report_auth_failure(&self, _: &str, _: &str, _: u16) -> Result<(), ReadError> {
        Ok(())
    }
}

async fn configured(
    endpoint: &Endpoint,
    reporter: &Reporter,
    load_key: bool,
) -> (Provider, Reranker) {
    let files = tempfile::tempdir().unwrap();
    let path = files.path().join("config.json");
    let key = format!("{{vault:{ACCOUNT}}}");
    let user = json!({
        "embedding": {"provider": "openai-compatible", "endpoint": endpoint.url, "model": "voyage-4", "api_key": key},
        "rerank": {"provider": "remote", "endpoint": endpoint.url, "model": "rerank-2.5", "api_key": key},
    });
    std::fs::write(&path, user.to_string()).unwrap();
    let source = Arc::new(TestVault(Notify::new(), ACCOUNT));
    let vault = Vault::new(source.clone());
    let config = Config::Files(
        Loader::with_user_path(path)
            .with_vault(vault.clone())
            .with_spend_reporter(reporter.clone()),
    );
    if load_key {
        vault.start();
        tokio::time::timeout(Duration::from_secs(2), source.0.notified())
            .await
            .unwrap();
    }
    let settings = config.resolve_for_project(None, Some(PROJECT), "", 0);
    (settings.embedding.unwrap(), settings.rerank)
}

struct StandIn {
    seen: mpsc::UnboundedSender<Vec<u8>>,
    outcomes: Mutex<VecDeque<Delivery>>,
    hang: bool,
}

#[async_trait::async_trait]
impl Route for StandIn {
    async fn push(&self, body: Vec<u8>) -> Delivery {
        self.seen.send(body).unwrap();
        if self.hang {
            std::future::pending().await
        } else {
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Delivery::Delivered)
        }
    }
}

fn record(reporter: &Reporter) -> mpsc::UnboundedReceiver<Vec<u8>> {
    route(reporter, [], false)
}

fn route(
    reporter: &Reporter,
    outcomes: impl IntoIterator<Item = Delivery>,
    hang: bool,
) -> mpsc::UnboundedReceiver<Vec<u8>> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(reporter.clone().drain(StandIn {
        seen: tx,
        outcomes: Mutex::new(outcomes.into_iter().collect()),
        hang,
    }));
    rx
}

async fn received(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Value {
    serde_json::from_slice(&received_bytes(rx).await).unwrap()
}

async fn received_bytes(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the report did not reach the stand-in route")
        .expect("the stand-in route stopped")
}

fn assert_body(
    mut actual: Value,
    model: &str,
    units: Option<u64>,
    agent: Option<&str>,
    since: u64,
) -> String {
    let params = actual["params"].as_object_mut().unwrap();
    let reference = params
        .remove("producer_ref")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    let time = params.remove("occurred_at_ms").unwrap().as_u64().unwrap();
    assert!(!reference.is_empty());
    assert!((since..=crate::clock_note::now_ms()).contains(&time));
    let mut measurements =
        json!({"role": "input", "unit": "token", "kind": "billed", "source": "provider"});
    if let Some(units) = units {
        measurements["quantity_units"] = json!(units);
        measurements["quantity_exponent"] = json!(0);
    }
    let mut owner = json!({"project_id": PROJECT});
    if let Some(agent) = agent {
        owner["agent_id"] = json!(agent);
    }
    assert_eq!(
        actual,
        json!({
            "method": "spend.event.ingest",
            "params": {
                "producer": "magic-context", "charge_basis": "metered_api",
                "provider": "127.0.0.1", "model": model, "account_ref": ACCOUNT,
                "owner": owner, "measurements": [measurements],
            }
        })
    );
    reference
}

#[tokio::test]
async fn embedding_and_rerank_report_the_exact_ingest_envelopes() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut rx = record(&reporter);
    let (mut embedding, rerank) = configured(&endpoint, &reporter, true).await;
    let Reranker::Remote(mut rerank) = rerank else {
        panic!("expected a remote reranker")
    };
    embedding.set_spend_agent(Some(AGENT));
    rerank.spend.owner.agent_id = Some(AGENT.into());
    let since = crate::clock_note::now_ms();

    endpoint.respond(200, EMBED, false);
    assert_eq!(
        embedding.embed_search_query("query").await,
        Some(vec![1.0, 0.0])
    );
    let embed_ref = assert_body(
        received(&mut rx).await,
        "voyage-4",
        Some(12),
        Some(AGENT),
        since,
    );

    endpoint.respond(200, RERANK, false);
    assert_eq!(
        remote_scores(&rerank, "query", &["doc".into()])
            .await
            .unwrap(),
        [0.5]
    );
    let rerank_ref = assert_body(
        received(&mut rx).await,
        "rerank-2.5",
        Some(23),
        Some(AGENT),
        since,
    );
    assert_ne!(embed_ref, rerank_ref);
}

#[tokio::test]
async fn missing_usage_omits_both_quantity_fields() {
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, NO_USAGE, false);
    let reporter = Reporter::default();
    let mut rx = record(&reporter);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let since = crate::clock_note::now_ms();
    assert!(embedding
        .embed_documents(&["memory".into()])
        .await
        .is_some());
    assert_body(received(&mut rx).await, "voyage-4", None, None, since);
}

#[tokio::test]
async fn a_provider_rejection_with_usage_is_reported() {
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(429, r#"{"usage":{"total_tokens":7}}"#, false);
    let reporter = Reporter::default();
    let mut rx = record(&reporter);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let since = crate::clock_note::now_ms();
    assert_eq!(
        embedding.embed_search_query_traced("query").await.1,
        "rate_limited"
    );
    assert_body(received(&mut rx).await, "voyage-4", Some(7), None, since);
}

#[tokio::test]
async fn synapse_keyless_and_presend_refusals_do_not_report() {
    use crate::embedding::synapse::{tests::Fake, Link};

    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let (embedding, rerank) = configured(&endpoint, &reporter, false).await;
    let Reranker::Remote(rerank) = rerank else {
        panic!("expected a remote reranker")
    };
    assert_eq!(embedding.embed_search_query("query").await, None);
    assert_eq!(
        remote_scores(&rerank, "query", &["doc".into()])
            .await
            .unwrap_err()
            .0,
        "key_unavailable"
    );
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);

    let ctx = Context {
        reporter: Some(reporter.clone()),
        owner: Owner::default(),
    };
    let mut keyless = Provider::for_test(&endpoint.url, "no-key");
    keyless.set_spend_context(ctx.clone());
    endpoint.respond(200, EMBED, false);
    assert!(keyless.embed_search_query("query").await.is_some());

    let sample: Value = serde_json::from_str(include_str!(
        "../../testdata/synapse-models-list-default-v1/both-tasks-marked.json"
    ))
    .unwrap();
    let local = Fake::serving(
        sample["response"]["result"]["models"]
            .as_array()
            .unwrap()
            .clone(),
    );
    let mut synapse = Provider::from_tiers(&json!({}), &json!({}), std::path::Path::new(""))
        .unwrap()
        .with_synapse_link(&Link::over(local.clone()));
    synapse.set_spend_context(ctx);
    assert!(synapse.embed_search_query("local query").await.is_some());
    assert_eq!(local.params("embed.query").len(), 1);
    assert!(reporter.0.state.lock().unwrap().pending.is_empty());
}

#[test]
fn voyage_is_labeled_by_the_exact_api_host_and_only_vault_ids_are_used_for_accounts() {
    let account = Vault::none().key(ACCOUNT);
    let mut ctx = Context {
        reporter: Some(Reporter::default()),
        owner: Owner::default(),
    };
    let vault = ApiKey::Vault(account);
    let endpoint = "https://api.voyageai.com/v1";
    let bill = ctx
        .attempt(endpoint, Some("voyage-4"), Some(&vault))
        .unwrap();
    let bill = bill.report.as_ref().unwrap();
    assert_eq!(bill.provider, "voyage");
    assert_eq!(bill.account_ref, ACCOUNT);
    assert!(serde_json::to_value(bill).unwrap().get("owner").is_none());
    let other = ctx
        .attempt(
            "https://api.voyageai.com.example.net/v1",
            Some("voyage-4"),
            Some(&vault),
        )
        .unwrap();
    assert_eq!(
        other.report.as_ref().unwrap().provider,
        "api.voyageai.com.example.net"
    );
    let literal = ApiKey::Text(Secret::new("not-an-account-id".into()));
    assert!(ctx
        .attempt(endpoint, Some("voyage-4"), Some(&literal))
        .is_none());
    ctx.reporter = None;
    assert!(ctx
        .attempt(endpoint, Some("voyage-4"), Some(&vault))
        .is_none());
}

#[tokio::test]
async fn retrieval_does_not_wait_for_a_hanging_spend_route() {
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, EMBED, false);
    let reporter = Reporter::default();
    let mut rx = route(&reporter, [], true);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let (vector, report) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(embedding.embed_search_query("query"), rx.recv())
    })
    .await
    .expect("embedding must return even while spend delivery is hanging");
    assert!(report.is_some(), "the spend route must actually be hung");
    assert_eq!(vector, Some(vec![1.0, 0.0]));
}

fn queued(reporter: &Reporter) -> String {
    let ctx = Context {
        reporter: Some(reporter.clone()),
        owner: Owner::default(),
    };
    let key = ApiKey::Vault(Vault::none().key(ACCOUNT));
    let mut receipt = ctx
        .attempt("https://api.voyageai.com/v1", Some("voyage-4"), Some(&key))
        .unwrap();
    let id = receipt.report.as_ref().unwrap().producer_ref.clone();
    receipt.finish(Some(12));
    id
}

#[tokio::test(start_paused = true)]
async fn a_retry_preserves_the_original_producer_ref_and_payload() {
    let reporter = Reporter::default();
    let mut rx = route(
        &reporter,
        [
            Delivery::Retry,
            Delivery::reply(br#"{"result":{"disposition":"exact_redelivery"}}"#),
        ],
        false,
    );
    queued(&reporter);
    let first = received(&mut rx).await;
    let second = received(&mut rx).await;
    assert_eq!(
        first["params"]["producer_ref"], second["params"]["producer_ref"],
        "retry changed producer_ref"
    );
    assert_eq!(first, second, "retry changed the report body");
    tokio::time::advance(RETRY_MAX).await;
    assert!(
        rx.try_recv().is_err(),
        "exact redelivery must stop retrying"
    );
}

#[tokio::test(start_paused = true)]
async fn overflow_drops_the_oldest_and_an_outage_logs_once_until_drained() {
    let reporter = Reporter::bounded(2);
    let capture = crate::test_log::capture();
    let mut rx = route(&reporter, [Delivery::Retry, Delivery::Retry], false);
    let oldest = queued(&reporter);
    assert_eq!(received(&mut rx).await["params"]["producer_ref"], oldest);
    let middle = queued(&reporter);
    let newest = queued(&reporter);
    assert!(rx.try_recv().is_err(), "blocked pushes must back off");
    tokio::time::advance(RETRY_FIRST).await;
    assert_eq!(received(&mut rx).await["params"]["producer_ref"], middle);
    assert_eq!(
        capture.count("Spending Tracker is not accepting spend reports"),
        1
    );
    assert_eq!(capture.count("queued spend reports drained"), 0);
    tokio::time::advance(RETRY_FIRST * 2).await;
    assert_eq!(received(&mut rx).await["params"]["producer_ref"], middle);
    assert_eq!(received(&mut rx).await["params"]["producer_ref"], newest);
    assert_eq!(capture.count("queued spend reports drained"), 1);
    assert!(capture.text().contains("delivered=2 dropped=1"));
}

#[tokio::test(start_paused = true)]
async fn terminal_refusals_are_logged_with_their_refs_and_dropped() {
    let reporter = Reporter::default();
    let capture = crate::test_log::capture();
    let mut rx = route(
        &reporter,
        [
            Delivery::reply(br#"{"result":{"disposition":"quarantined_redelivery"}}"#),
            Delivery::reply(br#"{"error":{"code":"malformed"}}"#),
        ],
        false,
    );
    let first = queued(&reporter);
    let second = queued(&reporter);
    let third = queued(&reporter);
    for expected in [&first, &second, &third] {
        assert_eq!(received(&mut rx).await["params"]["producer_ref"], *expected);
    }
    let log = capture.text();
    assert_eq!(capture.count("rejected a spend report"), 2);
    assert!(log.contains(&format!(
        "producer_ref={first} disposition=\"quarantined_redelivery\""
    )));
    assert!(log.contains(&format!("producer_ref={second} disposition=\"malformed\"")));
    assert_eq!(
        capture.count("Spending Tracker is not accepting spend reports"),
        0
    );
    assert_eq!(reporter.0.state.lock().unwrap().dropped, 2);
}
