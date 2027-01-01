//! `convert_0_49` against the shapes today's reader accepts, the 0.49
//! leftovers, and real-looking user files.

use serde_json::{json, Value};

use super::convert::convert_0_49;
use super::edit::apply;
#[cfg(test)]
use super::edit::Edit;

/// The file after conversion, and the notes.
pub fn convert(file: &Value) -> (Value, Vec<String>) {
    let (edits, notes) = convert_0_49(file);
    let text = apply(&file.to_string(), &edits).expect("the edits apply");
    (
        serde_json::from_str(&text).expect("the result is JSON"),
        notes,
    )
}

#[test]
fn legacy_switches_stay_off_after_conversion() {
    let (converted, _) = convert(&json!({"dreamer": {"inject_docs": false, "tasks": {
        "retrospective": {"schedule": ""}, "promote-primers": {"schedule": ""}
    }}}));
    assert_eq!(
        converted["dreamer"]["tasks"]["reflect-events"]["schedule"],
        ""
    );
    assert_eq!(
        converted["dreamer"]["tasks"]["refresh-primers"]["schedule"],
        ""
    );
    assert_eq!(converted["project_docs"]["enabled"], false);

    let (converted, _) = convert(&json!({"dreamer": {"tasks": {
        "retrospective": {"schedule": "1 2 * * *"}, "promote-primers": {"schedule": "3 4 * * *"}
    }}}));
    assert_eq!(
        converted["dreamer"]["tasks"]["reflect-events"]["schedule"],
        "1 2 * * *"
    );
    assert!(converted["dreamer"]["tasks"]
        .get("refresh-primers")
        .is_none());
}

#[test]
fn new_switches_win_and_a_second_conversion_is_a_no_op() {
    let (converted, _) = convert(&json!({
        "project_docs": {"enabled": true},
        "dreamer": {"inject_docs": false, "tasks": {
            "retrospective": {"schedule": ""}, "promote-primers": {"schedule": ""},
            "reflect-events": {"schedule": "1 2 * * *"}, "refresh-primers": {"schedule": "3 4 * * *"}
        }}
    }));
    assert_eq!(
        converted,
        json!({
            "project_docs": {"enabled": true},
            "dreamer": {"tasks": {
                "reflect-events": {"schedule": "1 2 * * *"}, "refresh-primers": {"schedule": "3 4 * * *"}
            }}
        })
    );
    assert!(convert_0_49(&converted).0.is_empty());
    let (converted, _) = convert(&json!({"dreamer": {"inject_docs": false, "tasks": {
        "retrospective": {"schedule": ""}, "promote-primers": {"schedule": ""}
    }}}));
    assert!(convert_0_49(&converted).0.is_empty());
}

#[test]
fn keeper_inherits_only_a_complete_verify_opt_out_when_no_custom_pack_verifies() {
    let both_off = json!({"dreamer":{"tasks":{
        "verify":{"schedule":""}, "verify-broad":{"schedule":""}
    }}});
    let (converted, _) = convert(&both_off);
    assert_eq!(
        converted["dreamer"]["tasks"],
        json!({"keeper":{"schedule":""}})
    );
    let mut one_off = both_off.clone();
    one_off["dreamer"]["tasks"]["verify-broad"]["schedule"] = json!("0 2 * * 1");
    assert!(convert(&one_off).0["dreamer"]["tasks"]
        .get("keeper")
        .is_none());
    let mut has_new = both_off.clone();
    has_new["dreamer"]["tasks"]["keeper"] = json!({"schedule":"3 4 * * *"});
    assert_eq!(
        convert(&has_new).0["dreamer"]["tasks"]["keeper"]["schedule"],
        "3 4 * * *"
    );

    let mut installed = crate::memory_profile::bundled_task_kinds();
    installed.insert("verify".into());
    let (edits, _) = super::convert::convert_with_tasks(&both_off, &installed);
    let converted: Value =
        serde_json::from_str(&apply(&both_off.to_string(), &edits).unwrap()).unwrap();
    assert_eq!(
        converted["dreamer"]["tasks"],
        json!({"verify":{"schedule":""}})
    );
}

