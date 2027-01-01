//! The Synapse embedding provider against a stand-in Synapse, reached the
//! way the module reaches the real one: through a runner client's Synapse
//! calls ([`RunnerClient::synapse_embedding_call`]).

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

use crate::client::{Child, ClientError, RunnerClient};
use crate::embedding::synapse::test_support::*;
use crate::embedding::synapse::*;
use crate::embedding::{Provider, SearchFailure};
use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};

const REMOTE: &str = "fed:0123456789abcdef0123456789abcdef:synapse";
pub(crate) const DEFAULT_MODEL: &str = "qwen3-embedding-0.6b";

/// Counts a text's tokens.
type Count = fn(&str) -> usize;

/// A Synapse module named `module`. `models.list` answers with `catalog`
/// (refused as an unregistered module is while it is `None`); each vector
/// is `[bytes of the text, 1]`, so a test can tell which text it came from. A
/// text that starts with `wide` gets one number more.
pub(crate) struct Fake {
    module: &'static str,
    catalog: Mutex<Option<Vec<Value>>>,
    details: Mutex<Option<Value>>,
    details_delay: Mutex<Duration>,
    list_delay: Mutex<Duration>,
    /// Refusals each method gives before it answers, in order.
    refusals: Mutex<HashMap<&'static str, VecDeque<Refusal>>>,
    /// The fingerprint replies name instead of the required one.
    served: Mutex<Option<String>>,
    /// When set, `embed.batch` answers with a job whose rows `embed.result`
    /// serves this many to a page, in the shape of Synapse's recorded
    /// replies ([`job_reply`], [`page_reply`]).
    page: Option<usize>,
    /// Each job's fingerprint and rows, by job id.
    jobs: Mutex<HashMap<String, (String, Vec<Value>)>>,
    /// When set, `embed.batch` answers with this reply, a job id, and
    /// `embed.result` answers with [`Fake::results`].
    job: Mutex<Option<Value>>,
    /// The replies `embed.result` gives, in order, for a scripted job.
    results: Mutex<VecDeque<Result<Value, Refusal>>>,
    /// How long the next `embed.batch` calls take, in order; none left is no
    /// time at all.
    batch_times: Mutex<VecDeque<Duration>>,
    /// The `embed.batch` call that is refused, counted from the first, and the
    /// code it is refused with.
    refuse_at: Mutex<Option<(usize, &'static str)>>,
    /// How many tokens a text has. `embed.batch` refuses the whole batch for
    /// the first text over 8,192, as Synapse does.
    tokens: Mutex<Option<Count>>,
    /// The computer runs on battery: texts that can wait are refused.
    on_battery: Mutex<bool>,
    /// That refusal doesn't name the item.
    nameless: Mutex<bool>,
    /// Every call, as (module, method, params, when).
    calls: Mutex<Vec<(String, String, Value, Instant)>>,
}

impl Fake {
    pub(crate) fn serving(rows: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            module: "synapse",
            catalog: Mutex::new(Some(rows)),
            details: Mutex::new(None),
            details_delay: Mutex::default(),
            list_delay: Mutex::default(),
            refusals: Mutex::default(),
            served: Mutex::default(),
            page: None,
            jobs: Mutex::default(),
            job: Mutex::default(),
            results: Mutex::default(),
            batch_times: Mutex::default(),
            refuse_at: Mutex::default(),
            tokens: Mutex::default(),
            on_battery: Mutex::default(),
            nameless: Mutex::default(),
            calls: Mutex::default(),
        })
    }

    pub(crate) fn refuse(&self, method: &'static str, refusal: Refusal) {
        self.refusals
            .lock()
            .unwrap()
            .entry(method)
            .or_default()
            .push_back(refusal);
    }

    /// The calls made, as (module, method).
    fn methods(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(module, method, _, _)| (module.clone(), method.clone()))
            .collect()
    }

    /// The params of every call to `method`.
    pub(crate) fn params(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, called, _, _)| called == method)
            .map(|(_, _, params, _)| params.clone())
            .collect()
    }

    /// When each call to `method` was made.
    fn times(&self, method: &str) -> Vec<Instant> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, called, _, _)| called == method)
            .map(|(_, _, _, at)| *at)
            .collect()
    }

    fn answer(&self, method: &str, params: &Value) -> Result<Value, Refusal> {
        let fingerprint = self.served.lock().unwrap().clone().unwrap_or_else(|| {
            params["required_fingerprint"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        });
        let vector = |text: &Value| {
            let text = text.as_str().unwrap();
            if text.starts_with("wide") {
                json!([text.len(), 1, 1])
            } else {
                json!([text.len(), 1])
            }
        };
        match method {
            "models.list" => match &*self.catalog.lock().unwrap() {
                Some(rows) => Ok(json!({"result": {"table_epoch": 2, "models": rows}})),
                None => Err(Refusal::new("unknown_module")),
            },
            "models.catalog" => {
                let runnable = json!({"task": "embed", "runnable_here": true});
                assert!([json!({}), runnable].contains(params), "{params}");
                self.details
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| Refusal::new("unknown_method"))
            }
            "embed.query" => Ok(json!({"result": {
                "fingerprint": fingerprint,
                "table_epoch": 2,
                "vectors": [{"id": params["id"], "vector": vector(&params["text"])}],
            }})),
            "embed.batch" => {
                if *self.on_battery.lock().unwrap() && params["can_wait"] == true {
                    return Err(Refusal::new("on_battery"));
                }
                if let Some(job) = &*self.job.lock().unwrap() {
                    return Ok(job.clone());
                }
                if let Some(tokens) = *self.tokens.lock().unwrap() {
                    let items = params["items"].as_array().unwrap();
                    let count = |item: &Value| tokens(item["text"].as_str().unwrap());
                    if let Some(item) = items.iter().find(|item| count(item) > 8192) {
                        // The engine puts this refusal in the reply's
                        // `result.error`, with the item's id in `details`.
                        let mut details = json!({"max_tokens": 8192, "tokens": count(item)});
                        if !*self.nameless.lock().unwrap() {
                            details["item_id"] = item["id"].clone();
                        }
                        return Ok(json!({"result": {"error": {
                            "class": "permanent",
                            "code": "sequence_too_long",
                            "details": details,
                            "message": "too long",
                            "safe_to_retry_same_request": false,
                        }}}));
                    }
                }
                let rows: Vec<Value> = params["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| json!({"id": item["id"], "vector": vector(&item["text"])}))
                    .collect();
                if self.page.is_none() {
                    return Ok(
                        json!({"result": {"fingerprint": fingerprint, "table_epoch": 2, "vectors": rows}}),
                    );
                }
                let mut jobs = self.jobs.lock().unwrap();
                let job = format!("job-{}", jobs.len());
                jobs.insert(job.clone(), (fingerprint, rows));
                Ok(job_reply(&job))
            }
            "embed.result" if self.job.lock().unwrap().is_some() => {
                self.results.lock().unwrap().pop_front().unwrap_or_else(|| {
                    panic!("embed.result asked more often than scripted: {params}")
                })
            }
            "embed.result" => {
                // A finished job: every page is committed, and a page past
                // the last is a bad request, as `page-out-of-range.json`.
                let job = params["job_id"].as_str().unwrap();
                let (fingerprint, rows) = self.jobs.lock().unwrap()[job].clone();
                let size = self.page.unwrap();
                let count = rows.len().div_ceil(size);
                let page = params["page"].as_u64().unwrap_or(0) as usize;
                if page >= count {
                    return Err(Refusal::new("invalid_request"));
                }
                let end = (page * size + size).min(rows.len());
                Ok(page_reply(
                    job,
                    &fingerprint,
                    "done",
                    page,
                    count,
                    rows[page * size..end].to_vec(),
                ))
            }
            _ => Err(Refusal::new("unknown_method")),
        }
    }
}

