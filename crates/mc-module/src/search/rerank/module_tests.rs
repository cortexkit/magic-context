//! Which Synapse module a reranked `ctx_search` calls: the local `synapse`
//! unless the user's file names another, and then that one only.

use super::*;
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::pass::Settings;
use crate::route::{Project, Route};
use crate::session::Session;
use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use std::collections::VecDeque;
use std::sync::Arc;

#[path = "default_model_tests.rs"]
mod default_model_tests;
#[path = "search_notice_tests.rs"]
mod search_notice_tests;

const REMOTE: &str = "fed:0123456789abcdef0123456789abcdef:synapse";
const METAL: &str = "gte-reranker-modernbert-base-metal";
const CUDA: &str = "gte-reranker-modernbert-base-cuda";
const VULKAN: &str = "gte-reranker-modernbert-base-vulkan";

#[test]
fn a_module_id_is_a_plain_id_or_a_federated_one() {
    for usable in [
        "synapse",
        "  synapse ",
        "my-synapse_2",
        REMOTE,
        "fed:ffffffffffffffffffffffffffffffff:synapse-dev",
    ] {
        assert_eq!(module_id(usable), Some(usable.trim()), "{usable:?}");
    }
    for malformed in [
        "",
        "   ",
        "fed:",
        "fed:0123456789abcdef0123456789abcdef",
        "fed:0123456789abcdef0123456789abcdef:",
        "fed:0123456789ABCDEF0123456789ABCDEF:synapse",
        "fed:0123456789abcdef0123456789abcde:synapse",
        "fed:0123456789abcdef0123456789abcdef0:synapse",
        "fed:0123456789abcdef0123456789abcdeg:synapse",
        "fed:0123456789abcdef0123456789abcdef:syn:apse",
        "fed:0123456789abcdef0123456789abcdef:syn apse",
        "peer:synapse",
        "syn apse",
        "syn\tapse",
        "syn\u{7}apse",
        "a/b",
        "..",
    ] {
        assert_eq!(module_id(malformed), None, "{malformed:?}");
    }
}

#[test]
fn the_user_names_the_module_and_a_project_cannot() {
    let none = json!({});
    let remote = json!({"rerank": {"module": REMOTE}});
    assert_eq!(
        Reranker::from_tiers(&none, &none),
        Reranker::Synapse(SYNAPSE_MODULE.into())
    );
    assert_eq!(
        Reranker::from_tiers(&remote, &none),
        Reranker::Synapse(REMOTE.into())
    );
    // With the provider named as well, and with surrounding whitespace.
    let named = json!({"rerank": {"provider": "synapse", "module": format!(" {REMOTE} ")}});
    assert_eq!(
        Reranker::from_tiers(&named, &none),
        Reranker::Synapse(REMOTE.into())
    );
    // A project naming a module changes nothing, whichever way the user
    // chose.
    assert_eq!(
        Reranker::from_tiers(&none, &remote),
        Reranker::local_synapse()
    );
    let other = json!({"rerank": {"provider": "synapse", "module": "fed:ffffffffffffffffffffffffffffffff:synapse"}});
    assert_eq!(
        Reranker::from_tiers(&remote, &other),
        Reranker::Synapse(REMOTE.into())
    );
    // A malformed value keeps the default.
    for malformed in [json!("fed:ABC:synapse"), json!(7), json!(""), json!({})] {
        let user = json!({"rerank": {"module": malformed}});
        assert_eq!(
            Reranker::from_tiers(&user, &none),
            Reranker::local_synapse(),
            "{user}"
        );
    }
}

/// A runner whose Synapse answers on the one module `serves`, if any: its
/// catalog lists the scripted lanes, and it scores a document 10 when
/// it mentions "Zebra" and 0 otherwise. Any other module is refused as the
/// daemon refuses one that isn't registered. Every call is recorded as
/// (module, method).
pub(super) struct Modules {
    serves: Mutex<Option<&'static str>>,
    lanes: Mutex<Vec<Value>>,
    calls: Mutex<Vec<(String, String)>>,
    score_requests: Mutex<Vec<Vec<u8>>>,
    script: Mutex<VecDeque<ScoreStep>>,
    list_error: Mutex<Option<&'static str>>,
    list_reply: Option<Value>,
    details: Mutex<Result<Value, String>>,
    details_delay: Duration,
}

pub(super) enum ScoreStep {
    Reply(u64, Value),
    Late(u64, Value),
}