/// Real-looking 0.49 user files, by name. Each is something a person could
/// have in `~/.config/cortexkit/magic-context.jsonc` today, and none holds a
/// value the converter can't convert (a literal key, `{env:…}`).
pub fn corpus() -> Vec<(&'static str, Value)> {
    vec![
        ("empty", json!({})),
        (
            "an OpenCode user on the plugin's defaults with a few changes",
            json!({
                "$schema": "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
                "execute_threshold_percentage": {"default": 70, "anthropic/claude-opus-5-5": 80},
                "cache_ttl": {"default": "5m", "anthropic/claude-opus-5-5": "1h"},
                "protected_tags": 20,
                "historian": {"model": "anthropic/claude-haiku-5-5", "two_pass": true},
                "dreamer": {
                    "model": "anthropic/claude-sonnet-5-5",
                    "disable": false,
                    "tasks": {
                        "verify": {"schedule": "0 4 * * *", "model": "anthropic/claude-sonnet-5-5"},
                        "retrospective": {"schedule": "0 5 * * *"},
                        "maintain-docs": {"schedule": "", "max_tokens": 12000}
                    }
                },
                "embedding": {"provider": "local", "model": "nomic-embed-text-v1.5"},
                "memory": {"enabled": true, "injection_budget_tokens": 6000, "retrieval_count_promotion_threshold": 3},
                "temporal_awareness": true,
                "clock_note": "1h"
            }),
        ),
        (
            "a person on a hosted embedding endpoint and reranker",
            json!({
                "embedding": {
                    "provider": "openai-compatible",
                    "endpoint": "https://api.voyageai.com/v1",
                    "model": "voyage-3",
                    "api_key": "{vault:voyage}",
                    "input_type": "document",
                    "query_input_type": "query",
                    "query_instruction": false,
                    "document_prefix": "passage: ",
                    "truncate": "END",
                    "dimensions": 1024,
                    "max_input_tokens": 8000
                },
                "rerank": {
                    "provider": "remote",
                    "endpoint": "https://api.cohere.com/v2",
                    "model": "rerank-v3.5",
                    "api_key": "{vault:cohere}",
                    "timeout_ms": 20000,
                    "top_n": 10
                },
                "keep_reasoning_tokens": 4000
            }),
        ),
        (
            "a person who switched things off",
            json!({
                "clock_note": false,
                "rerank": {"provider": "off"},
                "dreamer": {"disable": true, "maxTokens": 5000000},
                "caveman_text_compression": {"enabled": true, "min_chars": 800},
                "commit_cluster_trigger": {"enabled": false, "min_clusters": 5},
                "compaction": {"enabled": false},
                "keep_subagents": true,
                "language": "tr",
                "mural": {"enabled": true, "model": "ignored"},
                "memory": {
                    "auto_promote": false,
                    "auto_search": {"enabled": false, "score_threshold": 0.7, "min_prompt_chars": 40},
                    "git_commit_indexing": {"enabled": true, "since_days": 90, "max_commits": 5000}
                },
                "history_budget_percentage": 0.25
            }),
        ),
        (
            "a file with values today's reader ignores",
            json!({
                "execute_threshold_percentage": 95,
                "keep_reasoning_tokens": {"default": 5000, "openai/*": 0, "bad key": 3, "google/gemini-3-pro": 2000000},
                "protected_tokens": 100,
                "history_budget_percentage": 0.9,
                "clock_note": "soon",
                "prompt_surface": {
                    "default": "compact",
                    "models": {"anthropic/claude-opus-5-5": "light", "openai/gpt-5": "tiny"},
                    "tool_descriptions": {"ctx_search": "Search everything.", "ctx_unknown": "Nothing."}
                },
                "embedding": {"provider": "ollama", "module": "not a module", "dimensions": 99999},
                "rerank": {"provider": 3, "top_n": 50, "timeout_ms": 12.5},
                "dreamer": {"projects": "every", "maxTokens": -1, "tasks": {"verify": {"schedule": "every day"}, "curate": "weekly"}},
                "memory": {"enabled": "yes", "injection_budget_tokens": 100}
            }),
        ),
        (
            "model maps with provider and model names of every kind",
            json!({
                "execute_threshold_tokens": {
                    "openrouter/anthropic/claude-3.5-sonnet": 150000,
                    "qwen2.5:7b": 30000,
                    "default": 120000
                },
                "keep_reasoning_tokens": {"google-vertex-anthropic/claude-3-5-sonnet@20240620": 2000, "openai/*": 1000},
                "protected_tokens": 12000,
                "protected_tools": {"mcp_read": 2, "todowrite": 0},
                "prompt_surface": {"models": {"default": "light", "openrouter/x-ai/grok-5": "full"}}
            }),
        ),
        (
            "a dreamer limited to some projects, on a federated Synapse",
            json!({
                "dreamer": {
                    "projects": [" git:abc ", "dir:def"],
                    "tasks": {"curate-workspace": {"schedule": "0 1 * * 1"}, "promote-primers": {"schedule": "0 3 * * *"}}
                },
                "embedding": {"provider": "synapse", "module": "fed:0123456789abcdef0123456789abcdef:synapse"},
                "rerank": {"module": " synapse ", "provider": "synapse"},
                "prompt_surface": {"guidance_override_text": "## Magic Context\nKeep it short.", "default": "light"}
            }),
        ),
    ]
}

