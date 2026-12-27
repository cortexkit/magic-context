use super::*;
use cortexkit_role_budget as contract;

pub(crate) const ALLOW: &str = r#"{"result":{"decision":"allow","hold_id":"example-hold","hold_expires_at_ms":1767342600000}}"#;
pub(crate) const REFUSE: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"project","period":"day","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;

pub(crate) const REFUSE_OVERALL: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"overall","period":"month","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;
pub(crate) const REFUSE_CREDENTIAL: &str = r#"{"result":{"decision":"refuse","limit":{"scope":"sign_in","id":"apikey:voyage","period":"day","limit_nanos":1000,"spent_nanos":1000,"resets_at_ms":1767398400000}}}"#;

pub(crate) enum Answer {
    Reply(&'static str),
    Absent,
    Down,
    Hang,
}

struct Tracker {
    seen: mpsc::UnboundedSender<Value>,
    answers: Mutex<VecDeque<Answer>>,
    installed: Option<crate::spend::Tracker>,
}

#[async_trait::async_trait]
impl budget::Route for Tracker {
    async fn call(&self, body: Vec<u8>, _: Duration) -> Result<Vec<u8>, budget::RouteFailure> {
        let body: Value = serde_json::from_slice(&body).unwrap();
        self.seen.send(body.clone()).unwrap();
        if body["method"] == "budget.release" {
            return Ok(br#"{"result":{"released":true}}"#.to_vec());
        }
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra verdict call");
        match answer {
            Answer::Reply(bytes) => Ok(bytes.as_bytes().to_vec()),
            Answer::Absent => Err(budget::RouteFailure::NotInstalled),
            Answer::Down => Err(budget::RouteFailure::Unavailable),
            Answer::Hang => std::future::pending().await,
        }
    }

    async fn tracker(&self) -> Option<crate::spend::Tracker> {
        self.installed
    }
}

/// A tracker from before it said whether limits exist.
pub(crate) fn tracker(
    reporter: &Reporter,
    answers: impl IntoIterator<Item = Answer>,
) -> mpsc::UnboundedReceiver<Value> {
    tracker_that(reporter, Some(crate::spend::Tracker::Missing), answers)
}

/// `installed` is what the service says about a tracker that knows the word.
pub(crate) fn tracker_that(
    reporter: &Reporter,
    installed: Option<crate::spend::Tracker>,
    answers: impl IntoIterator<Item = Answer>,
) -> mpsc::UnboundedReceiver<Value> {
    let (seen, requests) = mpsc::unbounded_channel();
    reporter.bind_budget(Tracker {
        seen,
        answers: Mutex::new(answers.into_iter().collect()),
        installed,
    });
    requests
}

#[test]
fn all_tracker_samples_decode_with_the_wire_types() {
    use contract::{CardPolicy, Verdict};
    macro_rules! sample {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../testdata/budget-card-never-v1/",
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

#[tokio::test]
async fn allow_makes_both_calls_and_ingests_their_matching_request_ids() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW), Answer::Reply(ALLOW)]);
    let mut spend = record(&reporter);
    let (embedding, rerank) = configured(&endpoint, &reporter, true).await;
    let Reranker::Remote(rerank) = rerank else {
        panic!("expected a remote reranker")
    };
    endpoint.respond(200, EMBED, false);
    assert!(embedding.embed_search_query("query").await.is_some());
    endpoint.respond(200, RERANK, false);
    assert_eq!(
        remote_scores(&rerank, "query", &["doc".into()])
            .await
            .unwrap(),
        [0.5]
    );
    let mut ids = Vec::new();
    for kind in ["embedding", "search"] {
        let request = budget.try_recv().expect("missing pre-call verdict");
        let params = &request["params"];
        assert_eq!(params["project_id"], PROJECT);
        assert_eq!(params["credential_id"], ACCOUNT);
        assert!(params.get("agent_id").is_none());
        assert_eq!(params["card"], "never");
        assert_eq!(params["kind"], kind);
        assert!(params.get("est_cost_nanos").is_none());
        let report = received(&mut spend).await;
        assert_eq!(report["params"]["budget_request_id"], params["request_id"]);
        ids.push(params["request_id"].clone());
    }
    assert_ne!(ids[0], ids[1]);
    assert!(budget.try_recv().is_err());
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_allowed_failed_call_releases_its_hold() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW)]);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    endpoint.respond(503, "{}", false);
    assert!(embedding.embed_search_query("query").await.is_none());
    assert_eq!(
        received_budget(&mut budget).await["method"],
        "budget.verdict"
    );
    assert_eq!(
        received_budget(&mut budget).await,
        json!({"method":"budget.release","params":{"hold_id":"example-hold"}})
    );
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancellation_before_provider_success_releases_the_hold() {
    let mut endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(ALLOW)]);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    {
        let query = embedding.embed_search_query("query");
        tokio::pin!(query);
        tokio::select! {
            () = endpoint.read_request() => {},
            _ = &mut query => panic!("the paid call must be in flight before cancellation"),
        }
    }
    assert_eq!(
        received_budget(&mut budget).await["method"],
        "budget.verdict"
    );
    assert_eq!(
        received_budget(&mut budget).await["params"]["hold_id"],
        "example-hold"
    );
}

