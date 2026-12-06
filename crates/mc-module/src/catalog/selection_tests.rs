use super::{
    catalog_answer, definition, lab_answer_bytes, render_text, tests::example_catalog_config,
    ShippedGuidance, TextFlags,
};
use cortexkit_role_compaction::wire::Refusal;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn answer(arguments: &Value) -> Value {
    catalog_answer(arguments, &example_catalog_config()).unwrap()
}

fn refusal(arguments: Value) -> Refusal {
    catalog_answer(&arguments, &example_catalog_config())
        .unwrap_err()
        .into_refusal()
}

#[test]
fn tools_and_direct_keep_provider_order_and_the_original_entries() {
    let legacy = answer(&json!({"params": {"compacting": true}}));
    let mut request = json!({"params": {"compacting": true,
        "tools": ["ctx_search", "ctx_memory", "ctx_note"]}});
    let note = &legacy["tools"][2];
    let memory = &legacy["tools"][3];
    let search = &legacy["tools"][4];
    assert_eq!(note["name"], "ctx_note");
    assert_eq!(memory["name"], "ctx_memory");
    assert_eq!(search["name"], "ctx_search");
    let selected = answer(&request);
    assert_eq!(selected["tools"], json!([note, memory, search]));
    assert_ne!(selected["catalog_digest"], legacy["catalog_digest"]);

    request["params"]["direct"] = json!(["ctx_search", "ctx_note"]);
    let direct = answer(&request);
    assert_eq!(direct["tools"], json!([note, search]));
    assert_ne!(direct["catalog_digest"], selected["catalog_digest"]);
    assert_eq!(direct, answer(&request));
    for field in ["presets", "user_commands", "capabilities"] {
        assert!(legacy.get(field).is_some(), "{field}");
        assert_eq!(direct[field], legacy[field], "{field}");
    }
    request["params"]["tools"] = json!(["ctx_note", "ctx_search"]);
    assert_eq!(answer(&request), direct);
    request["digest_only"] = json!(true);
    assert_eq!(
        answer(&request),
        json!({
            "generation": direct["generation"], "catalog_digest": direct["catalog_digest"],
        })
    );

    request["digest_only"] = json!(false);
    request["params"]["direct"] = json!([]);
    let empty = answer(&request);
    assert_eq!(empty["tools"], json!([]));
    assert_ne!(empty["catalog_digest"], direct["catalog_digest"]);
}

#[test]
fn selectors_refuse_the_first_invalid_element() {
    for (params, field) in [
        (json!({"tools": "ctx_note"}), "params.tools"),
        (json!({"tools": []}), "params.tools"),
        (json!({"tools": ["no_such_tool"]}), "params.tools[0]"),
        (
            json!({"tools": ["ctx_note", "ctx_note"]}),
            "params.tools[1]",
        ),
        (json!({"tools": ["ctx_note", 1]}), "params.tools[1]"),
        (json!({"tools": ["no_such_tool", 1]}), "params.tools[0]"),
        (
            json!({"tools": ["ctx_note"], "direct": ["ctx_search"]}),
            "params.direct[0]",
        ),
        (
            json!({"tools": ["ctx_note"], "direct": ["ctx_note", "ctx_note"]}),
            "params.direct[1]",
        ),
        (
            json!({"tools": ["ctx_note"], "direct": ["ctx_note", 1]}),
            "params.direct[1]",
        ),
        (
            json!({"tools": ["ctx_note"], "direct": null}),
            "params.direct",
        ),
        (json!({"direct": []}), "params.direct"),
    ] {
        let error = refusal(json!({"params": params}));
        assert_eq!(error.code, "invalid_request", "{params}");
        assert_eq!(error.detail, Some(json!({"field": field})), "{params}");
    }
}

#[test]
fn selectors_cannot_restore_tools_removed_by_existing_filters() {
    let mut config = example_catalog_config();
    for (request, memory_enabled) in [
        (
            json!({"preset": "head", "params": {"tools": ["ctx_reduce"]}}),
            true,
        ),
        (
            json!({"preset": "worker", "params": {"compacting": true, "tools": ["ctx_memory"]}}),
            true,
        ),
        (
            json!({"params": {"tools": ["ctx_search"], "exclude": ["ctx_search"]}}),
            true,
        ),
        (
            json!({"params": {"scope": "read", "tools": ["ctx_note"]}}),
            true,
        ),
        (json!({"params": {"tools": ["ctx_memory"]}}), false),
    ] {
        config.memory_enabled = memory_enabled;
        let error = catalog_answer(&request, &config)
            .unwrap_err()
            .into_refusal();
        assert_eq!(error.code, "invalid_request", "{request}");
        assert_eq!(
            error.detail,
            Some(json!({"field": "params.tools[0]"})),
            "{request}"
        );
    }
}

#[test]
fn guidance_and_composition_follow_only_returned_tools() {
    let names = json!(["ctx_expand", "ctx_note", "ctx_search"]);
    let mut request = json!({
        "preset": "head", "system_text": {"preset": "head", "params": {}},
        "params": {"compacting": true, "tools": ["ctx_expand", "ctx_note", "ctx_memory", "ctx_search"],
                   "direct": names},
        "composition": {"compaction": {"provider": crate::MODULE_ID}, "providers": [{
            "provider": crate::MODULE_ID,
            "tools": [{"name": "ctx_expand"}, {"name": "ctx_note"}, {"name": "ctx_search"}],
        }]},
    });
    let direct = answer(&request);
    assert_eq!(direct["system_text"]["tool_names"], names);
    let text = direct["system_text"]["text"].as_str().unwrap();
    assert!(!text.contains("ctx_memory"));
    assert!(!text.contains("ctx_reduce"));
    request["params"]["tools"] = names.clone();
    request["params"].as_object_mut().unwrap().remove("direct");
    assert_eq!(direct, answer(&request));
    request["composition"]["providers"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "ctx_memory"}));
    assert_eq!(
        refusal(request).detail,
        Some(json!({"field": "composition"}))
    );
}