#[test]
fn each_reshape_converts_as_the_design_table_says() {
    for (file, converted) in [
        (json!({"clock_note": false}), json!({"clock_note": "off"})),
        (json!({"clock_note": "30m"}), json!({"clock_note": "30m"})),
        // Valid before the setting had a maximum.
        (
            json!({"memory": {"injection_budget_tokens": 2000000}}),
            json!({"memory": {"injection_budget_tokens": 1000000}}),
        ),
        (
            json!({"clock_note": " 045m "}),
            json!({"clock_note": "45m"}),
        ),
        (
            json!({"execute_threshold_percentage": 70}),
            json!({"execute_threshold_percentage": {"default": 70}}),
        ),
        (
            json!({"execute_threshold_percentage": {"default": 70, "openai/gpt-5": 60}}),
            json!({"execute_threshold_percentage": {"default": 70, "openai/gpt-5": 60}}),
        ),
        (
            json!({"execute_threshold_tokens": {"anthropic/claude-opus-5-5": 150000}}),
            json!({"execute_threshold_tokens": {"anthropic/claude-opus-5-5": 150000}}),
        ),
        (
            json!({"keep_reasoning_tokens": 5000}),
            json!({"keep_reasoning_tokens": {"default": 5000}}),
        ),
        (
            json!({"keep_reasoning_tokens": {"default": 5000, "anthropic/*": 0}}),
            json!({"keep_reasoning_tokens": {"default": 5000, "anthropic/*": 0}}),
        ),
        (
            json!({"protected_tokens": 8000}),
            json!({"protected_tokens": {"kind": "tokens", "tokens": 8000}}),
        ),
        (
            json!({"embedding": {"query_instruction": false}}),
            json!({"embedding": {"query_instruction": {"kind": "none"}}}),
        ),
        (
            json!({"embedding": {"query_instruction": "Represent this query: "}}),
            json!({"embedding": {"query_instruction": {"kind": "text", "text": "Represent this query: "}}}),
        ),
        (
            json!({"embedding": {"document_prefix": ""}}),
            json!({"embedding": {"document_prefix": {"kind": "text", "text": ""}}}),
        ),
        (
            json!({"embedding": {"provider": "local"}}),
            json!({"embedding": {"provider": "synapse"}}),
        ),
        (
            json!({"embedding": {"provider": "openai-compatible", "api_key": "{vault:openai}"}}),
            json!({"embedding": {"provider": "openai-compatible", "api_key": {"kind": "vault", "key": {"vault_ref": "openai"}}}}),
        ),
        (
            json!({"rerank": {"api_key": " {vault: cohere } "}}),
            json!({"rerank": {}, "rerank_backend": {"api_key": {"kind": "vault", "key": {"vault_ref": "cohere"}}}}),
        ),
        (
            json!({"rerank": {"provider": "off", "module": "synapse"}}),
            json!({"rerank": {"enabled": false}, "rerank_backend": {"module": "synapse"}}),
        ),
        (
            json!({"rerank": {"provider": "off", "enabled": true}}),
            json!({"rerank": {"enabled": false}}),
        ),
        (
            json!({"rerank": {"provider": "cohere"}}),
            json!({"rerank": {}, "rerank_backend": {"provider": "synapse"}}),
        ),
        (
            json!({"rerank": {"provider": "remote", "timeout_ms": 20000}}),
            json!({"rerank": {"timeout_ms": 15000}, "rerank_backend": {"provider": "remote"}}),
        ),
        (
            json!({"dreamer": {"disable": true}}),
            json!({"dreamer": {"enabled": false}}),
        ),
        (
            json!({"dreamer": {"disable": false}}),
            json!({"dreamer": {"enabled": true}}),
        ),
        (
            json!({"dreamer": {"maxTokens": 5000000}}),
            json!({"dreamer": {"max_tokens": 5000000}}),
        ),
        (
            json!({"dreamer": {"maxTokens": 5000000, "max_tokens": 1}}),
            json!({"dreamer": {"max_tokens": 5000000}}),
        ),
        (
            json!({"dreamer": {"projects": [" pj-16a17c32f5e0199b ", "pj-5e35d7b9a79f35ee"]}}),
            json!({"dreamer": {"maintenance_default": "listed", "project_settings": {
                "pj-16a17c32f5e0199b": {"maintenance": "on"},
                "pj-5e35d7b9a79f35ee": {"maintenance": "on"}
            }}}),
        ),
        (
            json!({"dreamer": {"projects": {"kind": "all"}, "branches": {"pj-16a17c32f5e0199b": [" release/1.x ", ""]}}}),
            json!({"dreamer": {"project_settings": {"pj-16a17c32f5e0199b": {"branches": ["release/1.x"]}}}}),
        ),
        (
            json!({"dreamer":{"tasks":{"keeper":{"projects":[" git:abc ", "dir:def"]}}}}),
            json!({"dreamer":{"tasks":{"keeper":{"projects":{"kind":"listed", "projects":["git:abc", "dir:def"]}}}}}),
        ),
        (
            json!({"dreamer":{"tasks":{"keeper":{"projects":[]}}}}),
            json!({"dreamer":{"tasks":{"keeper":{"projects":{"kind":"listed", "projects":[]}}}}}),
        ),
        (
            json!({"dreamer": {"tasks": {"curate": {"schedule": "0 4 * * *"}, "retrospective": {"schedule": "0 5 * * *"}}}}),
            json!({"dreamer": {"tasks": {"curate": {"schedule": "0 4 * * *"}, "reflect-events": {"schedule": "0 5 * * *"}}}}),
        ),
        (
            json!({"temporal_awareness": true, "language": "en"}),
            json!({"language": "en"}),
        ),
    ] {
        let (actual, _) = convert(&file);
        assert_eq!(actual, converted, "{file}");
    }
}

