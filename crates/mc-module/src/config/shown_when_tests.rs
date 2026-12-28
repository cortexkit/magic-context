use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use serde_json::{json, Value};

use crate::config::{resolve_for_test, UserTier};
use crate::pass::Settings;
use crate::search::rerank::Reranker;

fn resolve(user: Value, project: Value) -> Settings {
    let user = UserTier::from_managed(user);
    let project = UserTier::from_managed(project);
    resolve_for_test(
        user.value().clone(),
        project.value().clone(),
        "test/test",
        100_000,
    )
}

fn field_pair(base: &Value, pointer: &str, a: Value, b: Value) -> [Value; 2] {
    assert_ne!(a, b);
    [a, b].map(|value| {
        let mut user = base.clone();
        let (group, field) = pointer.rsplit_once('/').unwrap();
        user.pointer_mut(group).unwrap()[field] = value;
        user
    })
}

fn embedding_values(resolved: &Settings) -> Value {
    match &resolved.embedding {
        Some(crate::embedding::Provider::Synapse(local)) => json!({
            "module": local.module(),
            "model": local.model(),
            "chunk_max_input_tokens": local.chunk_max_input_tokens(),
            "fetch_timeout": local.fetch_timeout(),
            "query_timeout": local.query_timeout(),
        }),
        None => {
            assert!(!resolved.invalid_remote_embedding);
            Value::Null
        }
        Some(crate::embedding::Provider::Http(_)) => panic!("expected a non-HTTP provider"),
    }
}

fn assert_http_embedding_option_unused(pointer: &str, a: Value, b: Value) {
    for provider in ["synapse", "off"] {
        let base = json!({"embedding": {"provider": provider}});
        let [a, b] = field_pair(&base, pointer, a.clone(), b.clone());
        let [a, b] = [a, b].map(|user| embedding_values(&resolve(user, json!({}))));
        assert_eq!(a, b, "{pointer} changes the {provider} embedding provider");
        assert_eq!(a.is_null(), provider == "off");
    }
}

macro_rules! embedding_case {
    ($name:ident, $field:literal, $a:tt, $b:tt) => {
        #[test]
        fn $name() {
            assert_http_embedding_option_unused(
                concat!("/embedding/", $field),
                json!($a),
                json!($b),
            );
        }
    };
}

embedding_case!(embedding_input_type, "input_type", "passage", "document");
embedding_case!(
    embedding_query_input_type,
    "query_input_type",
    "query",
    "search"
);
embedding_case!(embedding_query_instruction, "query_instruction", {"kind": "text", "text": "First: "}, {"kind": "text", "text": "Second: "});
embedding_case!(embedding_document_prefix, "document_prefix", {"kind": "text", "text": "One "}, {"kind": "text", "text": "Two "});
embedding_case!(embedding_truncate, "truncate", "start", "end");
embedding_case!(embedding_dimensions, "dimensions", 256, 512);

#[test]
fn embedding_model_changes_the_local_model_and_must_stay_visible() {
    let [a, b] = field_pair(
        &json!({"embedding": {"provider": "synapse"}}),
        "/embedding/model",
        json!("model-one"),
        json!("model-two"),
    );
    let [a, b] = [a, b].map(|user| embedding_values(&resolve(user, json!({}))));
    assert_eq!(a["model"], "model-one");
    assert_eq!(b["model"], "model-two");
    assert!(
        crate::config::review::schema_value()["properties"]["embedding"]["properties"]["model"]
            .get("x-ck-shown-when")
            .is_none(),
        "/embedding/model must stay visible: a configured model changes the Local AI Engine route's lane selection"
    );
}

#[test]
fn embedding_max_input_tokens_changes_the_local_provider_and_must_stay_visible() {
    let [a, b] = field_pair(
        &json!({"embedding": {"provider": "synapse"}}),
        "/embedding/max_input_tokens",
        json!(512),
        json!(2048),
    )
    .map(|user| embedding_values(&resolve(user, json!({}))));
    assert_ne!(a["chunk_max_input_tokens"], b["chunk_max_input_tokens"]);
    assert_hidden_hint_absent("embedding", "max_input_tokens");
}