impl RunnerClient for Fake {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(Vec::new(), Head::new()))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::new())
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Ok(SendReply::new("pending"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Ok(SendReply::new("pending"))
    }

    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        Err(ClientError::new(format!("no run {}", request.run_id)))
    }

    async fn synapse_embedding_call(
        &self,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Refusal> {
        self.calls.lock().unwrap().push((
            module.to_owned(),
            method.to_owned(),
            params.clone(),
            Instant::now(),
        ));
        if module != self.module {
            return Err(Refusal::new("unknown_module"));
        }
        let delay = match method {
            "models.list" => *self.list_delay.lock().unwrap(),
            "models.catalog" => {
                assert_eq!(timeout, CATALOG_DEADLINE);
                *self.details_delay.lock().unwrap()
            }
            "embed.batch" => self
                .batch_times
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default(),
            _ => Duration::ZERO,
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let calls = self.params("embed.batch").len();
        if let Some((_, code)) = self
            .refuse_at
            .lock()
            .unwrap()
            .take_if(|(at, _)| method == "embed.batch" && *at == calls)
        {
            return Err(Refusal::new(code));
        }
        let queued = self
            .refusals
            .lock()
            .unwrap()
            .get_mut(method)
            .and_then(VecDeque::pop_front);
        match queued {
            Some(refusal) => Err(refusal),
            None => self.answer(method, &params),
        }
    }
}

/// Synapse's recorded `embed.batch` and `embed.result` exchanges (see the
/// folder's README).
const SAMPLES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/synapse-embed-result-v1"
);