#[test]
fn values_todays_reader_ignores_are_removed_with_a_note_naming_them() {
    for (file, pointer) in [
        (
            json!({"execute_threshold_percentage": 95}),
            "/execute_threshold_percentage",
        ),
        (
            json!({"execute_threshold_percentage": {"default": 10}}),
            "/execute_threshold_percentage/default",
        ),
        (
            json!({"execute_threshold_tokens": {"x": 10}}),
            "/execute_threshold_tokens/x",
        ),
        (
            json!({"keep_reasoning_tokens": -5}),
            "/keep_reasoning_tokens",
        ),
        (
            json!({"keep_reasoning_tokens": {"bad key": 3}}),
            "/keep_reasoning_tokens/bad key",
        ),
        (json!({"protected_tokens": 100}), "/protected_tokens"),
        (
            json!({"protected_tools": {"read": 1.5}}),
            "/protected_tools/read",
        ),
        (
            json!({"history_budget_percentage": 0.9}),
            "/history_budget_percentage",
        ),
        (json!({"memory": {"enabled": "yes"}}), "/memory/enabled"),
        (json!({"memory": "on"}), "/memory"),
        (json!({"clock_note": "soon"}), "/clock_note"),
        (json!({"clock_note": true}), "/clock_note"),
        (
            json!({"prompt_surface": {"default": "compact"}}),
            "/prompt_surface/default",
        ),
        (
            json!({"prompt_surface": {"models": {"x": "tiny"}}}),
            "/prompt_surface/models/x",
        ),
        (
            json!({"prompt_surface": {"tool_descriptions": {"ctx_unknown": "x"}}}),
            "/prompt_surface/tool_descriptions/ctx_unknown",
        ),
        (
            json!({"embedding": {"module": "not a module"}}),
            "/embedding/module",
        ),
        (
            json!({"embedding": {"dimensions": 99999}}),
            "/embedding/dimensions",
        ),
        (
            json!({"embedding": {"query_instruction": true}}),
            "/embedding/query_instruction",
        ),
        (json!({"rerank": {"top_n": 50}}), "/rerank/top_n"),
        (
            json!({"rerank": {"timeout_ms": 12.5}}),
            "/rerank/timeout_ms",
        ),
        (json!({"dreamer": {"maxTokens": -1}}), "/dreamer/maxTokens"),
        (
            json!({"dreamer": {"tasks": {"curate": {"schedule": "every day"}}}}),
            "/dreamer/tasks/curate/schedule",
        ),
        (
            json!({"dreamer": {"tasks": {"curate": "weekly"}}}),
            "/dreamer/tasks/curate",
        ),
    ] {
        let (edits, notes) = convert_0_49(&file);
        assert!(edits.contains(&Edit::remove(pointer)), "{file}: {edits:?}");
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with(&format!("{pointer}: "))),
            "{file}: {notes:?}"
        );
    }
    // Converted to what today's reader made of them.
    for (file, converted) in [
        (
            json!({"embedding": {"provider": "ollama"}}),
            json!({"embedding": {"provider": "off"}}),
        ),
        (
            json!({"dreamer": {"projects": "every"}}),
            json!({"dreamer": {"maintenance_default": "listed"}}),
        ),
        (
            json!({"execute_threshold_tokens": {"default": 120000.5}}),
            json!({"execute_threshold_tokens": {"default": 120000}}),
        ),
    ] {
        let (actual, notes) = convert(&file);
        assert_eq!(actual, converted, "{file}");
        assert!(!notes.is_empty(), "{file}");
    }
}