fn assert_remote_rerank_option_unused(pointer: &str, a: Value, b: Value) {
    let base = json!({"rerank_backend": {"provider": "synapse"}, "rerank": {"enabled": true}});
    let [a, b] = field_pair(&base, pointer, a, b).map(|user| resolve(user, json!({})).rerank);
    assert_eq!(a, b, "{pointer} changes local reranking");
    assert!(matches!(a, Reranker::Synapse(_)));
}

#[test]
fn rerank_timeout_ms() {
    assert_remote_rerank_option_unused("/rerank/timeout_ms", json!(250), json!(1_250));
}

#[test]
fn rerank_top_n() {
    assert_remote_rerank_option_unused("/rerank/top_n", json!(3), json!(17));
}

fn assert_remote_mark(group: &str, field: &str, provider: &str) {
    assert_eq!(
        crate::config::review::schema_value()["properties"][group]["properties"][field]
            ["x-ck-shown-when"],
        json!({"setting": format!("/{group}/provider"), "equals": provider}),
        "/{group}/{field} must be shown only for {provider}"
    );
}

#[test]
fn embedding_endpoint_only_changes_the_remote_provider() {
    let a = json!("https://first.example");
    let b = json!("https://second.example");
    assert_http_embedding_option_unused("/embedding/endpoint", a.clone(), b.clone());
    let actual = field_pair(
        &json!({"embedding": {"provider": "openai-compatible", "model": "model"}}),
        "/embedding/endpoint",
        a,
        b,
    )
    .map(|user| resolve(user, json!({})).embedding.unwrap());
    assert_eq!(actual[0].endpoint(), Some("https://first.example"));
    assert_eq!(actual[1].endpoint(), Some("https://second.example"));
    assert_remote_mark("embedding", "endpoint", "openai-compatible");
}

fn assert_rerank_remote_field(
    field: &str,
    a: &str,
    b: &str,
    value: impl Fn(&crate::search::rerank::Remote) -> Option<&str>,
) {
    let pointer = format!("/rerank_backend/{field}");
    assert_remote_rerank_option_unused(&pointer, json!(a), json!(b));
    let actual = field_pair(
        &json!({"rerank_backend": {"provider": "remote"}}),
        &pointer,
        json!(a),
        json!(b),
    )
    .map(|user| resolve(user, json!({})).rerank);
    for (reranker, expected) in actual.iter().zip([a, b]) {
        let Reranker::Remote(remote) = reranker else {
            panic!("expected a remote reranker");
        };
        assert_eq!(value(remote), Some(expected));
    }
    assert_remote_mark("rerank_backend", field, "remote");
}

#[test]
fn rerank_endpoint_only_changes_the_remote_provider() {
    assert_rerank_remote_field(
        "endpoint",
        "https://first.example",
        "https://second.example",
        |remote| remote.endpoint.as_deref(),
    );
}

#[test]
fn rerank_model_only_changes_the_remote_provider() {
    assert_rerank_remote_field("model", "model-one", "model-two", |remote| {
        remote.model.as_deref()
    });
}

fn assert_disabled_option_unused<T: std::fmt::Debug + PartialEq>(
    pointer: &str,
    base: Value,
    off: Value,
    a: Value,
    b: Value,
    resolved: impl Fn(Settings) -> Option<T>,
) {
    let [a, b] = field_pair(&base, pointer, a, b);
    assert_ne!(
        resolved(resolve(a.clone(), json!({}))),
        resolved(resolve(b.clone(), json!({}))),
        "{pointer} must affect the enabled path in this fixture"
    );
    for project in [json!({}), off] {
        let (a, b) = if project == json!({}) {
            let disabled = |mut user: Value| {
                let (group, _) = pointer.rsplit_once('/').unwrap();
                user.pointer_mut(group).unwrap()["enabled"] = json!(false);
                user
            };
            (disabled(a.clone()), disabled(b.clone()))
        } else {
            (a.clone(), b.clone())
        };
        let [a, b] = [a, b].map(|user| resolved(resolve(user, project.clone())));
        assert_eq!(a, b, "{pointer} changes disabled behaviour");
        assert_eq!(a, None);
    }
}

