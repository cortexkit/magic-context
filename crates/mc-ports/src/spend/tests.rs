use super::*;
use crate::embedding::circuit_tests::Endpoint;
use crate::vault::{Secret, Vault};
use serde_json::json;
use tokio::sync::mpsc;

#[path = "tests/samples.rs"]
mod samples;

const ACCOUNT: &str = "apikey:voyage";

use cortexkit_role_budget as contract;

#[tokio::test]
async fn rerank_limit_still_blocks_embedding_when_the_tracker_is_away() {
    use super::test_support::{tracker_that, Answer};
    use contract::CatalogAnswer;
    let reporter = Reporter::default();
    let mut budget = tracker_that(
        &reporter,
        Some(CatalogAnswer::LimitsKnown),
        [
            Answer::Reply(r#"{"result":{"decision":"allow","limits":"none"}}"#),
            Answer::Reply(
                r#"{"result":{"decision":"refuse","limits":"set","limit":{"scope":"overall","period":"month","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":18446744073709551615}}}"#,
            ),
            Answer::Down,
        ],
    );
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, "{}", false);
    let ctx = Context {
        reporter: Some(reporter),
        owner: Owner::new(Some("pj-example"), None),
    };
    let key = ApiKey::Vault(Vault::none().key(ACCOUNT));
    let send = async |work| {
        let request = crate::embedding::client_for(&endpoint.url)
            .unwrap()
            .post(&endpoint.url);
        let model = if matches!(work, Retrieval::Embedding { .. }) {
            "embed"
        } else {
            "rerank"
        };
        ctx.send(&endpoint.url, Some(model), Some(&key), work, request)
            .await
    };
    let texts = ["test".into()];
    let embed = || Retrieval::Embedding {
        inputs: &texts,
        background: false,
    };
    assert_eq!(send(embed()).await.unwrap().status(), 200);
    for next in [
        Retrieval::Rerank {
            query: "test",
            documents: &texts,
        },
        embed(),
    ] {
        assert!(matches!(
            send(next).await,
            Err(SendError::Budget(Blocked::Refused(Limit::Overall)))
        ));
    }
    for _ in 0..3 {
        assert_eq!(budget.try_recv().unwrap()["params"]["kind"], "embedding");
    }
    assert_eq!(
        endpoint
            .connections
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[test]
fn all_tracker_samples_decode_with_the_wire_types() {
    use contract::{CardPolicy, Verdict};
    macro_rules! sample {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../mc-module/testdata/budget-card-never-v1/",
                $name,
                ".json"
            )))
            .unwrap()
        };
    }
    let original = sample!("role-budget-verdict-request-card-never");
    let request = contract::validate_verdict_request(&original).unwrap();
    assert_eq!(request.card, Some(CardPolicy::Never));
    let original = sample!("role-budget-verdict-refuse-card-never");
    let upstream = json!({"result":original});
    assert!(matches!(
        budget::decode(&upstream.to_string().into_bytes()),
        Ok(Verdict::Refuse { .. })
    ));
    let allow = sample!("allow-with-hold");
    let linked = sample!("ingest-linked-spend");
    let release = sample!("release-hold");
    for (sample, decision, card) in [
        (allow.clone(), "allow", Some(CardPolicy::Never)),
        (sample!("refuse-no-card"), "refuse", Some(CardPolicy::Never)),
        (
            sample!("refuse-at-limit"),
            "refuse",
            Some(CardPolicy::Never),
        ),
        (sample!("pending-without-policy"), "pending", None),
    ] {
        assert_eq!(sample["request"]["method"], contract::VERDICT);
        let req = contract::validate_verdict_request(&sample["request"]["params"]).unwrap();
        assert!(req.agent_id.is_none());
        assert_eq!(req.card, card);
        let verdict = budget::decode(sample["reply"].to_string().as_bytes()).unwrap();
        assert_eq!(serde_json::to_value(verdict).unwrap()["decision"], decision);
    }
    for sample in [
        sample!("malformed-unknown-card"),
        sample!("malformed-media-card"),
    ] {
        let request = contract::validate_verdict_request(&sample["request"]["params"]);
        assert_eq!(request.unwrap_err().field, "card");
        // An established route returns these ErrorBody samples outside the reply envelope.
        let error: subc_protocol::ErrorBody =
            serde_json::from_value(sample["reply"].clone()).unwrap();
        assert_eq!(
            budget::too_old(&error.code, error.detail.as_ref()),
            Some(budget::TooOld::Card)
        );
    }
    assert_eq!(release["request"]["method"], contract::RELEASE);
    let req: contract::ReleaseRequest =
        serde_json::from_value(release["request"]["params"].clone()).unwrap();
    assert_eq!(req.hold_id, allow["reply"]["result"]["hold_id"]);
    assert!(
        contract::decode_release_reply(release["reply"].to_string().as_bytes())
            .unwrap()
            .released
    );
    assert_eq!(linked["request"]["method"], INGEST);
    let report: Report = serde_json::from_value(linked["request"]["params"].clone()).unwrap();
    assert_eq!(
        report.budget_request_id.as_deref(),
        allow["request"]["params"]["request_id"].as_str()
    );
    assert!(matches!(
        Delivery::reply(linked["reply"].to_string().as_bytes()),
        Delivery::Delivered
    ));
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

fn record(reporter: &Reporter) -> mpsc::UnboundedReceiver<Vec<u8>> {
    route(reporter, [], false)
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