#[test]
fn a_literal_key_or_an_expansion_stays_with_a_note_naming_the_field() {
    for (file, pointer) in [
        (
            json!({"embedding": {"api_key": "sk-literal"}}),
            "/embedding/api_key",
        ),
        (
            json!({"rerank": {"api_key": "{env:COHERE_KEY}"}}),
            "/rerank/api_key",
        ),
        (
            json!({"embedding": {"endpoint": "{env:EMBED_URL}/v1"}}),
            "/embedding/endpoint",
        ),
        (
            json!({"prompt_surface": {"guidance_override_text": "{file:guidance.md}"}}),
            "/prompt_surface/guidance_override_text",
        ),
        (json!({"language": "{env:LANG}"}), "/language"),
        // References with a part missing. If the key were removed, the
        // endpoint would get the person's texts without one.
        (
            json!({"embedding": {"api_key": {"vault_ref": "apikey:openai"}}}),
            "/embedding/api_key",
        ),
        (
            json!({"rerank_backend": {"api_key": {"kind": "vault", "key": "apikey:cohere"}}}),
            "/rerank_backend/api_key",
        ),
        (json!({"embedding": {"api_key": 5}}), "/embedding/api_key"),
    ] {
        let (edits, notes) = convert_0_49(&file);
        assert!(edits.is_empty(), "{file}: {edits:?}");
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with(&format!("{pointer}: "))),
            "{file}: {notes:?}"
        );
    }
    let (_, notes) = convert_0_49(&json!({"embedding": {"api_key": "sk-literal"}}));
    assert!(notes[0].contains("vault"), "{notes:?}");
    // An empty key sends no key today; absent says the same.
    let (converted, _) = convert(&json!({"embedding": {"api_key": " "}}));
    assert_eq!(converted, json!({"embedding": {}}));
}