#[test]
fn git_index_since_days() {
    assert_disabled_option_unused(
        "/memory/git_commit_indexing/since_days",
        json!({"memory": {"git_commit_indexing": {"enabled": true}}}),
        json!({"memory": {"git_commit_indexing": {"enabled": false}}}),
        json!(90),
        json!(365),
        |settings| crate::upkeep::Plan::from_settings(&settings).git,
    );
}

#[test]
fn git_index_max_commits() {
    assert_disabled_option_unused(
        "/memory/git_commit_indexing/max_commits",
        json!({"memory": {"git_commit_indexing": {"enabled": true}}}),
        json!({"memory": {"git_commit_indexing": {"enabled": false}}}),
        json!(100),
        json!(2_000),
        |settings| crate::upkeep::Plan::from_settings(&settings).git,
    );
}

#[test]
fn commit_cluster_min_clusters() {
    assert_disabled_option_unused(
        "/commit_cluster_trigger/min_clusters",
        json!({"commit_cluster_trigger": {"enabled": true}}),
        json!({"commit_cluster_trigger": {"enabled": false}}),
        json!(2),
        json!(9),
        |settings| settings.commit_clusters,
    );
}

#[test]
fn caveman_min_chars() {
    assert_disabled_option_unused(
        "/caveman_text_compression/min_chars",
        json!({"caveman_text_compression": {"enabled": true}}),
        json!({"caveman_text_compression": {"enabled": false}}),
        json!(250),
        json!(850),
        |settings| settings.caveman.map(|caveman| caveman.min_chars),
    );
}