/// Sample `name` (`queued` for `queued.json`): its request and response.
fn sample(name: &str) -> Value {
    let path = format!("{SAMPLES}/{name}.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// `embed.batch`'s answer when it takes the batch as job `job`: the reply
/// in `batch-job.json`, with the job id the sample normalized replaced.
fn job_reply(job: &str) -> Value {
    let mut reply = sample("batch-job")["response"].clone();
    reply["result"]["job_id"] = json!(job);
    reply
}

/// A committed page of job `job` holding `rows`, built from
/// `done-page-0.json` with the members that differ replaced.
fn page_reply(
    job: &str,
    fingerprint: &str,
    state: &str,
    page: usize,
    count: usize,
    rows: Vec<Value>,
) -> Value {
    let mut reply = sample("done-page-0")["response"].clone();
    let result = &mut reply["result"];
    result["job_id"] = json!(job);
    result["fingerprint"] = json!(fingerprint);
    result["state"] = json!(state);
    result["page"] = json!(page);
    result["page_count"] = json!(count);
    result["pages_available"] = json!(count);
    result["truncation_disclosures"] = json!(vec![
        json!({"effective_tokens": 1, "submitted_tokens": 1, "truncated": false});
        rows.len()
    ]);
    result["real_token_counts"] = json!(vec![1; rows.len()]);
    result["vectors"] = json!(rows);
    reply
}

/// Lanes `-ane`, `-metal`, `-cuda` and `-vulkan` of `model`, admitted as
/// `admitted` says, with fingerprints `a` to `d` and one task default.
pub(crate) fn lanes(model: &str, admitted: [bool; 4]) -> Vec<Value> {
    let default = admitted.iter().position(|&enabled| enabled).unwrap_or(0);
    let mut rows: Vec<_> = LANE_ORDER
        .iter()
        .zip(admitted)
        .zip(['a', 'b', 'c', 'd'])
        .map(|((suffix, admitted), fingerprint)| {
            lane(&format!("{model}-{suffix}"), admitted, fingerprint)
        })
        .collect();
    rows[default]["default_for_task"] = json!("embed");
    rows
}

fn resolve(user: Value, project: Value) -> Option<Provider> {
    Provider::from_tiers(&user, &project, Path::new("/u"))
}

fn synapse(provider: Option<Provider>) -> Synapse {
    match provider {
        Some(Provider::Synapse(provider)) => provider,
        other => panic!("not a Synapse provider: {other:?}"),
    }
}

/// The default provider, calling `fake` through `link`.
pub(crate) fn linked(link: &Arc<Link>) -> Provider {
    resolve(json!({}), json!({}))
        .unwrap()
        .with_synapse_link(link)
}

#[test]
fn local_synapse_and_unset_resolve_to_synapse_and_off_to_none() {
    for user in [
        json!({}),
        json!({"embedding": {}}),
        json!({"embedding": {"provider": "local"}}),
        json!({"embedding": {"provider": "synapse"}}),
    ] {
        let provider = synapse(resolve(user.clone(), json!({})));
        assert_eq!(provider.module(), "synapse", "{user}");
        assert_eq!(provider.model(), "", "{user}");
    }
    let named = synapse(resolve(
        json!({"embedding": {"provider": "synapse", "model": "gte-modernbert-base", "module": REMOTE}}),
        json!({}),
    ));
    assert_eq!(
        (named.module(), named.model()),
        (REMOTE, "gte-modernbert-base")
    );
    assert!(resolve(json!({"embedding": {"provider": "off"}}), json!({})).is_none());
    assert!(resolve(
        json!({"embedding": {"provider": "off", "module": REMOTE}}),
        json!({"embedding": {"provider": "synapse"}})
    )
    .is_none());
}

#[test]
fn only_the_user_names_the_module_and_a_project_cannot() {
    // A project can't pick a module, nor switch the provider, whatever the
    // user chose.
    for user in [json!({}), json!({"embedding": {"provider": "local"}})] {
        let provider = synapse(resolve(
            user,
            json!({"embedding": {"provider": "synapse", "module": REMOTE}}),
        ));
        assert_eq!(provider.module(), "synapse");
    }
    let provider = synapse(resolve(
        json!({"embedding": {"module": REMOTE}}),
        json!({"embedding": {"module": "fed:ffffffffffffffffffffffffffffffff:synapse"}}),
    ));
    assert_eq!(provider.module(), REMOTE);
    let endpoint = resolve(
        json!({}),
        json!({"embedding": {"provider": "openai-compatible", "endpoint": "https://e.invalid/v1", "model": "m"}}),
    );
    assert!(
        matches!(endpoint, Some(Provider::Synapse(_))),
        "{endpoint:?}"
    );
    // A malformed module keeps the default, and the user's file says so.
    let user = json!({"embedding": {"module": "fed:ABC:synapse"}});
    assert_eq!(
        synapse(resolve(user.clone(), json!({}))).module(),
        "synapse"
    );
    assert!(crate::search::rerank::module_note(&user, "embedding")
        .unwrap()
        .starts_with("embedding.module must be a module id"));
}

#[tokio::test]
async fn an_endpoint_is_served_as_before() {
    let provider = resolve(
        json!({"embedding": {"provider": "openai-compatible", "endpoint": "https://api.voyageai.com/v1/", "model": "voyage-4", "api_key": "k", "input_type": "document", "query_input_type": "query", "max_input_tokens": 8192}}),
        json!({}),
    )
    .unwrap();
    assert!(matches!(provider, Provider::Http(_)));
    // The identity the plugin derives for this configuration.
    assert_eq!(
        provider.model_id(),
        "embedding-provider:fe1e3cf9119cf8e4c7667b9d6c0fb057"
    );
    assert_eq!(provider.serving_model_id(), Some(provider.model_id()));
    // A link changes nothing for an endpoint.
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let linked = provider
        .clone()
        .with_synapse_link(&Link::over(Arc::clone(&fake)));
    assert!(linked.prepare().await);
    assert_eq!(linked.model_id(), provider.model_id());
    assert!(fake.methods().is_empty());
}

#[test]
fn a_lane_identity_is_049s() {
    // `getSynapseLaneIdentity("gte-modernbert-base-f16", "abc")` in the
    // 0.49 plugin.
    assert_eq!(
        identity("gte-modernbert-base-f16", "abc"),
        "synapse:v1:dae8d92beb38c1d81a5e52f9c16a4829749853ff4df73dbccde8377a8b1c7c20"
    );
}

#[tokio::test]
async fn an_explicit_model_uses_its_first_admitted_lane_in_order() {
    let mut rows = vec![
        lane("qwen3-embedding-0.6b-vulkan", true, 'd'),
        lane("qwen3-embedding-0.6b-ane", false, 'a'),
        lane("qwen3-embedding-0.6b-cuda", true, 'c'),
        lane("qwen3-embedding-0.6b-metal", true, 'b'),
        lane("gte-modernbert-base-ane", true, 'e'),
        lane("gte-reranker-modernbert-base-metal", true, 'f'),
    ];
    rows[4]["default_for_task"] = json!("embed");
    for (expected, fingerprint) in [("metal", 'b'), ("cuda", 'c'), ("vulkan", 'd')] {
        let fake = Fake::serving(rows.clone());
        let provider = resolve(json!({}), json!({"embedding": {"model": DEFAULT_MODEL}}))
            .unwrap()
            .with_synapse_link(&Link::over(Arc::clone(&fake)));
        assert_eq!(provider.model_id(), PENDING, "nothing is pinned yet");
        let provider = provider.unbound();
        assert_eq!(
            provider.embed_query("where is the parser").await,
            Some(vec![(QUERY_INSTRUCTION.len() + 19) as f32, 1.0])
        );
        let lane_id = format!("qwen3-embedding-0.6b-{expected}");
        let fingerprint = fingerprint.to_string().repeat(64);
        let request = &fake.params("embed.query")[0];
        assert_eq!(request["model"], lane_id);
        assert_eq!(request["required_fingerprint"], fingerprint);
        assert_eq!(request["required_epoch"], 2);
        assert_eq!(request["allow_equivalent"], false);
        assert_eq!(provider.model_id(), identity(&lane_id, &fingerprint));
        // Remove the pinned lane; the next run of the test takes the next one.
        rows.retain(|row| row["model_id"] != lane_id.as_str());
    }
}

fn mac_reply(name: &str) -> Value {
    let capture = match name {
        "models.list" => {
            include_str!("../../testdata/synapse-models-list-v1/macos-models-list.json")
        }
        "models.catalog" => {
            include_str!("../../testdata/synapse-models-list-v1/macos-models-catalog.json")
        }
        _ => panic!("no sample for {name}"),
    };
    serde_json::from_str::<Value>(capture).unwrap()["response"].clone()
}

#[tokio::test]
async fn the_real_mac_list_keeps_the_embedding_identity_and_wire_bytes() {
    let mut rows = mac_reply("models.list")["result"]["models"]
        .as_array()
        .unwrap()
        .clone();
    rows.iter_mut()
        .find(|row| row["model_id"] == "qwen3-embedding-0.6b-ane")
        .unwrap()["default_for_task"] = json!("embed");
    let fake = Fake::serving(rows);
    let link = Link::over(Arc::clone(&fake));
    let provider = synapse(Some(linked(&link)));
    let (vector, outcome) = provider
        .query("where is the parser", Duration::from_millis(417))
        .await;
    assert_eq!(outcome, "ok");
    assert!(vector.is_some());
    assert_eq!(
        provider.model_id(),
        "synapse:v1:bd0ed73e8217facc7c7a9618207e86b960a3b8361dc54c3403973bfa1f2949a0"
    );
    let original = concat!(
        r#"{"allow_equivalent":false,"deadline_ms":417,"id":"query","model":"qwen3-embedding-0.6b-ane","purpose":"query","required_epoch":2,"required_fingerprint":"5f7ac7cdbf63e71f04405b2130b2bde8eb7b307e5d929419bcd747b129806a6b","text":"#,
        r#""Instruct: Given a question about a software project, retrieve the saved memories and conversation history that answer it\nQuery: where is the parser"}"#,
    );
    let requests = fake.params("embed.query");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        serde_json::to_vec(&requests[0]).unwrap(),
        original.as_bytes()
    );
    let legacy: Value = serde_json::from_str(original).unwrap();
    let encode = |params| cortexkit_role_compaction::wire::encode("embed.query", params);
    assert_eq!(encode(&requests[0]), encode(&legacy));
    assert!(fake.params("models.catalog").is_empty());
}

/// On a computer without a graphics card the engine's default runs on the
/// processor. It serves without a named model and with one.
#[tokio::test]
async fn a_computer_without_a_graphics_card_embeds_on_its_processor() {
    const LIST: &str = include_str!("../../testdata/synapse-no-graphics-card-v1/models-list.json");
    let list: Value = serde_json::from_str(LIST).unwrap();
    let rows = &list["response"]["result"]["models"];
    for model in ["", "bekko-embedding-a25m"] {
        let fake = Fake::serving(rows.as_array().unwrap().clone());
        let provider = resolve(json!({"embedding": {"model": model}}), json!({}))
            .unwrap()
            .with_synapse_link(&Link::over(Arc::clone(&fake)))
            .unbound();
        assert!(provider.embed_query("where is the parser").await.is_some());
        let request = &fake.params("embed.query")[0];
        assert_eq!(request["model"], "bekko-embedding-a25m-cpu");
        assert_eq!(request["required_fingerprint"], rows[0]["fingerprints"][0]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_explicit_missing_embedding_model_never_uses_the_marked_default() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let link = Link::over(Arc::clone(&fake));
    let bind = |link: &Arc<Link>| {
        resolve(
            json!({"embedding": {"model": "gte-modernbert-base"}}),
            json!({}),
        )
        .unwrap()
        .with_synapse_link(link)
    };
    let output = crate::test_log::capture();
    for (delay, lists) in [(0, 1), (59, 1), (1, 2)] {
        tokio::time::advance(Duration::from_secs(delay)).await;
        let (result, _) = bind(&link).search_query_outcome("query").await;
        assert_eq!(result, Err(SearchFailure::Unavailable));
        assert_eq!(fake.params("models.list").len(), lists);
    }
    assert!(fake.params("embed.query").is_empty());
    assert!(fake.params("models.catalog").is_empty());
    let text = output.text();
    let missing = "the configured embedding model is not installed on the Synapse module, so search uses words only module=synapse model=gte-modernbert-base";
    assert_eq!(text.matches(missing).count(), 1, "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_slow_embedding_diagnostic_does_not_consume_the_query_budget() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [false; 4]));
    *fake.details.lock().unwrap() = Some(mac_reply("models.catalog"));
    *fake.details_delay.lock().unwrap() = Duration::from_secs(2);
    let link = Link::over(Arc::clone(&fake));
    let provider = synapse(Some(linked(&link)));
    let log = crate::test_log::capture();
    let start = Instant::now();
    assert_eq!(
        provider.query("query", Duration::from_millis(100)).await,
        (None, "unavailable")
    );
    assert_eq!(
        Instant::now(),
        start,
        "the detached diagnostic cannot delay the query"
    );
    tokio::task::yield_now().await;
    assert_eq!(fake.times("models.catalog"), [start]);
    assert_eq!(log.count("semantic search is off"), 0);
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    let text = log.text();
    assert_eq!(log.count("semantic search is off"), 1, "{text}");
    assert!(text.contains("self_check=\"passed\""), "{text}");
}

#[tokio::test(start_paused = true)]
async fn dropping_the_embedding_link_aborts_its_pending_diagnostic() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [false; 4]));
    *fake.details_delay.lock().unwrap() = Duration::from_secs(4);
    let link = Link::over(Arc::clone(&fake));
    let log = crate::test_log::capture();
    assert!(!synapse(Some(linked(&link))).prepare().await);
    tokio::task::yield_now().await;
    assert_eq!(fake.params("models.catalog").len(), 1);
    drop(link);
    tokio::task::yield_now().await;
    assert_eq!(
        Arc::strong_count(&fake),
        1,
        "the diagnostic still owns its client"
    );
    tokio::time::advance(CATALOG_DEADLINE).await;
    assert_eq!(log.count("semantic search is off"), 0);
}

#[tokio::test(start_paused = true)]
async fn embedding_diagnostic_backoff_starts_with_its_own_request_not_the_listing() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [false; 4]));
    *fake.list_delay.lock().unwrap() = Duration::from_secs(4);
    let link = Link::over(Arc::clone(&fake));
    let list_at = Instant::now();
    assert!(!synapse(Some(linked(&link))).prepare().await);
    let started = list_at + Duration::from_secs(4);
    tokio::task::yield_now().await;
    assert_eq!(fake.times("models.catalog"), [started]);
    *fake.list_delay.lock().unwrap() = Duration::ZERO;
    tokio::time::advance(Duration::from_secs(56)).await;
    assert!(!synapse(Some(linked(&link))).prepare().await);
    tokio::task::yield_now().await;
    assert_eq!(fake.times("models.list"), [list_at, list_at + RELIST_AFTER]);
    assert_eq!(fake.times("models.catalog"), [started]);
    tokio::time::advance(RELIST_AFTER).await;
    assert!(!synapse(Some(linked(&link))).prepare().await);
    tokio::task::yield_now().await;
    assert_eq!(
        fake.times("models.catalog"),
        [started, list_at + 2 * RELIST_AFTER]
    );
}