#[test]
fn narrowed_digest_only_covers_the_same_text_as_the_full_answer() {
    let mut request = json!({
        "params": {"tools": ["ctx_note", "ctx_memory", "ctx_search"],
                   "direct": ["ctx_note", "ctx_search"]},
        "system_text": {"params": {}},
    });
    let without_memory = answer(&request);
    request["params"]["direct"] = json!(["ctx_search", "ctx_memory", "ctx_note"]);
    let with_memory = answer(&request);
    for field in ["text", "item_digest", "preflight_digest"] {
        assert_ne!(
            without_memory["system_text"][field], with_memory["system_text"][field],
            "{field}"
        );
    }
    assert_ne!(
        without_memory["catalog_digest"],
        with_memory["catalog_digest"]
    );
    request["params"]["direct"] = json!(["ctx_note", "ctx_search"]);
    request["digest_only"] = json!(true);
    assert_eq!(
        answer(&request),
        json!({
            "generation": without_memory["generation"],
            "catalog_digest": without_memory["catalog_digest"],
        })
    );
}

#[test]
fn guidance_distinguishes_unselected_from_codemode_only_required_tools() {
    let mut request = json!({"params": {"tools": ["ctx_note", "ctx_memory"]},
                            "system_text": {"params": {}}});
    let missing = refusal(request.clone());
    assert_eq!(missing.code, "invalid_request");
    assert_eq!(missing.detail, Some(json!({"field": "system_text"})));
    assert_eq!(
        missing.message,
        "no shipped text describes a session without ctx_search"
    );
    request["params"]["direct"] = request["params"]["tools"].clone();
    request["params"]["tools"] = json!(["ctx_note", "ctx_memory", "ctx_search"]);
    let hidden = refusal(request);
    assert_eq!(hidden.code, missing.code);
    assert_eq!(hidden.detail, missing.detail);
    assert_eq!(
        hidden.message,
        "no shipped text describes a session where ctx_search is not listed for the model directly"
    );
}

#[test]
fn subagent_guidance_requires_keep_direct_only_when_it_teaches_reduce() {
    for preset in ["worker", "reader"] {
        let mut request = json!({
            "preset": preset,
            "params": {"compacting": true, "tools": ["ctx_reduce"]},
            "system_text": {"preset": preset, "params": {}},
        });
        let missing = refusal(request.clone());
        assert_eq!(missing.detail, Some(json!({"field": "system_text"})));
        assert_eq!(
            missing.message,
            "no shipped text describes a session without ctx_keep"
        );
        request["params"]["tools"] = json!(["ctx_reduce", "ctx_keep"]);
        request["params"]["direct"] = json!(["ctx_reduce"]);
        let hidden = refusal(request.clone());
        assert_eq!(hidden.detail, missing.detail);
        assert_eq!(hidden.code, "invalid_request");
        assert_eq!(hidden.message, "no shipped text describes a session where ctx_keep is not listed for the model directly");
        request["params"]["direct"] = json!(["ctx_reduce", "ctx_keep"]);
        assert!(answer(&request)["system_text"]["text"]
            .as_str()
            .unwrap()
            .contains("ctx_keep"));
        request["params"]["direct"] = json!([]);
        let empty = answer(&request);
        assert_eq!(empty["system_text"]["text"], "");
        assert_eq!(empty["system_text"]["tool_names"], json!([]));
    }
}

#[test]
fn guidance_teaching_table_matches_every_rendered_variant_and_flag_set() {
    for variant in [
        ShippedGuidance::HeadReduce,
        ShippedGuidance::HeadNoReduce,
        ShippedGuidance::ToolsOnly,
        ShippedGuidance::Worker,
    ] {
        for surface in ["full", "light"] {
            let template = variant.template(surface);
            for bits in 0..16 {
                let flags = TextFlags {
                    memory: bits & 1 != 0,
                    dreamer: bits & 2 != 0,
                    caveman: bits & 4 != 0,
                    language: bits & 8 != 0,
                };
                let values =
                    BTreeMap::from([("language_directive", "Write in Turkish.".to_owned())]);
                let rendered = render_text(&template, &flags, &values).unwrap();
                // This head variant describes automatic context management,
                // not a call to the unavailable tool it mentions.
                let text = if template == "head/no_reduce/light" {
                    rendered.replace("When ctx_reduce is unavailable,", "")
                } else {
                    rendered
                };
                let named: BTreeSet<_> = definition()
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .filter(|name| text.contains(name))
                    .collect();
                let taught: BTreeSet<_> = variant.teaches(&flags).collect();
                assert_eq!(named, taught, "{template}, flags={bits:04b}");
            }
        }
    }
}

#[test]
fn lab_catalog_selects_frozen_entries_and_keeps_task_text() {
    let tools = [
        json!({"name": "z", "extension": true}),
        json!({"name": "a"}),
    ];
    let arguments = json!({"preset": "dreamer",
        "params": {"tools": ["a", "z"], "direct": ["z"]},
        "system_text": {"preset": "dreamer", "params": {"text": "Task text may name a."}},
    });
    let bytes = lab_answer_bytes(&arguments, &tools).unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["tools"], json!([tools[0]]));
    assert_eq!(answer["system_text"]["tool_names"], json!(["z"]));
    assert_eq!(answer["system_text"]["text"], "Task text may name a.");
}