pub(super) fn lane(id: &str, admission: &str, fingerprint: char) -> Value {
    json!({
        "model_id": id,
        "serving_admission": admission,
        "fingerprints": [fingerprint.to_string().repeat(64)],
    })
}

pub(super) fn marked(mut lane: Value) -> Value {
    lane["default_for_task"] = json!("rerank");
    lane
}

impl Modules {
    pub(super) fn serving(module: &'static str, fingerprint: char) -> Self {
        Self::with_lanes(module, vec![marked(lane(METAL, "enabled", fingerprint))])
    }

    pub(super) fn with_lanes(module: &'static str, lanes: Vec<Value>) -> Self {
        Self {
            serves: Mutex::new(Some(module)),
            lanes: Mutex::new(lanes),
            calls: Mutex::new(Vec::new()),
            score_requests: Mutex::new(Vec::new()),
            script: Mutex::new(VecDeque::new()),
            list_error: Mutex::new(None),
            list_reply: None,
            details: Mutex::new(Err("unknown_method".into())),
            details_delay: Duration::ZERO,
        }
    }

    pub(super) fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn requests(&self) -> Vec<Value> {
        self.score_requests
            .lock()
            .unwrap()
            .iter()
            .map(|wire| serde_json::from_slice(wire).unwrap())
            .collect()
    }

    pub(super) fn score_steps(&self, script: impl IntoIterator<Item = ScoreStep>) {
        self.script.lock().unwrap().extend(script);
    }