#[tokio::test]
async fn a_reply_from_another_fingerprint_is_refused() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let link = Link::over(Arc::clone(&fake));
    let provider = linked(&link);
    assert!(provider.prepare().await);
    let pinned = provider.model_id();
    assert_eq!(
        pinned,
        identity("qwen3-embedding-0.6b-ane", &"a".repeat(64))
    );
    *fake.served.lock().unwrap() = Some("e".repeat(64));
    let output = crate::test_log::capture();
    assert_eq!(provider.embed_query("query").await, None);
    assert_eq!(provider.embed_documents(&["memory".into()]).await, None);
    assert!(
        output
            .text()
            .contains("ck-mc: a Synapse reply had a different fingerprint than the lane's; the vectors are refused method=embed.query"),
        "{}",
        output.text()
    );
    // The provider keeps the identity it read with; the link stops using the lane.
    assert_eq!(provider.model_id(), pinned);
    assert_eq!(linked(&link).serving_model_id(), None);
}

#[tokio::test]
async fn the_query_instruction_goes_on_queries_only_and_inputs_fit_the_lane() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let provider = linked(&Link::over(Arc::clone(&fake)));
    assert!(provider
        .embed_search_query("how are retries bounded")
        .await
        .is_some());
    let long = "x".repeat(40_000);
    let texts = vec!["The store is SQLite.".to_owned(), String::new(), long];
    let vectors = provider.embed_documents(&texts).await.unwrap();
    assert_eq!(
        fake.params("embed.query")[0]["text"],
        format!("{QUERY_INSTRUCTION}how are retries bounded")
    );
    let items = fake.params("embed.batch")[0]["items"].clone();
    assert_eq!(items[0]["text"], "The store is SQLite.");
    // A blank text goes as one space, and nothing is longer than the lane
    // takes: Synapse refuses a longer input rather than cutting it.
    assert_eq!(items[1]["text"], " ");
    assert_eq!(items[2]["text"].as_str().unwrap().len(), 8192 - 16);
    assert_eq!(
        vectors,
        vec![
            Some(vec![20.0, 1.0]),
            Some(vec![1.0, 1.0]),
            Some(vec![(8192 - 16) as f32, 1.0])
        ]
    );
    for item in items.as_array().unwrap() {
        assert!(!item["text"].as_str().unwrap().starts_with("Instruct:"));
    }
    // History is chunked within the lane's limit, whatever the user asks for.
    assert_eq!(provider.chunk_max_input_tokens(), 512);
    let large = resolve(
        json!({"embedding": {"max_input_tokens": 100_000}}),
        json!({}),
    )
    .unwrap()
    .with_synapse_link(&Link::over(fake));
    assert!(large.prepare().await);
    assert_eq!(large.chunk_max_input_tokens(), (8192 - 16) / 4);
}

