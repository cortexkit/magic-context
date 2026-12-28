//! A default build and a `managed-settings` build resolve the same settings
//! from equivalent files: a 0.49 user file as today's reader takes it, and
//! the same file converted, as the daemon delivers it and as `config_files`
//! reads it.

use serde_json::{json, Value};
use subc_client_rs::config::{Layer, LayerValue, ValidationContext};

use crate::config::{convert_tests::convert, UserTier};
use crate::pass::Settings;
use crate::vault::Vault;

/// Fail unless `actual` and `expected` are the same settings, field by
/// field, the embedding provider and the reranker included.
pub(super) fn assert_same(actual: &Settings, expected: &Settings, case: &str) {
    let plain = |settings: &Settings| {
        let mut settings = settings.clone();
        settings.embedding = None;
        settings.rerank = crate::search::rerank::Reranker::Off;
        format!("{settings:?}")
    };
    assert_eq!(plain(actual), plain(expected), "{case}");
    assert!(
        actual.rerank == expected.rerank,
        "{case}: {:?} != {:?}",
        actual.rerank,
        expected.rerank
    );
    let embedding = |settings: &Settings| {
        settings.embedding.as_ref().map(|provider| {
            (
                format!("{provider:?}"),
                provider.model_id(),
                provider.chunk_model_id(),
                provider.endpoint().map(str::to_owned),
                provider.query_wording_for_test(),
            )
        })
    };
    assert_eq!(embedding(actual), embedding(expected), "{case}");
    assert!(
        actual
            .embedding
            .as_ref()
            .and_then(|provider| provider.api_key_for_test())
            == expected
                .embedding
                .as_ref()
                .and_then(|provider| provider.api_key_for_test()),
        "{case}: the embedding key differs"
    );
}

/// The effective view the daemon delivers for `user`, converted to a
/// `UserTier`.
fn delivered(user: &Value) -> UserTier {
    let tuple = crate::config::review::schema()
        .review_tuple(
            &[LayerValue::new(Layer::User, user.clone())],
            &ValidationContext::new("magic-context", None),
        )
        .unwrap_or_else(|refusal| panic!("{refusal:?} for {user}"));
    UserTier::from_view(&tuple.effective, &tuple.sources)
}

/// Project files a cloned repository could carry.
fn projects() -> Vec<Value> {
    vec![
        json!({}),
        json!({
            "execute_threshold_percentage": 75,
            "rerank": {"provider": "off"},
            "memory": {"injection_budget_tokens": 8000, "git_commit_indexing": {"enabled": true}},
            "embedding": {"model": "other-model", "max_input_tokens": 1024},
            "mural": {"enabled": false},
            "prompt_surface": {"default": "full"}
        }),
        json!({
            "execute_threshold_tokens": {"anthropic/claude-opus-5-5": 160000},
            "execute_threshold_percentage": {"openai/gpt-5": 88},
            "protected_tokens": 20000,
            "caveman_text_compression": {"enabled": true},
            "commit_cluster_trigger": {"min_clusters": 2},
            "keep_reasoning_tokens": 3000
        }),
    ]
}

const MODELS: [&str; 4] = [
    "anthropic/claude-opus-5-5",
    "openai/gpt-5",
    "openrouter/anthropic/claude-3.5-sonnet",
    "google-vertex-anthropic/claude-3-5-sonnet@20240620",
];

#[test]
fn equivalent_files_resolve_to_the_same_settings_in_both_builds() {
    let vault = Vault::none();
    let path = std::path::Path::new("/settings/magic-context.jsonc");
    for (name, file) in crate::config::convert_tests::corpus() {
        let (converted, _) = convert(&file);
        let readers = [
            ("as delivered", delivered(&converted)),
            (
                "as config_files reads it",
                UserTier::from_managed(converted.clone()),
            ),
        ];
        for (how, tier) in &readers {
            for project in projects() {
                for model in MODELS {
                    let case = format!("{name}, {how}, project {project}, {model}");
                    let expected = crate::config::test_support::resolve_tiers(
                        Some(&file),
                        Some(&project),
                        model,
                        200_000,
                        &vault,
                    );
                    let actual = crate::config::test_support::resolve_tiers(
                        Some(tier.value()),
                        Some(&project),
                        model,
                        200_000,
                        &vault,
                    );
                    assert_same(&actual, &expected, &case);
                }
                assert_eq!(
                    crate::config::catalog_config_for_test(Some(tier.value()), &[&project], path),
                    crate::config::catalog_config_for_test(Some(&file), &[&project], path),
                    "{name}, {how}, project {project}"
                );
            }
            assert_eq!(dreamer(tier.value()), dreamer(&file), "{name}, {how}");
        }
    }
}