#[test]
fn keys_outside_the_schema_are_removed_and_the_plugins_are_named_as_its() {
    let file = json!({
        "cache_ttl": "5m",
        "historian": {"model": "x"},
        "dreamer": {"model": "y", "tasks": {"retrospective": {"schedule": ""}, "curate": {"model": "z"}}},
        "embedding": {"local_runtime": "onnx"},
        "made_up": 1,
        "memory": {"made_up": true}
    });
    let (edits, notes) = convert_0_49(&file);
    for pointer in [
        "/cache_ttl",
        "/historian",
        "/dreamer/model",
        "/dreamer/tasks/retrospective",
        "/dreamer/tasks/curate/model",
        "/embedding/local_runtime",
    ] {
        assert!(edits.contains(&Edit::remove(pointer)), "{pointer}");
        assert!(
            notes.contains(&format!(
                "{pointer}: belonged to Legacy Magic Context and means nothing to ck-mc; removed (the old file is saved)"
            )),
            "{pointer}: {notes:?}"
        );
    }
    for pointer in ["/made_up", "/memory/made_up"] {
        assert!(edits.contains(&Edit::remove(pointer)), "{pointer}");
        assert!(notes.contains(&format!("{pointer}: not a ck-mc setting; removed")));
    }
}

#[test]
fn conversion_keeps_the_persons_choice_for_own_chats() {
    for (file, choice, source) in [
        (json!({"enabled": false}), Some("nothing"), Some("/enabled")),
        (
            json!({"compaction": {"enabled": false}}),
            Some("memories"),
            Some("/compaction/enabled"),
        ),
        (
            json!({"enabled": false, "compaction": {"enabled": false}}),
            Some("nothing"),
            Some("/enabled"),
        ),
        (
            json!({"enabled": true, "compaction": {"enabled": true}}),
            None,
            None,
        ),
        (
            json!({"own_chats": {"manage": "all"}, "enabled": false}),
            Some("all"),
            None,
        ),
        (
            json!({"own_chats": {"manage": "memories"}, "enabled": false}),
            Some("memories"),
            None,
        ),
        (
            json!({"own_chats": {"manage": "future"}, "enabled": false}),
            Some("nothing"),
            Some("/enabled"),
        ),
    ] {
        let (converted, notes) = convert(&file);
        let expected =
            choice.map_or_else(|| json!({}), |mode| json!({"own_chats": {"manage": mode}}));
        assert_eq!(converted, expected, "{file}");
        if let (Some(source), Some(choice)) = (source, choice) {
            assert!(
                notes.contains(&format!("{source}: now /own_chats/manage {choice:?}")),
                "{notes:?}"
            );
        }
    }
}

#[test]
fn converting_a_converted_file_changes_nothing() {
    let mut files = corpus();
    files.push((
        "every reshape at once",
        json!({
            "clock_note": false,
            "execute_threshold_percentage": 70,
            "keep_reasoning_tokens": 5000,
            "protected_tokens": 8000,
            "embedding": {"provider": "local", "query_instruction": "q: ", "document_prefix": "d: ", "api_key": "{vault:e}"},
            "rerank": {"provider": "off", "api_key": "{vault:r}"},
            "dreamer": {"disable": true, "maxTokens": 9, "projects": ["p"], "branches": {"pj-a": ["release/1.x"]}, "tasks": {"verify": {"schedule": "0 1 * * *"}}},
            "temporal_awareness": false
        }),
    ));
    // A literal key stays, so the second pass notes it again but edits nothing.
    files.push((
        "a literal key",
        json!({"embedding": {"api_key": "sk-literal"}}),
    ));
    for (name, file) in files {
        let (converted, _) = convert(&file);
        let (edits, _) = convert_0_49(&converted);
        assert!(edits.is_empty(), "{name}: {edits:?}");
    }
}