#[tokio::test]
async fn batch_results_are_paged_through_embed_result() {
    let mut rows = lanes(DEFAULT_MODEL, [true; 4]);
    rows[0]["recommended_batch"] = json!(3);
    let fake = Arc::new(Fake {
        page: Some(2),
        ..Arc::into_inner(Fake::serving(rows)).unwrap()
    });
    let provider = linked(&Link::over(Arc::clone(&fake)));
    let texts: Vec<String> = ["a", "bb", "ccc", "dddd", "eeeee"]
        .iter()
        .map(|text| (*text).to_owned())
        .collect();
    let vectors = provider.embed_documents(&texts).await.unwrap();
    assert_eq!(
        vectors,
        (1..=5)
            .map(|bytes| Some(vec![bytes as f32, 1.0]))
            .collect::<Vec<_>>()
    );
    // Two batches of at most three, each paged two rows at a time.
    let methods: Vec<String> = fake
        .methods()
        .into_iter()
        .map(|(_, method)| method)
        .collect();
    assert_eq!(
        methods,
        [
            "models.list",
            "embed.batch",
            "embed.result",
            "embed.result",
            "embed.batch",
            "embed.result",
        ]
    );
    // Each job's pages are read in order, by index, and each request lets
    // Synapse drop the job after its last page. The lane's constraints went
    // with the batch.
    assert_eq!(
        fake.params("embed.result"),
        [
            json!({"job_id": "job-0", "page": 0, "release": true}),
            json!({"job_id": "job-0", "page": 1, "release": true}),
            json!({"job_id": "job-1", "page": 0, "release": true}),
        ]
    );
    // The batch itself still carries the lane's constraints and its key.
    for params in fake.params("embed.batch") {
        assert_eq!(params["required_fingerprint"], "a".repeat(64));
        assert!(params["request_key"]
            .as_str()
            .is_some_and(|key| key.len() == 64));
    }
}