async fn received_budget(rx: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn absent_tracker_still_sends_and_does_not_invent_a_hold() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Absent]);
    let mut spend = record(&reporter);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    endpoint.respond(200, EMBED, false);
    assert!(embedding.embed_search_query("query").await.is_some());
    assert_eq!(budget.try_recv().unwrap()["method"], "budget.verdict");
    assert!(received(&mut spend).await["params"]
        .get("budget_request_id")
        .is_none());
}

#[tokio::test]
async fn an_old_tracker_lets_searches_go_ahead_and_logs_its_card_refusal_once() {
    const OLD: &str =
        r#"{"code":"malformed","message":"Malformed budget request","detail":{"field":"card"}}"#;
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(OLD), Answer::Reply(OLD)]);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let capture = crate::test_log::capture();
    for _ in 0..2 {
        endpoint.respond(200, EMBED, false);
        assert!(embedding.embed_search_query("query").await.is_some());
        assert_eq!(budget.try_recv().unwrap()["params"]["card"], "never");
    }
    assert_eq!(capture.count("Spending Tracker rejected card=never"), 1);
    assert_eq!(capture.count(NO_ANSWER), 0, "this tracker did answer");
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 2);
}

const NO_ANSWER: &str = "Spending Tracker did not answer a spending check";

#[tokio::test]
async fn a_silent_tracker_lets_searches_go_ahead_and_each_outage_is_logged_once() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let answers = [
        Answer::Hang,
        Answer::Reply("not an answer"),
        Answer::Reply(r#"{"code":"internal","message":"broken"}"#),
        Answer::Down,
        Answer::Reply(ALLOW),
        Answer::Down,
    ];
    let outages = [1, 1, 1, 1, 1, 2];
    let mut budget = tracker(&reporter, answers);
    let mut spend = record(&reporter);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let capture = crate::test_log::capture();
    for outages in outages {
        endpoint.respond(200, EMBED, false);
        assert!(embedding.embed_search_query("query").await.is_some());
        assert_eq!(capture.count(NO_ANSWER), outages);
        // The tracker may have placed a hold before its answer got lost.
        assert_eq!(
            received(&mut spend).await["params"]["budget_request_id"],
            budget.try_recv().unwrap()["params"]["request_id"]
        );
    }
}

/// When the limits that [`REFUSE`] and [`REFUSE_OVERALL`] name end.
const ENDS: u64 = 1_767_398_400_000;

#[tokio::test]
async fn a_refusal_holds_through_silence_until_its_period_ends_or_an_allow_comes() {
    use crate::{embedding::SearchFailure, spend::Limit};
    const NEEDS_PRICE: &str = r#"{"code":"malformed","message":"Malformed budget request","detail":{"field":"est_cost_nanos"}}"#;
    // Not a decision this build knows, and it isn't an allow.
    const LATER: &str = r#"{"result":{"decision":"paused"}}"#;
    let before = ENDS - 1;
    for (name, last, limit, now, holds) in [
        ("project", REFUSE, Limit::Project, before, true),
        ("overall", REFUSE_OVERALL, Limit::Overall, before, true),
        ("its period is over", REFUSE, Limit::Project, ENDS, false),
        ("no period named", LATER, Limit::Other, ENDS, true),
    ] {
        for silence in [
            Answer::Down,
            Answer::Reply("not an answer"),
            Answer::Reply(NEEDS_PRICE),
        ] {
            let endpoint = Endpoint::hanging().await;
            let reporter = Reporter::default();
            let _budget = tracker(
                &reporter,
                [
                    Answer::Reply(last),
                    silence,
                    Answer::Absent,
                    Answer::Reply(last),
                    Answer::Reply(ALLOW),
                    Answer::Down,
                ],
            );
            let (embedding, _) = configured(&endpoint, &reporter, true).await;
            let ask = async || {
                endpoint.respond(200, EMBED, false);
                embedding.search_query_outcome("query").await.0
            };
            crate::clock_note::set_test_now(Some(now));
            let held = Err(SearchFailure::Budget(limit));
            let spent = Ok(vec![1.0, 0.0]);
            assert_eq!(ask().await, held, "{name}");
            let silent = ask().await;
            assert_eq!(
                silent,
                if holds { held.clone() } else { spent.clone() },
                "{name}"
            );
            // The daemon knows that no tracker is installed: nobody has limits.
            assert_eq!(ask().await, spent, "{name}");
            assert_eq!(ask().await, held, "{name}");
            assert_eq!(ask().await, spent, "{name}");
            assert_eq!(ask().await, spent, "{name}: an allow lifts the refusal");
            crate::clock_note::set_test_now(None);
        }
    }
}

