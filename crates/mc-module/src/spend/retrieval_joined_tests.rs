use crate::config::{Config, Loader};
use crate::embedding::{circuit_tests::Endpoint, Provider};
use crate::search::rerank::{remote_scores, Reranker};
use crate::spend::test_support::{TestVault, EMBED, NO_USAGE, RERANK};
use crate::spend::*;
use crate::vault::Vault;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

#[path = "tests/verdicts.rs"]
pub(crate) mod verdicts;

const ACCOUNT: &str = "apikey:voyage";
const PROJECT: &str = "pj-search";

pub(crate) async fn configured(
    endpoint: &Endpoint,
    reporter: &Reporter,
    load_key: bool,
) -> (Provider, Reranker) {
    let settings = configured_settings(endpoint, reporter, load_key).await;
    (settings.embedding.unwrap(), settings.rerank)
}

pub(crate) async fn configured_settings(
    endpoint: &Endpoint,
    reporter: &Reporter,
    load_key: bool,
) -> crate::pass::Settings {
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
    config.resolve_for_project(None, Some(PROJECT), "", 0)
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

pub(crate) fn record(reporter: &Reporter) -> mpsc::UnboundedReceiver<Vec<u8>> {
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

pub(crate) async fn received(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Value {
    serde_json::from_slice(&received_bytes(rx).await).unwrap()
}

async fn received_bytes(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the report did not reach the stand-in route")
        .expect("the stand-in route stopped")
}

fn assert_body(mut actual: Value, model: &str, units: Option<u64>, since: u64) -> String {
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
    assert_eq!(
        actual,
        json!({
            "method": "spend.event.ingest",
            "params": {
                "producer": "magic-context",
                "provider": "127.0.0.1", "model": model, "account_ref": ACCOUNT,
                "auth_selection": ACCOUNT,
                "owner": {"project_id": PROJECT}, "measurements": [measurements],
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
    let (embedding, rerank) = configured(&endpoint, &reporter, true).await;
    let Reranker::Remote(rerank) = rerank else {
        panic!("expected a remote reranker")
    };
    let since = crate::clock_note::now_ms();

    endpoint.respond(200, EMBED, false);
    assert_eq!(
        embedding.embed_search_query("query").await,
        Some(vec![1.0, 0.0])
    );
    let embed_ref = assert_body(received(&mut rx).await, "voyage-4", Some(12), since);

    endpoint.respond(200, RERANK, false);
    assert_eq!(
        remote_scores(&rerank, "query", &["doc".into()])
            .await
            .unwrap(),
        [0.5]
    );
    let rerank_ref = assert_body(received(&mut rx).await, "rerank-2.5", Some(23), since);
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
    assert_body(received(&mut rx).await, "voyage-4", None, since);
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
    assert_body(received(&mut rx).await, "voyage-4", Some(7), since);
}

#[tokio::test]
async fn synapse_keyless_and_presend_refusals_do_not_report() {
    use crate::embedding::synapse::Link;
    use crate::ports_joined_tests::synapse::Fake;

    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = verdicts::tracker(&reporter, []);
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

    let ctx = test_support::context(Some(reporter.clone()), None);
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
    assert!(test_support::queue_is_empty(&reporter));
    assert!(
        budget.try_recv().is_err(),
        "free calls must not request a verdict"
    );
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

#[tokio::test]
async fn the_search_behind_a_hint_is_asked_for_and_billed_to_the_fonso_who_got_the_message() {
    use cortexkit_role_compaction::read::SessionRef;
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut verdicts = test_support::tracker(
        &reporter,
        [test_support::Answer::Reply(test_support::ALLOW)],
    );
    let mut reports = record(&reporter);
    let mut settings = configured_settings(&endpoint, &reporter, true).await;
    settings.auto_search.enabled = true;
    settings.auto_search.min_prompt_chars = 1;
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let module = crate::module::Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("connection.json"),
            Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
        ),
        settings,
        Some(db),
        None,
    );
    let route = crate::route::Route {
        session: SessionRef::new("runner", "host", "hinted"),
        project: None,
        workdir: None,
        paying_agent: Some("agent-example".into()),
        chat_scope: None,
        agent_id: Some("agent-example".into()),
    };
    module
        .setup(
            route.clone(),
            SetupRequest::new(
                "head",
                ModelRef::new("test", "test"),
                100_000,
                1_000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                Vec::new(),
                1,
            ),
        )
        .unwrap();
    endpoint.respond(200, EMBED, false);
    module
        .pre_user_on_route(&route, "How do workspace facts reach the search index?", 1)
        .await;

    let verdict = verdicts.try_recv().expect("the search asks before it pays");
    assert_eq!(verdict["params"]["agent_id"], "agent-example");
    let report = received(&mut reports).await;
    assert_eq!(report["params"]["owner"]["agent_id"], "agent-example");
}