async fn assert_disabled_auto_search_option_unused(pointer: &str, a: Value, b: Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = Arc::new(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default())
        .unwrap()
        .execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES(1, 'project', 'hint-project', 'swe:project-rules', 'WORKFLOW_RULES',
                'Historian cache wiring stores compartment notices.', 1, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
    let session = crate::session::Session::new(
        &crate::route::Route {
            session: SessionRef::new("test", "mock", "search"),
            project: Some(crate::route::Project {
                id: "hint-project".into(),
                root: dir.path().to_str().unwrap().into(),
            }),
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
    let base = json!({
        "memory": {"auto_search": {"enabled": true, "min_prompt_chars": 5, "score_threshold": 0.3}},
        "embedding": {"provider": "off"},
    });
    let [a, b] = field_pair(&base, pointer, a, b);
    let mut enabled = Vec::new();
    for (user, project) in [&a, &b].into_iter().flat_map(|user| {
        [
            json!({}),
            json!({"memory":{"auto_search":{"enabled": false}}}),
        ]
        .map(|project| (user, project))
    }) {
        let settings = resolve(user.clone(), project);
        let result = session
            .pre_user(&settings, "historian cache wiring", 1)
            .await;
        if settings.auto_search.enabled {
            enabled.push(result);
        } else {
            assert_eq!(result, crate::pre_user::Addition::default(), "{pointer}");
        }
    }
    assert_eq!(enabled.len(), 2);
    assert!(
        enabled[0].append.is_some(),
        "test fixture must be able to produce a hint"
    );
    assert!(
        enabled[1].append.is_none(),
        "{pointer} must affect the enabled path in this fixture"
    );
}

#[tokio::test]
async fn auto_search_score_threshold() {
    assert_disabled_auto_search_option_unused(
        "/memory/auto_search/score_threshold",
        json!(0.3),
        json!(0.95),
    )
    .await;
}

#[tokio::test]
async fn auto_search_min_prompt_chars() {
    assert_disabled_auto_search_option_unused(
        "/memory/auto_search/min_prompt_chars",
        json!(5),
        json!(500),
    )
    .await;
}

fn assert_hidden_hint_absent(group: &str, field: &str) {
    assert!(
        crate::config::review::schema_value()["properties"][group]["properties"][field]
            .get("x-ck-shown-when")
            .is_none(),
        "/{group}/{field} still has side effects and must stay visible"
    );
}

fn assert_unused_module_still_changes_startup_conversion(group: &str, provider: &str) {
    let pointer = format!("/{group}/module");
    let [valid, invalid] = field_pair(
        &json!({(group): {"provider": provider}}),
        &pointer,
        json!("synapse"),
        json!("invalid module id"),
    );
    let (edits, notices) = crate::config::convert::convert_0_49(&valid);
    assert!(edits.is_empty() && notices.is_empty());
    let (edits, notices) = crate::config::convert::convert_0_49(&invalid);
    let converted = crate::config::edit::apply(&invalid.to_string(), &edits).unwrap();
    let converted: Value = serde_json::from_str(&converted).unwrap();
    assert!(converted.pointer(&pointer).is_none());
    assert_eq!(converted[group]["provider"], provider);
    assert!(notices
        .iter()
        .any(|note| note.starts_with(&pointer) && note.contains("not a module id")));
}

#[test]
fn embedding_module_changes_startup_conversion_even_when_off() {
    assert_unused_module_still_changes_startup_conversion("embedding", "off");
}

/// `embedding.module` picks the Local AI Engine module (`Provider::from_tiers_in`
/// reads it only for `synapse`), so the page shows it only for that provider.
/// The startup conversion still removes an invalid id under any provider.
#[test]
fn embedding_module_only_changes_the_local_provider() {
    let other = "fed:0123456789abcdef0123456789abcdef:synapse";
    let [a, b] = field_pair(
        &json!({"embedding": {"provider": "synapse"}}),
        "/embedding/module",
        json!("synapse"),
        json!(other),
    )
    .map(|user| embedding_values(&resolve(user, json!({}))));
    assert_eq!(a["module"], "synapse");
    assert_eq!(b["module"], other);
    for base in [
        json!({"embedding": {"provider": "off"}}),
        json!({"embedding": {"provider": "openai-compatible", "endpoint": "https://example.com/v1", "model": "m"}}),
    ] {
        let [a, b] = field_pair(&base, "/embedding/module", json!("synapse"), json!(other))
            .map(|user| format!("{:?}", resolve(user, json!({})).embedding));
        assert_eq!(a, b, "/embedding/module changes {base}");
    }
    assert_remote_mark("embedding", "module", "synapse");
}

#[test]
fn rerank_module_changes_startup_conversion_on_the_remote_backend() {
    assert_unused_module_still_changes_startup_conversion("rerank_backend", "remote");
    assert_hidden_hint_absent("rerank_backend", "module");
}

struct VaultReads(tokio::sync::mpsc::UnboundedSender<String>);

#[async_trait::async_trait]
impl crate::vault::Source for VaultReads {
    async fn read(&self, id: &str) -> Result<crate::vault::Credential, crate::vault::ReadError> {
        self.0.send(id.to_owned()).unwrap();
        Ok(crate::vault::Credential {
            secret: "fixture".to_owned().into(),
            version: "1".into(),
        })
    }

    async fn report_auth_failure(
        &self,
        _: &str,
        _: &str,
        _: u16,
    ) -> Result<(), crate::vault::ReadError> {
        panic!("the fixture only prefetches, it sends no provider request")
    }
}

fn key_ref(id: &str) -> Value {
    json!({"kind": "vault", "key": {"vault_ref": id}})
}

async fn assert_only_remote_prefetches(group: &str, remote: &str) {
    for provider in ["synapse", "off", remote] {
        let [a, b] = field_pair(
            &json!({(group): {"provider": provider}}),
            &format!("/{group}/api_key"),
            key_ref("first"),
            key_ref("second"),
        );
        for (user, id) in [(a, "first"), (b, "second")] {
            let (reads, mut observed) = tokio::sync::mpsc::unbounded_channel();
            let vault = crate::vault::Vault::new(Arc::new(VaultReads(reads)));
            crate::config::test_support::register_vault_keys(
                Some(&UserTier::from_managed(user)),
                &vault,
            );
            vault.start();
            if provider == remote {
                assert_eq!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                        .await
                        .expect(
                            "starting with a remote provider must prefetch the stored credential"
                        )
                        .as_deref(),
                    Some(id)
                );
            } else {
                tokio::task::yield_now().await;
                assert!(
                    observed.try_recv().is_err(),
                    "/{group}/api_key must not trigger a vault read for {provider}"
                );
            }
        }
    }
    assert_remote_mark(group, "api_key", remote);
}

#[tokio::test(start_paused = true)]
async fn embedding_api_key_only_prefetches_for_the_remote_provider() {
    assert_only_remote_prefetches("embedding", "openai-compatible").await;
}

#[tokio::test(start_paused = true)]
async fn rerank_api_key_only_prefetches_for_the_remote_provider() {
    assert_only_remote_prefetches("rerank_backend", "remote").await;
}

fn vault_id(key: Option<&crate::vault::ApiKey>) -> Option<&str> {
    match key {
        Some(crate::vault::ApiKey::Vault(held)) => Some(held.id()),
        _ => None,
    }
}

#[test]
fn eligible_keys_follow_user_provider_and_cover_every_built_provider() {
    use std::collections::BTreeSet;

    let vault = crate::vault::Vault::none();
    for embedding in [
        Value::Null,
        json!("synapse"),
        json!("local"),
        json!("off"),
        json!("openai-compatible"),
        json!("unknown"),
    ] {
        for rerank in [
            Value::Null,
            json!("synapse"),
            json!("off"),
            json!("remote"),
            json!("unknown"),
        ] {
            for embedding_id in [None, Some("shared-id"), Some("embedding-id")] {
                for rerank_id in [None, Some("shared-id"), Some("reranker-id")] {
                    for model in [None, Some("user-model")] {
                        let key =
                            |id: Option<&str>| id.map_or_else(|| json!({"kind": "none"}), key_ref);
                        let user = UserTier::from_managed(json!({
                            "embedding": {"provider": embedding, "endpoint": "https://embedding.example", "model": model, "api_key": key(embedding_id)},
                            "rerank_backend": {"provider": rerank, "endpoint": "https://rerank.example", "api_key": key(rerank_id)},
                        }));
                        let expected: BTreeSet<_> = [
                            embedding_id.filter(|_| embedding == "openai-compatible"),
                            rerank_id.filter(|_| rerank == "remote"),
                        ]
                        .into_iter()
                        .flatten()
                        .map(str::to_owned)
                        .collect();
                        crate::config::test_support::register_vault_keys(Some(&user), &vault);
                        let eligible = vault.eligible_ids();
                        assert_eq!(
                            eligible, expected,
                            "eligible ids must follow only the user provider selectors"
                        );
                        for project in [
                            json!({}),
                            json!({"embedding": {"provider": "openai-compatible", "model": "project-model"}, "rerank_backend": {"provider": "remote"}}),
                            json!({"embedding": {"model": "project-model", "api_key": "project-text"}}),
                            json!({"embedding": {"model": "project-model", "api_key": ""}, "rerank": {"enabled": false}}),
                        ] {
                            let project = UserTier::from_managed(project);
                            let built = crate::config::test_support::resolve_layers(
                                Some(user.value()),
                                &[project.value()],
                                "test/test",
                                100_000,
                                &vault,
                            );
                            let embedding_key = built
                                .embedding
                                .as_ref()
                                .and_then(|provider| vault_id(provider.api_key_for_test()));
                            let rerank_key = match &built.rerank {
                                Reranker::Remote(remote) => vault_id(remote.api_key.as_ref()),
                                _ => None,
                            };
                            assert!(
                                embedding_key
                                    .is_none_or(|id| embedding == "openai-compatible"
                                        && eligible.contains(id)),
                                "the built embedding provider must hold only an eligible user key"
                            );
                            assert!(
                                rerank_key
                                    .is_none_or(|id| rerank == "remote" && eligible.contains(id)),
                                "the built reranker must hold only an eligible user key"
                            );
                        }
                    }
                }
            }
        }
    }
}