/// A limit counts every kind of paid call, so what it refused once stays
/// refused for all calls it covers, also for those never asked about before.
#[tokio::test]
async fn a_held_refusal_covers_what_its_limit_covers() {
    for (refusal, other_project_too) in [(REFUSE, false), (REFUSE_OVERALL, true)] {
        let endpoint = Endpoint::hanging().await;
        let reporter = Reporter::default();
        let _budget = tracker(
            &reporter,
            [
                Answer::Reply(refusal),
                Answer::Down,
                Answer::Down,
                Answer::Down,
            ],
        );
        let (embedding, rerank) = configured(&endpoint, &reporter, true).await;
        let Reranker::Remote(rerank) = rerank else {
            panic!("expected a remote reranker")
        };
        crate::clock_note::set_test_now(Some(ENDS - 1));
        assert!(embedding.embed_search_query("query").await.is_none());
        assert!(embedding.embed_search_query("query").await.is_none());
        assert!(remote_scores(&rerank, "query", &["doc".into()])
            .await
            .is_err());
        assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);
        let mut other = embedding.clone();
        other.set_spend_project(Some("pj-other"));
        endpoint.respond(200, EMBED, false);
        assert_eq!(
            other.embed_search_query("query").await.is_none(),
            other_project_too
        );
        crate::clock_note::set_test_now(None);
    }
}

#[tokio::test]
async fn background_embedding_waits_for_a_silent_tracker() {
    for answer in [
        Answer::Hang,
        Answer::Reply("not an answer"),
        Answer::Reply(
            r#"{"code":"malformed","message":"Malformed budget request","detail":{"field":"card"}}"#,
        ),
        Answer::Down,
    ] {
        let endpoint = Endpoint::hanging().await;
        let reporter = Reporter::default();
        let _budget = tracker(&reporter, [answer]);
        let (embedding, _) = configured(&endpoint, &reporter, true).await;
        let capture = crate::test_log::capture();
        assert!(embedding
            .embed_documents(&["memory".into()])
            .await
            .is_none());
        assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);
        assert_eq!(
            capture.count("Spending Tracker deferred background embedding"),
            1
        );
        assert_eq!(capture.count(NO_ANSWER), 0, "nothing went ahead");
    }
}

#[tokio::test]
async fn a_tracker_that_needs_a_price_lets_retrieval_go_ahead_and_logs_once() {
    const OLD: &str = r#"{"code":"malformed","message":"Malformed budget request","detail":{"field":"est_cost_nanos"}}"#;
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(OLD), Answer::Reply(OLD)]);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let capture = crate::test_log::capture();
    for _ in 0..2 {
        endpoint.respond(200, EMBED, false);
        assert!(embedding.embed_search_query("query").await.is_some());
        assert!(budget.try_recv().unwrap()["params"]
            .get("est_cost_nanos")
            .is_none());
    }
    assert_eq!(capture.count("too old for a request without a price"), 1);
}

#[test]
fn unpriced_samples_read_as_the_tracker_and_this_module_mean_them() {
    macro_rules! sample {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../testdata/budget-unpriced-v1/",
                $name,
                ".json"
            )))
            .unwrap()
        };
    }
    for (sample, decision) in [
        (sample!("allow-with-hold"), "allow"),
        (sample!("allow-repeat"), "allow"),
        (sample!("refuse-at-limit"), "refuse"),
        (sample!("pending-at-limit"), "pending"),
    ] {
        assert!(matches!(
            contract::decode_verdict_ask(&sample["request"]["params"]).unwrap(),
            contract::VerdictAsk::Unpriced(_)
        ));
        let verdict = budget::decode(sample["reply"].to_string().as_bytes()).unwrap();
        assert_eq!(serde_json::to_value(verdict).unwrap()["decision"], decision);
    }
    let refused = sample!("malformed-null-estimate");
    let error: subc_protocol::ErrorBody = serde_json::from_value(refused["reply"].clone()).unwrap();
    assert_eq!(
        budget::too_old(&error.code, error.detail.as_ref()),
        Some(budget::TooOld::NoEstimate)
    );
}