#[tokio::test]
async fn model_loading_is_waited_out_within_the_timeout() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let link = Link::over(Arc::clone(&fake));
    let loading = Refusal {
        code: "model_loading".into(),
        retry_after: Some(Duration::from_millis(20)),
        item: None,
    };
    fake.refuse("embed.query", loading.clone());
    fake.refuse("embed.query", loading.clone());
    assert!(linked(&link).embed_search_query("query").await.is_some());
    assert_eq!(fake.params("embed.query").len(), 3);
    // A wait longer than the search's budget ends the search instead.
    fake.refuse(
        "embed.query",
        Refusal {
            code: "model_loading".into(),
            retry_after: Some(Duration::from_secs(60)),
            item: None,
        },
    );
    let short =
        linked(&link).with_timeouts_for_test(Duration::from_secs(30), Duration::from_millis(100));
    assert_eq!(
        short.embed_search_query_traced("query").await,
        (None, "timeout")
    );
}

/// Every unavailable cause: logged once with its fix, again only when the
/// cause changes, never on each search, and searches use words only.
#[tokio::test(start_paused = true)]
async fn each_unavailable_cause_is_logged_once_and_search_uses_words() {
    let output = crate::test_log::capture();
    let fake = Fake::serving(Vec::new());
    *fake.catalog.lock().unwrap() = None;
    let link = Link::over(Arc::clone(&fake));
    let search = || async {
        let (vector, outcome) = linked(&link).embed_search_query_traced("query").await;
        assert_eq!((vector, outcome), (None, "unavailable"));
        // A provider resolved afterwards has no lane either.
        assert_eq!(linked(&link).serving_model_id(), None);
    };
    let minute = || tokio::time::advance(Duration::from_secs(61));
    let no_module = "ck-mc: semantic search is off: the Synapse module does not answer, so search uses words only. To embed without Synapse, set an HTTP endpoint in `embedding` (provider \"openai-compatible\") module=synapse";
    for _ in 0..3 {
        search().await;
    }
    minute().await;
    search().await;
    assert_eq!(output.count(no_module), 1, "{}", output.text());
    // Within the minute the catalog is not asked again.
    assert_eq!(fake.params("models.list").len(), 2);

    // Nothing of the engine runs here: the lane is listed but refuses.
    *fake.catalog.lock().unwrap() = Some(lanes(DEFAULT_MODEL, [true; 4]));
    for _ in 0..2 {
        fake.refuse("embed.query", Refusal::new("backend_unavailable"));
        minute().await;
        search().await;
        search().await;
    }
    let nothing_runs = "the Synapse module has no model that can run on this computer, so search uses words only. To embed without Synapse, set an HTTP endpoint in `embedding` (provider \"openai-compatible\") module=synapse";
    assert_eq!(output.count(nothing_runs), 1, "{}", output.text());

    // The model not downloaded.
    fake.refuse("embed.query", Refusal::new("model_not_installed"));
    minute().await;
    search().await;
    search().await;
    let download = "the Synapse module has not downloaded the model, so search uses words only. Download the model with `ck synapse models download <model>` module=synapse model=qwen3-embedding-0.6b";
    assert_eq!(output.count(download), 1, "{}", output.text());

    // No lane admitted.
    *fake.catalog.lock().unwrap() = Some(lanes(DEFAULT_MODEL, [false; 4]));
    for _ in 0..2 {
        minute().await;
        search().await;
    }
    let no_lane = "the Synapse module lists no lane for the model that admits requests, so search uses words only. Download the model with `ck synapse models download <model>`, or set an HTTP endpoint in `embedding` (provider \"openai-compatible\") module=synapse model=qwen3-embedding-0.6b";
    assert_eq!(output.count(no_lane), 1, "{}", output.text());
    // Each cause once, and no line on any single search.
    assert_eq!(
        output.count("semantic search is off"),
        4,
        "{}",
        output.text()
    );
    assert_eq!(output.count("WARN"), 0, "{}", output.text());

    // A lane comes back: search uses meaning again, and says so once. The
    // lane was named once, the first time it was pinned.
    *fake.catalog.lock().unwrap() = Some(lanes(DEFAULT_MODEL, [true; 4]));
    minute().await;
    assert!(linked(&link).embed_search_query("query").await.is_some());
    assert!(linked(&link).embed_search_query("query").await.is_some());
    assert_eq!(
        output.count("ck-mc: semantic search is on again: a Synapse lane is serving lane_id=qwen3-embedding-0.6b-ane module=synapse"),
        1,
        "{}",
        output.text()
    );
    assert_eq!(
        output.count("ck-mc: embeddings use a Synapse lane"),
        1,
        "{}",
        output.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_lane_change_is_a_new_identity() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let link = Link::over(Arc::clone(&fake));
    let before = linked(&link);
    assert!(before.prepare().await);
    let ane = before.model_id();
    assert_eq!(ane, identity("qwen3-embedding-0.6b-ane", &"a".repeat(64)));
    // The ANE lane stops admitting requests and refuses its fingerprint.
    *fake.catalog.lock().unwrap() = Some(lanes(DEFAULT_MODEL, [false, true, true, true]));
    fake.refuse("embed.query", Refusal::new("substitution_rejected"));
    let output = crate::test_log::capture();
    assert_eq!(before.embed_query("query").await, None);
    tokio::time::advance(Duration::from_secs(61)).await;
    let after = linked(&link);
    assert!(after.embed_query("query").await.is_some());
    let metal = after.model_id();
    assert_eq!(
        metal,
        identity("qwen3-embedding-0.6b-metal", &"b".repeat(64))
    );
    assert_ne!(metal, ane);
    assert_eq!(
        after.chunk_model_id().split(":chunk:").next(),
        Some(metal.as_str())
    );
    // The provider that read under the old lane keeps its id, so nothing it
    // saves mixes the lanes.
    assert_eq!(before.model_id(), ane);
    assert_eq!(
        output.count(
            "ck-mc: embeddings switched to a Synapse lane; vectors from the previous lane are set aside and upkeep embeds again in the background lane_id=qwen3-embedding-0.6b-metal module=synapse"
        ),
        1,
        "{}",
        output.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_gone_model_reselects_on_the_next_eligible_request_without_retrying() {
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let link = Link::over(Arc::clone(&fake));
    let query = || async { linked(&link).search_query_outcome("query").await.0 };
    assert!(query().await.is_ok());
    *fake.catalog.lock().unwrap() = Some(lanes("gte-modernbert-base", [false, true, true, true]));
    fake.refuse("embed.query", Refusal::new("model_not_installed"));
    assert_eq!(query().await, Err(SearchFailure::Unavailable));
    assert_eq!(fake.params("models.list").len(), 1);
    assert_eq!(fake.params("embed.query").len(), 2);

    tokio::time::advance(RELIST_AFTER - Duration::from_secs(1)).await;
    assert_eq!(query().await, Err(SearchFailure::Unavailable));
    assert_eq!(fake.params("models.list").len(), 1);
    assert_eq!(fake.params("embed.query").len(), 2);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(query().await.is_ok());
    assert_eq!(fake.params("models.list").len(), 2);
    assert_eq!(
        fake.params("embed.query")[2]["model"],
        "gte-modernbert-base-metal"
    );

    fake.refuse("embed.query", Refusal::new("catalog_changed"));
    assert_eq!(query().await, Err(SearchFailure::Failed));
    assert_eq!(query().await, Err(SearchFailure::Failed));
    assert_eq!(fake.params("models.list").len(), 2);
    assert_eq!(fake.params("embed.query").len(), 4);
}

#[tokio::test]
async fn an_explicit_embedding_model_can_use_unmarked_lanes() {
    let fake = Fake::serving(vec![lane("gte-modernbert-base-metal", true, 'b')]);
    let provider = resolve(
        json!({"embedding": {"model": "gte-modernbert-base"}}),
        json!({}),
    )
    .unwrap()
    .with_synapse_link(&Link::over(Arc::clone(&fake)));
    assert!(provider.prepare().await);
    assert_eq!(
        provider.model_id(),
        identity("gte-modernbert-base-metal", &"b".repeat(64))
    );
}

/// Upkeep reads ids before it embeds, so the lane is learned first: the
/// first round already embeds, under the lane's identity.
#[tokio::test]
async fn upkeep_embeds_memories_on_its_first_round() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, status, \
             first_seen_at, created_at, updated_at, last_seen_at) \
             VALUES ('project', 'pj', 'swe:architecture', 'ARCHITECTURE', 'The store is SQLite.', 'h', 'active', 1, 1, 1, 1)",
            [],
        )
        .unwrap();
    });
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [false, false, true, true]));
    let plan = crate::upkeep::Plan {
        memory: true,
        embedding: Some(linked(&Link::over(Arc::clone(&fake)))),
        git: None,
    };
    let report = crate::upkeep::run_project(&db, "pj", dir.path(), &plan, &|| 1_000).await;
    assert_eq!(report.memories_embedded, 1);
    let model: String = db.with_connection(|conn| {
        conn.query_row("SELECT model_id FROM memory_embeddings", [], |row| {
            row.get(0)
        })
        .unwrap()
    });
    assert_eq!(
        model,
        identity("qwen3-embedding-0.6b-cuda", &"c".repeat(64))
    );
}