    fn scored_models(&self) -> Vec<String> {
        self.score_requests
            .lock()
            .unwrap()
            .iter()
            .map(|bytes| {
                serde_json::from_slice::<Value>(bytes).unwrap()["model"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }
}

impl RunnerClient for Modules {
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

    async fn synapse_call(
        &self,
        _: &SessionRef,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((module.to_owned(), method.to_owned()));
        if *self.serves.lock().unwrap() != Some(module) {
            return Err("unknown_module".into());
        }
        if method == "models.catalog" {
            assert_eq!(params, json!({}));
            if !self.details_delay.is_zero() {
                tokio::time::sleep(self.details_delay).await;
            }
            return self.details.lock().unwrap().clone();
        }
        match method {
            "models.list" => {
                assert_eq!(params, json!({}));
                if let Some(error) = *self.list_error.lock().unwrap() {
                    return Err(error.into());
                }
                Ok(self.list_reply.clone().unwrap_or_else(
                    || json!({"result": {"table_epoch": 1, "models": *self.lanes.lock().unwrap()}}),
                ))
            }
            "rerank.score" => {
                self.score_requests
                    .lock()
                    .unwrap()
                    .push(serde_json::to_vec(&params).unwrap());
                let step = self.script.lock().unwrap().pop_front();
                match step {
                    Some(ScoreStep::Reply(ms, reply)) => {
                        if ms > 0 {
                            tokio::time::advance(Duration::from_millis(ms)).await;
                        }
                        return Ok(reply);
                    }
                    Some(ScoreStep::Late(ms, reply)) => {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        return Ok(reply);
                    }
                    None => {}
                }
                let lanes = self.lanes.lock().unwrap();
                let lane = lanes
                    .iter()
                    .find(|lane| {
                        lane["model_id"] == params["model"]
                            && lane["serving_admission"] == "enabled"
                    })
                    .ok_or("not_certified")?;
                let fingerprint = &lane["fingerprints"][0];
                assert_eq!(params["required_fingerprint"], *fingerprint);
                let scores: Vec<f64> = params["candidates"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|text| {
                        if text.as_str().unwrap().contains("Zebra") {
                            10.0
                        } else {
                            0.0
                        }
                    })
                    .collect();
                let epoch = self
                    .list_reply
                    .as_ref()
                    .and_then(|reply| reply["result"]["table_epoch"].as_i64())
                    .unwrap_or(1);
                Ok(
                    json!({"result": {"fingerprint": fingerprint, "table_epoch": epoch, "scores": scores}}),
                )
            }
            _ => Err("unknown_method".into()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn cached_pin_uses_the_new_mark_only_after_its_normal_refresh() {
    let module = "rerank-sticky-lane";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let client = Modules::with_lanes(module, vec![marked(lane(VULKAN, "enabled", 'c'))]);
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };
    for delay in [0, 30, 31] {
        tokio::time::advance(Duration::from_secs(delay)).await;
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert!(zebra_first(&answer), "{answer}");
        *client.lanes.lock().unwrap() = vec![
            lane(VULKAN, "enabled", 'c'),
            marked(lane(CUDA, "enabled", 'b')),
        ];
    }
    assert_eq!(client.scored_models(), [VULKAN, VULKAN, CUDA]);
    assert_eq!(
        client.calls(),
        calls_to(
            module,
            &[
                "models.list",
                "rerank.score",
                "rerank.score",
                "models.list",
                "rerank.score"
            ]
        )
    );
}

#[tokio::test(start_paused = true)]
async fn rv1130_tip_unchanged_no_lane_cause_is_logged_once_across_a_failed_relist() {
    for (module, error, backoff) in [
        ("rerank-cause-across-error", "deadline_exceeded", 0),
        ("rerank-cause-across-backoff", "unknown_module", 30),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session(dir.path());
        let client = Modules::with_lanes(module, vec![marked(lane(METAL, "disabled", 'a'))]);
        let settings = Settings {
            rerank: Reranker::Synapse(module.into()),
            ..Settings::default()
        };
        let output = crate::test_log::capture();
        for (delay, failure) in [(0, None), (60, Some(error)), (0, None), (backoff, None)] {
            tokio::time::advance(Duration::from_secs(delay)).await;
            *client.list_error.lock().unwrap() = failure;
            let answer = session
                .tool(&client, &settings, "ctx_search", &query())
                .await
                .unwrap();
            assert!(!zebra_first(&answer), "{answer}");
        }
        assert_eq!(
            client.calls(),
            calls_to(
                module,
                &[
                    "models.list",
                    "models.catalog",
                    "models.list",
                    "models.list",
                    "models.catalog"
                ]
            )
        );
        let text = output.text();
        assert_eq!(
            text.lines().filter(|line| line.contains(module)).count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("lists no lane for the model that admits requests"),
            "{text}"
        );
    }
}

/// A tools-only session over a store of two memories: the ordinary ranking
/// puts "The parser handles" first, the stand-in Synapse puts "Zebra" first.
fn search_session(dir: &std::path::Path) -> Session {
    search_session_with_memories(
        dir,
        &[
            "The parser handles quoted text in the parser module.",
            "Zebra: quotes stay as written.",
        ],
    )
}

pub(super) fn search_session_with_memories(dir: &std::path::Path, memories: &[&str]) -> Session {
    setup_search_session(dir, memories, true)
}

fn setup_search_session(dir: &std::path::Path, memories: &[&str], project: bool) -> Session {
    let path = dir.join("context.db");
    ContextDb::create_for_tests(&path).unwrap();
    let db = Arc::new(ContextDb::open(&path).unwrap());
    db.with_connection(|conn| {
        for (index, content) in memories.iter().enumerate() {
            let id = index as i64 + 1;
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                                      normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES(?1, 'project', 'test-project', 'swe:architecture', 'ARCHITECTURE',
                        ?2, ?3, 1, 1, 1, 1)",
                params![id, content, format!("h{id}")],
            )
            .unwrap();
        }
    });
    Session::tools_only(
        &Route {
            session: SessionRef::new("test", "mock", "rerank-module"),
            project: project.then(|| Project {
                id: "test-project".into(),
                root: dir.to_string_lossy().into_owned(),
            }),
            workdir: None,
            agent_id: None,
        },
        Some(db),
    )
}

fn query() -> Value {
    json!({"query": "how does the parser treat quoted text", "sources": ["memory"]})
}

fn zebra_first(answer: &str) -> bool {
    let at = |needle| answer.find(needle).unwrap_or(usize::MAX);
    at("Zebra") < at("The parser handles")
}

pub(super) fn calls_to(module: &str, methods: &[&str]) -> Vec<(String, String)> {
    methods
        .iter()
        .map(|method| (module.to_owned(), (*method).to_owned()))
        .collect()
}

#[tokio::test]
async fn by_default_the_local_synapse_is_called() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings::default();
    assert_eq!(settings.rerank, Reranker::Synapse("synapse".into()));
    let client = Modules::serving(SYNAPSE_MODULE, 'a');
    // No other test pins the local module through the process's catalogs,
    // but start from no pin all the same.
    SYNAPSE_CATALOGS.module(SYNAPSE_MODULE).forget();
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    assert_eq!(
        client.calls(),
        calls_to(SYNAPSE_MODULE, &["models.list", "rerank.score"])
    );
    SYNAPSE_CATALOGS.module(SYNAPSE_MODULE).forget();
}

#[tokio::test]
async fn marked_metal_sends_the_original_request_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings {
        rerank: Reranker::Synapse("rerank-metal-wire".into()),
        ..Settings::default()
    };
    let client = Modules::with_lanes(
        "rerank-metal-wire",
        vec![
            lane(VULKAN, "enabled", 'c'),
            lane(CUDA, "enabled", 'b'),
            marked(lane(METAL, "enabled", 'a')),
        ],
    );
    let output = crate::test_log::capture();
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    assert_eq!(
        client.calls(),
        calls_to("rerank-metal-wire", &["models.list", "rerank.score"])
    );
    // The Metal-only reranker sent these params before catalog lane selection.
    let original = concat!(
        r#"{"allow_equivalent":false,"candidates":["memory 1 test-project\nThe parser handles quoted text in the parser module.\nThe parser handles quoted text in the parser module.","memory 2 test-project\nZebra: quotes stay as written.\nZebra: quotes stay as written."],"deadline_ms":1500,"max_queue_ms":100,"model":"gte-reranker-modernbert-base-metal","query":"how does the parser treat quoted text","required_fingerprint":"#,
        r#""aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
    );
    let requests = client.score_requests.lock().unwrap();
    assert_eq!(*requests, [original.as_bytes()]);
    let encode = |params: &[u8]| {
        let params: Value = serde_json::from_slice(params).unwrap();
        cortexkit_role_compaction::wire::encode("rerank.score", &params)
    };
    assert_eq!(encode(&requests[0]), encode(original.as_bytes()));
    let log = output.text();
    assert!(!log.contains("mc_module::search::rerank"), "{log}");
}

async fn serves_search_on(module: &'static str, lanes: Vec<Value>, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };
    let client = Modules::with_lanes(module, lanes);
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    assert_eq!(
        client.calls(),
        calls_to(module, &["models.list", "rerank.score"])
    );
    assert_eq!(client.scored_models(), [expected]);
}

#[tokio::test]
async fn the_only_admitted_cuda_lane_reranks_search() {
    serves_search_on(
        "rerank-cuda-only",
        vec![marked(lane(CUDA, "enabled", 'b'))],
        CUDA,
    )
    .await;
}

#[tokio::test]
async fn the_only_admitted_vulkan_lane_reranks_search() {
    serves_search_on(
        "rerank-vulkan-only",
        vec![marked(lane(VULKAN, "enabled", 'c'))],
        VULKAN,
    )
    .await;
}

#[tokio::test]
async fn marked_cuda_is_used_over_other_lanes() {
    let mut metal = lane(METAL, "disabled", 'a');
    metal["certified"] = json!(true);
    serves_search_on(
        "rerank-cuda-preferred",
        vec![
            metal,
            lane(VULKAN, "enabled", 'c'),
            marked(lane(CUDA, "enabled", 'b')),
        ],
        CUDA,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn no_admitted_lane_keeps_the_ordinary_ranking_and_relists_once_a_minute() {
    let module = "rerank-no-lane";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let mut settings = Settings {
        rerank: Reranker::Off,
        ..Settings::default()
    };
    let client = Modules::with_lanes(
        module,
        vec![
            marked(lane(METAL, "disabled", 'a')),
            lane("gte-reranker-modernbert-base-ane", "enabled", 'e'),
            lane("unrelated-model-cuda", "enabled", 'f'),
        ],
    );
    let ordinary = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(!zebra_first(&ordinary), "{ordinary}");
    settings.rerank = Reranker::Synapse(module.into());
    let output = crate::test_log::capture();
    for (elapsed, calls) in [(0, 1), (0, 1), (59, 1), (1, 2)] {
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert_eq!(answer, format!("{ordinary}\nReranking skipped: no_model"));
        assert_eq!(
            client.calls(),
            calls_to(module, &["models.list", "models.catalog"].repeat(calls))
        );
    }
    let text = output.text();
    assert_eq!(
        text.lines().filter(|line| line.contains(module)).count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("lists no lane for the model that admits requests"),
        "{text}"
    );
}

const LIST_SAMPLE: &str =
    include_str!("../../../testdata/synapse-models-list-v1/macos-models-list.json");
const CATALOG_SAMPLE: &str =
    include_str!("../../../testdata/synapse-models-list-v1/macos-models-catalog.json");

fn sample_response(sample: &str) -> Value {
    serde_json::from_str::<Value>(sample).unwrap()["response"].clone()
}

#[test]
fn the_unmarked_mac_list_is_unavailable_and_both_samples_match_their_checksums() {
    use sha2::{Digest, Sha256};
    let samples = [
        ("macos-models-catalog.json", CATALOG_SAMPLE),
        ("macos-models-list.json", LIST_SAMPLE),
    ];
    let sums: String = samples
        .iter()
        .map(|(name, contents)| format!("{:x}  {name}\n", Sha256::digest(contents.as_bytes())))
        .collect();
    assert_eq!(
        sums,
        include_str!("../../../testdata/synapse-models-list-v1/SHA256SUMS")
    );
    assert_eq!(pin(sample_response(LIST_SAMPLE)), Ok(None));
}

fn reranker_entry(reply: &mut Value) -> &mut Value {
    reply["result"]["models"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["id"] == "gte-reranker-modernbert-base")
        .unwrap()
}

fn unsupported_gpu_reply(cuda_reason: &str) -> Value {
    let mut reply = sample_response(CATALOG_SAMPLE);
    let rows = reranker_entry(&mut reply)["backends"]
        .as_array_mut()
        .unwrap();
    rows.retain(|row| row["backend"] != "metal");
    rows.reverse();
    for row in rows {
        row["reason"] = json!(if row["backend"] == "cuda" {
            cuda_reason
        } else {
            "probe_failed"
        });
    }
    reply
}

#[tokio::test(start_paused = true)]
async fn no_gpu_diagnostics_log_ordered_reasons_once_and_when_they_change() {
    let module = "rerank-diagnostic-no-gpu";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };
    let client = Modules::with_lanes(module, vec![marked(lane(METAL, "disabled", 'a'))]);
    let output = crate::test_log::capture();
    for (delay, reason) in [
        (0, "device_below_floor"),
        (60, "device_below_floor"),
        (60, "changed_probe_reason"),
    ] {
        *client.details.lock().unwrap() = Ok(unsupported_gpu_reply(reason));
        tokio::time::advance(Duration::from_secs(delay)).await;
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert!(!zebra_first(&answer), "{answer}");
    }
    let lines: Vec<_> = output
        .text()
        .lines()
        .filter(|line| line.contains(module))
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    for (line, reason) in lines
        .iter()
        .zip(["device_below_floor", "changed_probe_reason"])
    {
        assert!(
            line.contains("has no supported GPU on this machine, so search"),
            "{line}"
        );
        assert!(
            line.contains(&format!(
                r#"backends="cuda: {reason}, vulkan: probe_failed""#
            )),
            "{line}"
        );
    }
    assert_eq!(
        client.calls(),
        calls_to(module, &["models.list", "models.catalog"].repeat(3))
    );
}

#[tokio::test(start_paused = true)]
async fn the_diagnostic_reports_the_runnable_lanes_self_check_state() {
    let module = "rerank-diagnostic-self-check";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };
    let client = Modules::with_lanes(module, vec![marked(lane(METAL, "disabled", 'a'))]);
    *client.details.lock().unwrap() = Ok(sample_response(CATALOG_SAMPLE));
    let output = crate::test_log::capture();
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(!zebra_first(&answer), "{answer}");
    let text = output.text();
    assert!(
        text.contains("lists no lane for the model that admits requests"),
        "{text}"
    );
    assert!(
        text.contains("self_check=") && text.contains("passed"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn unavailable_diagnostics_leave_the_general_fallback_in_place() {
    let mut missing = sample_response(CATALOG_SAMPLE);
    missing["result"]["models"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| entry["id"] != "gte-reranker-modernbert-base");
    for (module, reply, delay) in [
        ("rerank-diagnostic-missing", Ok(missing), Duration::ZERO),
        (
            "rerank-diagnostic-error",
            Err("deadline_exceeded".into()),
            Duration::ZERO,
        ),
        (
            "rerank-diagnostic-malformed",
            Ok(json!("bad catalog shape")),
            Duration::ZERO,
        ),
        (
            "rerank-diagnostic-timeout",
            Ok(unsupported_gpu_reply("never read")),
            Duration::from_secs(300),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut session = search_session(dir.path());
        let settings = Settings {
            rerank: Reranker::Synapse(module.into()),
            ..Settings::default()
        };
        let mut client = Modules::with_lanes(module, vec![marked(lane(METAL, "disabled", 'a'))]);
        *client.details.get_mut().unwrap() = reply;
        client.details_delay = delay;
        let output = crate::test_log::capture();
        let start = tokio::time::Instant::now();
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert!(!zebra_first(&answer), "{answer}");
        assert!(
            start.elapsed() <= SYNAPSE_DEADLINE,
            "{module}: {:?}",
            start.elapsed()
        );
        assert_eq!(
            client.calls(),
            calls_to(module, &["models.list", "models.catalog"])
        );
        let text = output.text();
        assert_eq!(
            text.lines().filter(|line| line.contains(module)).count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("lists no lane for the model that admits requests"),
            "{text}"
        );
        assert!(
            !text.contains("self_check=") && !text.contains("backends="),
            "{text}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_next_search_repins_when_its_lane_stops_serving() {
    let module = "rerank-lane-switch";
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let settings = Settings {
        rerank: Reranker::Synapse(module.into()),
        ..Settings::default()
    };
    let client = Modules::serving(module, 'a');
    let search = query();
    let answer = session
        .tool(&client, &settings, "ctx_search", &search)
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");

    *client.lanes.lock().unwrap() = vec![
        lane(METAL, "disabled", 'a'),
        marked(lane(CUDA, "enabled", 'b')),
    ];
    // The fresh pin is still used for one request; Synapse refuses it. The
    // next search re-lists immediately and uses the newly admitted lane.
    client.score_steps([ScoreStep::Reply(
        0,
        json!({"error": {"code": "model_not_installed"}}),
    )]);
    let answer = session
        .tool(&client, &settings, "ctx_search", &search)
        .await
        .unwrap();
    assert!(!zebra_first(&answer), "{answer}");
    let answer = session
        .tool(&client, &settings, "ctx_search", &search)
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    client.score_steps([ScoreStep::Reply(
        0,
        json!({"error": {"code": "catalog_changed"}}),
    )]);
    let answer = session
        .tool(&client, &settings, "ctx_search", &search)
        .await
        .unwrap();
    assert!(!zebra_first(&answer), "{answer}");
    assert_eq!(client.scored_models(), [METAL, METAL, CUDA, CUDA]);
    assert_eq!(
        client.calls(),
        calls_to(
            module,
            &[
                "models.list",
                "rerank.score",
                "rerank.score",
                "models.list",
                "rerank.score",
                "rerank.score"
            ]
        )
    );
}

/// A remote Synapse the user names is the only module asked, while it
/// scores and once it can't: a search it can't score keeps the ordinary
/// ranking and never turns to the local module, and the fallback is logged
/// once, not on every search.
#[tokio::test]
async fn a_named_remote_synapse_is_the_only_module_called() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = search_session(dir.path());
    let mut plain = Settings {
        rerank: Reranker::Off,
        ..Settings::default()
    };
    let ordinary = session
        .tool(
            &Modules::serving(REMOTE, 'b'),
            &plain,
            "ctx_search",
            &query(),
        )
        .await
        .unwrap();
    assert!(!zebra_first(&ordinary), "{ordinary}");
    plain.rerank = Reranker::from_tiers(&json!({"rerank": {"module": REMOTE}}), &json!({}));
    let settings = plain;
    assert_eq!(settings.rerank, Reranker::Synapse(REMOTE.into()));

    let client = Modules::serving(REMOTE, 'b');
    let output = crate::test_log::capture();
    let answer = session
        .tool(&client, &settings, "ctx_search", &query())
        .await
        .unwrap();
    assert!(zebra_first(&answer), "{answer}");
    assert_eq!(
        client.calls(),
        calls_to(REMOTE, &["models.list", "rerank.score"])
    );

    // The remote computer goes away. The pin is still fresh, so the scores
    // are asked for and refused; then the catalog is asked and refused;
    // then the module is backed off and not asked at all.
    *client.serves.lock().unwrap() = None;
    for _ in 0..3 {
        let answer = session
            .tool(&client, &settings, "ctx_search", &query())
            .await
            .unwrap();
        assert_eq!(
            answer,
            format!("{ordinary}\nReranking skipped: engine_error")
        );
    }
    assert_eq!(
        client.calls(),
        calls_to(
            REMOTE,
            &["models.list", "rerank.score", "rerank.score", "models.list"]
        )
    );
    let text = output.text();
    assert_eq!(
        text.matches(&format!("from a Synapse module; keeping the original ranking until it scores again reason=unknown_module module={REMOTE}"))
            .count(),
        1,
        "{text}"
    );
    assert!(
        !text.contains("from Synapse module synapse;"),
        "the local module was never involved: {text}"
    );
}