#[tokio::test(start_paused = true)]
async fn refused_background_drain_stops_and_backs_off_without_repeated_logs() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(REFUSE), Answer::Reply(REFUSE)]);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    let capture = crate::test_log::capture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let db = crate::context_db::ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
             VALUES(1,'project',?1,'swe:architecture','ARCHITECTURE','missing vector','h',1,1,1,1)",
            [PROJECT],
        ).unwrap();
    });
    let plan = crate::upkeep::Plan {
        memory: true,
        embedding: Some(embedding),
        git: None,
    };
    let round = || crate::upkeep::run_project(&db, PROJECT, dir.path(), &plan, &|| 1);
    assert_eq!(round().await.memories_embedded, 0);
    assert_eq!(budget.try_recv().unwrap()["method"], "budget.verdict");
    for _ in 0..10 {
        assert_eq!(round().await.memories_embedded, 0);
    }
    tokio::time::advance(Duration::from_millis(999)).await;
    assert_eq!(round().await.memories_embedded, 0);
    assert!(budget.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(round().await.memories_embedded, 0);
    assert_eq!(budget.try_recv().unwrap()["method"], "budget.verdict");
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(round().await.memories_embedded, 0);
    assert!(budget.try_recv().is_err());
    assert_eq!(
        capture.count("Spending Tracker deferred background embedding"),
        1
    );
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);
}

const FREE: &str = r#"{"result":{"decision":"allow","limits":"none"}}"#;
const SET: &str = r#"{"result":{"decision":"allow","limits":"set"}}"#;

/// The person's limit holds while the tracker restarts, and without one
/// nobody notices the restart.
#[tokio::test]
async fn while_the_tracker_is_away_its_last_word_decides() {
    use crate::embedding::SearchFailure;
    use crate::spend::{Limit, Tracker::Installed};
    for (name, last, goes_ahead) in [
        ("no limit", Some(FREE), true),
        ("a limit that doesn't stop this call", Some(SET), false),
        ("a word from before it said more", Some(ALLOW), false),
        ("no word yet", None, false),
    ] {
        for silence in [Answer::Down, Answer::Hang, Answer::Absent] {
            let endpoint = Endpoint::hanging().await;
            let reporter = Reporter::default();
            let answers = last.map(Answer::Reply).into_iter().chain([silence]);
            let _budget = tracker_that(&reporter, Some(Installed), answers);
            let (embedding, _) = configured(&endpoint, &reporter, true).await;
            let ask = async || {
                endpoint.respond(200, EMBED, false);
                embedding.search_query_outcome("query").await.0
            };
            if last.is_some() {
                assert!(ask().await.is_ok(), "{name}");
            }
            let capture = crate::test_log::capture();
            let answer = ask().await;
            if goes_ahead {
                assert!(answer.is_ok(), "{name}: {answer:?}");
            } else {
                assert_eq!(
                    answer,
                    Err(SearchFailure::Budget(Limit::Unchecked)),
                    "{name}"
                );
                assert_eq!(capture.count("go ahead"), 0, "{name}");
            }
        }
    }
}

/// A refusal in a word that we can't read shows a limit, too.
#[tokio::test]
async fn an_unreadable_refusal_ends_the_word_that_no_limit_applies() {
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let later = r#"{"result":{"decision":"a later word"}}"#;
    let answers = [Answer::Reply(FREE), Answer::Reply(later), Answer::Down];
    let _budget = tracker_that(&reporter, Some(crate::spend::Tracker::Installed), answers);
    let (embedding, _) = configured(&endpoint, &reporter, true).await;
    for goes_ahead in [true, false, false] {
        endpoint.respond(200, EMBED, false);
        let answer = embedding.search_query_outcome("query").await.0;
        assert_eq!(answer.is_ok(), goes_ahead, "{answer:?}");
    }
}

#[tokio::test]
async fn background_embedding_goes_on_where_no_limit_exists_and_waits_elsewhere() {
    for (last, goes_ahead) in [(FREE, true), (SET, false)] {
        let endpoint = Endpoint::hanging().await;
        let reporter = Reporter::default();
        let answers = [Answer::Reply(last), Answer::Down];
        let _budget = tracker_that(&reporter, Some(crate::spend::Tracker::Installed), answers);
        let (embedding, _) = configured(&endpoint, &reporter, true).await;
        endpoint.respond(200, EMBED, false);
        let texts = ["memory".to_owned()];
        assert!(embedding.embed_documents(&texts).await.is_some());
        endpoint.respond(200, EMBED, false);
        assert_eq!(
            embedding.embed_documents(&texts).await.is_some(),
            goes_ahead,
            "{last}"
        );
    }
}