#[test]
fn every_converted_file_passes_the_daemons_review() {
    let schema = super::review::schema();
    for (name, file) in corpus() {
        let (converted, _) = convert(&file);
        let tuple = schema
            .review_tuple(
                &[subc_client_rs::config::LayerValue::new(
                    subc_client_rs::config::Layer::User,
                    converted.clone(),
                )],
                &subc_client_rs::config::ValidationContext::new("magic-context", None),
            )
            .unwrap_or_else(|refusal| panic!("{name}: {refusal:?} for {converted}"));
        let problems = super::review::checks(
            &tuple.effective,
            std::path::Path::new("/settings/magic-context.jsonc"),
        );
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}

#[test]
fn the_converted_text_keeps_the_comments_of_a_real_looking_file() {
    let text = r#"{
  "$schema": "https://raw.githubusercontent.com/cortexkit/magic-context/master/assets/magic-context.schema.json",
  // Summarize a little later than the default.
  "execute_threshold_percentage": 70,
  // Tell me the time every hour; false turns it off.
  "clock_note": false,
  "temporal_awareness": true, // obsolete in 0.50
  "embedding": {
    "provider": "local" // runs on this machine
  },
  "rerank": {
    "provider": "off" // use vector scores as-is
  },
  "dreamer": {
    /* Off while I travel. */
    "disable": true,
    "maxTokens": 5000000
  }
}
"#;
    let parsed = super::jsonc::parse(text);
    let (edits, _) = convert_0_49(&parsed.value);
    let converted = apply(text, &edits).expect("the rewrite applies");
    assert_eq!(
        converted,
        r#"{
  // Summarize a little later than the default.
  "execute_threshold_percentage": {
    "default": 70
  },
  // Tell me the time every hour; false turns it off.
  "clock_note": "off",
  // obsolete in 0.50
  "embedding": {
    "provider": "synapse" // runs on this machine
  },
  "rerank": {
    "enabled": false // use vector scores as-is
  },
  "dreamer": {
    /* Off while I travel. */
    "enabled": false,
    "max_tokens": 5000000
  }
}
"#
    );
}

#[test]
fn the_last_value_is_converted_and_the_bom_and_crlf_are_kept() {
    let text =
        "\u{feff}{\r\n  \"clock_note\": \"1h\",\r\n  \"clock_note\": false // quiet\r\n}\r\n";
    let (edits, _) = convert_0_49(&super::jsonc::parse(text).value);
    assert_eq!(
        apply(text, &edits).unwrap(),
        "\u{feff}{\r\n  \"clock_note\": \"1h\",\r\n  \"clock_note\": \"off\" // quiet\r\n}\r\n"
    );
}

/// The older `dreamer.branches` entries move into each project's own
/// `branches`; an entry for a key that is not a project id, or a value that
/// is not a map, is removed with a note, as the reader skipped it.
#[test]
fn dreamer_branches_move_into_each_projects_settings() {
    let file = json!({"dreamer": {"branches": {"pj-0123456789abcdef": ["master", "release/1.x"], "pj-a": ["next"]}}});
    let (converted, notes) = convert(&file);
    assert_eq!(
        converted,
        json!({"dreamer": {"project_settings": {"pj-0123456789abcdef": {"branches": ["master", "release/1.x"]}}}}),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.starts_with("/dreamer/branches/pj-a: not a project id")),
        "{notes:?}"
    );
    let (converted, _) = convert(&json!({"dreamer": {"branches": ["master"]}}));
    assert_eq!(converted, json!({"dreamer": {}}));
}

/// Every setting the schema declares, written at its default, comes through
/// the conversion untouched. A setting added to the schema and the reader but
/// not to the converter would otherwise be removed from the person's file at
/// every start, as "not a ck-mc setting".
#[test]
fn every_schema_default_survives_conversion() {
    let schema = super::review::schema_value();
    let mut checked = 0;
    for field in super::review::fields() {
        let node = field
            .pointer
            .split('/')
            .skip(1)
            .try_fold(schema, |node, key| node.get("properties")?.get(key));
        let Some(default) = node.and_then(|node| node.get("default")) else {
            continue;
        };
        // The conversion rewrites the person's file only.
        if node.unwrap()["x-ck-layers"] == json!(["project"]) {
            continue;
        }
        let mut file = json!({});
        let mut slot = &mut file;
        let keys: Vec<&str> = field.pointer.split('/').skip(1).collect();
        for key in &keys[..keys.len() - 1] {
            slot = slot
                .as_object_mut()
                .unwrap()
                .entry(*key)
                .or_insert_with(|| json!({}));
        }
        slot.as_object_mut()
            .unwrap()
            .insert(keys[keys.len() - 1].to_owned(), default.clone());
        let (edits, notes) = convert_0_49(&file);
        assert!(edits.is_empty(), "{}: {edits:?} {notes:?}", field.pointer);
        checked += 1;
    }
    assert!(checked > 20, "only {checked} schema defaults were checked");
}