#[tokio::test]
async fn user_provider_upkeep_refreshes_workspace_vectors_for_each_model_identity() {
    use crate::memory_levels::Authority;
    use crate::memory_writes::Writer;
    use crate::search::sources::{search_memories, MemoryOwners, Semantic};

    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let save = |project: &str, workspace: &str, content: &str| {
        let authority = Authority::workspace_fixture(
            project,
            workspace,
            [("CONSTRAINTS".into(), "swe:constraints".into())].into(),
            [("swe:constraints".into(), vec!["workspace".into()])].into(),
        );
        let who = Writer {
            harness: "mock",
            session: "s",
            project,
            authority: Some(&authority),
            line: None,
        };
        db.with_connection(|conn| {
            let reply = crate::memory_tool::run(conn, &who, &json!({"action": "write", "level": "workspace", "category": "CONSTRAINTS", "content": content})).unwrap();
            assert!(reply.starts_with("Saved workspace memory"), "{reply}");
        });
    };
    let text = "Use the narrow bridge for deliveries.";
    save("pj-source", "team", text);
    save("pj-other", "other-team", "Keep emergency exits clear.");
    let mut old_model = None;
    for serving in [[false, false, true, true], [true, true, true, true]] {
        let fake = Fake::serving(lanes(DEFAULT_MODEL, serving));
        let provider = linked(&Link::over(Arc::clone(&fake)));
        let plan = crate::upkeep::Plan {
            memory: true,
            embedding: Some(provider.clone()),
            git: None,
        };
        let report =
            crate::upkeep::run_project(&db, "pj-source", dir.path(), &plan, &|| 1_000).await;
        assert_eq!(report.memories_embedded, 0);
        assert!(fake.params("embed.batch").is_empty());
        let user = crate::pass::Settings {
            embedding: Some(provider.clone()),
            ..Default::default()
        };
        assert_eq!(crate::upkeep::run_workspace(&db, &user).await, 2);
        let model = provider.model_id();
        assert_ne!(old_model.as_ref(), Some(&model));
        old_model = Some(model.clone());
        let paraphrase = "routing shipments";
        let vector = provider.embed_search_query(paraphrase).await.unwrap();
        let find = |semantic| {
            db.with_connection(|conn| {
                search_memories(
                    conn,
                    MemoryOwners {
                        project: None,
                        workspace: Some("team"),
                        agent: None,
                        reader: &Default::default(),
                    },
                    paraphrase,
                    10,
                    &Default::default(),
                    None,
                    semantic,
                    None,
                )
                .0
            })
        };
        assert!(find(None).is_empty());
        let hits = find(Some(Semantic {
            vector: &vector,
            model_id: &model,
            chunk_model_id: &model,
        }));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, text);
        let calls = fake.params("embed.batch");
        let texts: std::collections::BTreeSet<_> = calls[0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, [text, "Keep emergency exits clear."].into());
    }
}

