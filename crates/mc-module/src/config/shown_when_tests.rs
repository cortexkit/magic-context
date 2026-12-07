use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use serde_json::{json, Value};

use super::{resolve_for_test, UserTier};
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
        super::review::schema_value()["properties"]["embedding"]["properties"]["model"]
            .get("x-ck-shown-when")
            .is_none(),
        "/embedding/model must stay visible: a configured model changes the Local AI Engine route's lane selection"
    );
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
    rusqlite::Connection::open(path)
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
        super::review::schema_value()["properties"][group]["properties"][field]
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
    let (edits, notices) = super::convert::convert_0_49(&valid);
    assert!(edits.is_empty() && notices.is_empty());
    let (edits, notices) = super::convert::convert_0_49(&invalid);
    let converted = super::edit::apply(&invalid.to_string(), &edits).unwrap();
    let converted: Value = serde_json::from_str(&converted).unwrap();
    assert!(converted.pointer(&pointer).is_none());
    assert_eq!(converted[group]["provider"], provider);
    assert!(notices
        .iter()
        .any(|note| note.starts_with(&pointer) && note.contains("not a module id")));
    assert_hidden_hint_absent(group, "module");
}

#[test]
fn embedding_module_changes_startup_conversion_even_when_off() {
    assert_unused_module_still_changes_startup_conversion("embedding", "off");
}

#[test]
fn rerank_module_changes_startup_conversion_on_the_remote_backend() {
    assert_unused_module_still_changes_startup_conversion("rerank_backend", "remote");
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

async fn assert_unused_key_still_prefetches(group: &str) {
    let base = json!({(group): {"provider": "synapse"}});
    let [a, b] = field_pair(
        &base,
        &format!("/{group}/api_key"),
        json!({"kind": "vault", "key": {"vault_ref": "first"}}),
        json!({"kind": "vault", "key": {"vault_ref": "second"}}),
    );
    for (user, id) in [(a, "first"), (b, "second")] {
        let (reads, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let vault = crate::vault::Vault::new(Arc::new(VaultReads(reads)));
        super::register_vault_keys(&UserTier::from_managed(user), &vault);
        vault.start();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), observed.recv())
                .await
                .expect("starting the vault prefetched the stored credential")
                .as_deref(),
            Some(id)
        );
    }
    assert_hidden_hint_absent(group, "api_key");
}

#[tokio::test]
async fn embedding_api_key_changes_prefetch_on_the_local_engine() {
    assert_unused_key_still_prefetches("embedding").await;
}

#[tokio::test]
async fn rerank_api_key_changes_prefetch_on_the_local_engine() {
    assert_unused_key_still_prefetches("rerank_backend").await;
}