/// This computer's real `dreamer.projects` and `dreamer.branches`: after the
/// conversion the same six projects get maintenance, no other project does,
/// Magic Context's project still has its other live branch,
/// and the daemon accepts the result.
#[test]
fn the_live_project_list_and_branches_keep_their_meaning() {
    /// The other live branch Magic Context's project names on this computer.
    const LIVE_BRANCH: &str = "mode3-clean";
    const LISTED: [&str; 6] = [
        "pj-16a17c32f5e0199b",
        "pj-5e35d7b9a79f35ee",
        "pj-c0f9035834e111ec",
        "pj-5a080e1ad8e37500",
        "pj-d05191a8211c9c85",
        "pj-2c8308f3a2200d3b",
    ];
    let file = json!({"dreamer": {
        "branches": {"pj-16a17c32f5e0199b": [LIVE_BRANCH]},
        "projects": {"kind": "listed", "projects": LISTED}
    }});
    let read = |file: &Value| {
        super::dreamer_settings(Some(super::UserTier::from_managed(file.clone()).value())).unwrap()
    };
    let before = read(&file);
    let (converted, notes) = convert(&file);
    assert_eq!(
        converted,
        json!({"dreamer": {
            "maintenance_default": "listed",
            "project_settings": {
                "pj-16a17c32f5e0199b": {"maintenance": "on", "branches": [LIVE_BRANCH]},
                "pj-5e35d7b9a79f35ee": {"maintenance": "on"},
                "pj-c0f9035834e111ec": {"maintenance": "on"},
                "pj-5a080e1ad8e37500": {"maintenance": "on"},
                "pj-d05191a8211c9c85": {"maintenance": "on"},
                "pj-2c8308f3a2200d3b": {"maintenance": "on"}
            }
        }}),
        "{notes:?}"
    );
    let after = read(&converted);
    let unlisted = "pj-0000000000000001";
    for project in LISTED.into_iter().chain([unlisted]) {
        let expected = project != unlisted;
        assert_eq!(before.runs_for(project), expected, "before: {project}");
        assert_eq!(after.runs_for(project), expected, "after: {project}");
        assert_eq!(
            after.keeper_runs_for(project),
            expected,
            "keeper: {project}"
        );
    }
    assert_eq!(before.branches, after.branches);
    assert_eq!(
        after.branches["pj-16a17c32f5e0199b"],
        vec![LIVE_BRANCH.to_owned()]
    );
    for pointer in ["/dreamer/projects", "/dreamer/branches"] {
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with(&format!("{pointer}: "))),
            "{pointer}: {notes:?}"
        );
    }
    super::review::schema()
        .review_tuple(
            &[subc_client_rs::config::LayerValue::new(
                subc_client_rs::config::Layer::User,
                converted.clone(),
            )],
            &subc_client_rs::config::ValidationContext::new("magic-context", None),
        )
        .unwrap_or_else(|refusal| panic!("{refusal:?} for {converted}"));
    assert!(convert_0_49(&converted).0.is_empty());
}

/// A file that already sets a per-project key is read by those keys alone,
/// so the older keys beside them are only removed, whatever they said.
#[test]
fn older_project_keys_beside_the_per_project_keys_are_removed() {
    let file = json!({"dreamer": {
        "maintenance_default": "all",
        "projects": ["pj-0123456789abcdef"],
        "branches": {"pj-0123456789abcdef": ["next"]}
    }});
    let (converted, notes) = convert(&file);
    assert_eq!(
        converted,
        json!({"dreamer": {"maintenance_default": "all"}})
    );
    for pointer in ["/dreamer/projects", "/dreamer/branches"] {
        assert!(
            notes.contains(&format!("{pointer}: ignored, since dreamer.maintenance_default or dreamer.project_settings is set and takes its place; removed")),
            "{pointer}: {notes:?}"
        );
    }
}