/// What the dreamer runs with: its budget, which projects it runs for and
/// the schedule of each task the declared schema names. A schedule for a
/// task no installed memory pack declares is never run, and the conversion
/// removes it.
///
/// Which projects is asked of project ids, the only keys a project can have
/// (`pj-` and 16 hex digits): the conversion removes a listed id of another
/// shape, such as a 0.49 `git:` identity, since no project carries it.
fn dreamer(user: &Value) -> Option<(u64, Vec<bool>, Vec<String>)> {
    let candidates = ["pj-0000000000000001", "pj-ffffffffffffffff"];
    let installed = crate::config::review::declared_task_kinds();
    crate::config::test_support::dreamer_settings(Some(user)).map(|settings| {
        let schedules =
            crate::config::test_support::TASK_KINDS
                .iter()
                .filter(|kind| installed.contains(**kind))
                .map(|kind| {
                    settings.schedules.get(*kind).cloned().unwrap_or_else(|| {
                        crate::dreamer::engine::default_schedule(kind).to_owned()
                    })
                })
                .collect();
        let projects = candidates
            .iter()
            .map(|project| settings.runs_for(project))
            .collect();
        (settings.budget_tokens, projects, schedules)
    })
}

/// The one place the conversion changes a meaning: a number
/// `keep_reasoning_tokens` becomes the map's `default`, so a project's map
/// now merges into it instead of replacing it.
#[test]
fn a_number_keep_reasoning_tokens_survives_a_projects_map_once_converted() {
    let vault = Vault::none();
    let file = json!({"keep_reasoning_tokens": 4000});
    let project = json!({"keep_reasoning_tokens": {"anthropic/*": 8000}});
    let today = crate::config::test_support::resolve_tiers(
        Some(&file),
        Some(&project),
        "openai/gpt-5",
        200_000,
        &vault,
    );
    assert_eq!(today.keep_reasoning_tokens, 10_000);
    let converted = delivered(&convert(&file).0);
    let managed = crate::config::test_support::resolve_tiers(
        Some(converted.value()),
        Some(&project),
        "openai/gpt-5",
        200_000,
        &vault,
    );
    assert_eq!(managed.keep_reasoning_tokens, 4000);
    // The project's own model still gets the project's value either way.
    let anthropic = crate::config::test_support::resolve_tiers(
        Some(converted.value()),
        Some(&project),
        "anthropic/claude-opus-5-5",
        200_000,
        &vault,
    );
    assert_eq!(anthropic.keep_reasoning_tokens, 8000);
}

#[test]
fn whether_the_person_set_a_threshold_shows_the_same_in_both_builds() {
    let vault = Vault::none();
    for file in [
        json!({}),
        json!({"execute_threshold_percentage": 65}),
        json!({"execute_threshold_percentage": {"anthropic/claude-opus-5-5": 80}}),
    ] {
        let (converted, _) = convert(&file);
        let tier = delivered(&converted);
        for model in MODELS {
            assert_eq!(
                crate::config::test_support::resolve_tiers(
                    Some(tier.value()),
                    None,
                    model,
                    200_000,
                    &vault
                )
                .execute_threshold_source,
                crate::config::test_support::resolve_tiers(
                    Some(&file),
                    None,
                    model,
                    200_000,
                    &vault
                )
                .execute_threshold_source,
                "{file}, {model}"
            );
        }
    }
}