#[tokio::test]
async fn automatic_search_caps_the_deadline_sent_to_synapse() {
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    );
    let fake = Fake::serving(lanes(DEFAULT_MODEL, [true; 4]));
    let provider = linked(&Link::over(Arc::clone(&fake)));
    let session = crate::session::Session::new(
        &crate::route::Route {
            session: SessionRef::new("test", "mock", "s"),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        },
        &SetupRequest::new(
            "head",
            ModelRef::new("test", "test"),
            100_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            Vec::new(),
            1,
        ),
        crate::preset::Features {
            auto_memory: true,
            ..crate::preset::Features::NONE
        },
        Some(db),
    );
    let mut settings = crate::pass::Settings {
        embedding: Some(provider),
        ..Default::default()
    };
    settings.auto_search.enabled = true;
    settings.auto_search.min_prompt_chars = 1;
    session
        .pre_user(
            &settings,
            "How do workspace facts reach the semantic search index?",
            1,
        )
        .await;
    let calls = fake.params("embed.query");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["deadline_ms"], 200);
}

/// A computer without a graphics card: the question's form, groups and their
/// time, refused texts, and the default model that isn't there yet.
#[path = "synapse_processor_tests.rs"]
mod processor;

/// Batch jobs read against Synapse's recorded replies.
#[path = "synapse_jobs_tests.rs"]
mod jobs;
