use super::{
    catalog_answer, catalog_answer_bytes, catalog_answer_for_management, definition,
    lab_answer_bytes, render_text, tests::example_catalog_config, CatalogConfig, CatalogError,
    ShippedGuidance, TextFlags,
};
use cortexkit_role_compaction::wire::Refusal;
use cortexkit_role_tool_provider::catalog::{check_capability_guides, CatalogAnswer};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn answer(arguments: &Value) -> Value {
    let answer = catalog_answer(arguments, &example_catalog_config()).unwrap();
    let decoded: CatalogAnswer = serde_json::from_value(answer.clone()).unwrap();
    check_capability_guides(&decoded).unwrap();
    answer
}

fn refusal(arguments: Value) -> Refusal {
    catalog_answer(&arguments, &example_catalog_config())
        .unwrap_err()
        .into_refusal()
}

#[test]
fn session_catalog_guidance_matches_the_model_facing_tools() {
    let mut request = json!({
        "preset": "session", "params": {"compacting": true},
        "system_text": {"preset": "session", "params": {}}
    });
    let full = answer(&request);
    assert_eq!(
        full["system_text"]["tool_names"],
        json!(["ctx_expand", "ctx_keep", "ctx_reduce"])
    );
    for (tools, direct, names, omitted) in [
        (
            json!(["ctx_keep"]),
            None,
            json!(["ctx_keep"]),
            &["ctx_expand", "ctx_reduce"][..],
        ),
        (
            json!(["ctx_keep", "ctx_expand", "ctx_reduce"]),
            Some(json!(["ctx_keep"])),
            json!(["ctx_keep"]),
            &["ctx_expand", "ctx_reduce"][..],
        ),
        (
            json!(["ctx_keep", "ctx_reduce"]),
            None,
            json!(["ctx_keep", "ctx_reduce"]),
            &["ctx_expand"][..],
        ),
        (
            json!(["ctx_expand"]),
            None,
            json!(["ctx_expand"]),
            &["ctx_keep", "ctx_reduce", "ctx_search"][..],
        ),
    ] {
        request["params"]["tools"] = tools;
        if let Some(direct) = direct {
            request["params"]["direct"] = direct;
        } else {
            request["params"].as_object_mut().unwrap().remove("direct");
        }
        let selected = answer(&request);
        assert_eq!(selected["system_text"]["tool_names"], names);
        let text = selected["system_text"]["text"].as_str().unwrap();
        for name in names.as_array().unwrap() {
            assert!(text.contains(name.as_str().unwrap()), "{text}");
        }
        for name in omitted {
            assert!(!selected.to_string().contains(name), "{selected}");
        }
        assert_ne!(
            selected["system_text"]["preflight_digest"],
            full["system_text"]["preflight_digest"]
        );
    }
    request["params"] = json!({"compacting": false});
    let off = answer(&request);
    assert_eq!(off["tools"], json!([]));
    assert_eq!(off["system_text"]["text"], "");
}

#[test]
fn capability_guides_follow_tools_without_a_selector() {
    for request in [json!({}), json!({"params": {"compacting": true}})] {
        let answer = answer(&request);
        let returned: BTreeSet<_> = answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|tool| tool["capabilities"].as_array().unwrap())
            .map(|tag| tag.as_str().unwrap())
            .collect();
        let guides: BTreeSet<_> = answer["capability_guides"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(guides, returned);
    }
}

#[test]
fn session_keep_subset_returns_only_keep_capability_guide() {
    let selected = answer(&json!({
        "preset": "session",
        "params": {"compacting": true, "tools": ["ctx_keep"]},
        "system_text": {"preset": "session", "params": {}}
    }));
    assert_eq!(selected["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        selected["capability_guides"],
        json!({
            "magic-context:context.keep/v1": {
                "title": "Choose what to keep",
                "summary": "Lets a chat that has run out of room name what it still needs, so the rest can leave.",
            }
        })
    );
}

#[test]
fn capability_guides_cover_only_returned_tags() {
    let mut request = json!({"params": {
        "compacting": true, "tools": ["ctx_note", "ctx_memory"], "direct": ["ctx_note"],
    }});
    let selected = answer(&request);
    let guides = selected["capability_guides"].as_object().unwrap();
    assert_eq!(
        guides.keys().collect::<Vec<_>>(),
        ["magic-context:notes/v1"]
    );

    request["params"]["direct"] = json!([]);
    let empty = answer(&request);
    assert_eq!(empty["tools"], json!([]));
    assert!(empty.get("capability_guides").is_none());
}

#[test]
fn capability_guide_titles_and_summaries_are_exact() {
    let head = answer(&json!({"params": {"compacting": true, "tools": [
        "ctx_reduce", "ctx_expand", "ctx_search", "ctx_memory", "ctx_note",
    ]}}));
    let worker = answer(&json!({"preset": "worker", "params": {
        "compacting": true, "tools": ["ctx_keep"],
    }}));
    let mut guides = head["capability_guides"].as_object().unwrap().clone();
    guides.extend(worker["capability_guides"].as_object().unwrap().clone());
    for guide in guides.values() {
        assert_eq!(guide.as_object().unwrap().len(), 2);
        assert!(guide.get("guide").is_none());
    }
    assert_eq!(
        Value::Object(guides),
        json!({
            "magic-context:context.reduce/v1": {
                "title": "Free up context",
                "summary": "Marks earlier items the agent no longer needs, so they leave its context at the next rebuild.",
            },
            "magic-context:context.keep/v1": {
                "title": "Choose what to keep",
                "summary": "Lets a chat that has run out of room name what it still needs, so the rest can leave.",
            },
            "magic-context:history.expand/v1": {
                "title": "Read earlier parts of the chat",
                "summary": "Reads back the full original of an earlier message or a dropped item.",
            },
            "magic-context:archive.search/v1": {
                "title": "Search the archive",
                "summary": "Finds earlier conversation, memories, notes and commits by meaning and by words.",
            },
            "magic-context:memory.write/v1": {
                "title": "Project memory",
                "summary": "Saves, updates and retires lasting facts about the project.",
            },
            "magic-context:notes/v1": {
                "title": "Session notes",
                "summary": "Keeps the work the agent means to come back to, with what it found.",
            },
        })
    );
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
    for field in ["presets", "user_commands"] {
        assert!(legacy.get(field).is_some(), "{field}");
        assert_eq!(direct[field], legacy[field], "{field}");
    }
    assert!(legacy.get("capabilities").is_none());
    assert_eq!(direct.get("capabilities"), legacy.get("capabilities"));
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

/// A saved plan can name a tool that is gone. `tools_missing` costs it that
/// tool instead of the whole answer.
#[test]
fn unserved_names_are_left_out_only_when_the_request_asks_for_it() {
    let session = |params: Value| {
        json!({
            "preset": "session", "params": params,
            "system_text": {"preset": "session", "params": {"compacting": true}},
        })
    };
    let plain = answer(&session(
        json!({"compacting": true, "tools": ["ctx_keep", "ctx_reduce"]}),
    ));
    assert!(plain.get("omitted").is_none());

    let mut stale = session(json!({
        "compacting": true, "tools_missing": "omit",
        "tools": ["ctx_search", "ctx_reduce", "gone", "ctx_keep"],
    }));
    let mut left_out = answer(&stale);
    assert_eq!(
        left_out.as_object_mut().unwrap().remove("omitted"),
        Some(json!(["ctx_search", "gone"]))
    );
    // Everything else is the answer to the same request without those names.
    for member in ["tools", "catalog_digest", "generation", "capability_guides"] {
        assert_eq!(left_out[member], plain[member], "{member}");
    }
    for member in ["text", "tool_names", "item_digest"] {
        assert_eq!(
            left_out["system_text"][member], plain["system_text"][member],
            "{member}"
        );
    }

    stale["digest_only"] = json!(true);
    let digest = answer(&stale);
    assert_eq!(digest["catalog_digest"], plain["catalog_digest"]);
    assert_eq!(digest["omitted"], json!(["ctx_search", "gone"]));
    assert!(digest.get("tools").is_none());

    let all_served = answer(&session(
        json!({"compacting": true, "tools_missing": "omit", "tools": ["ctx_keep"]}),
    ));
    assert_eq!(all_served["omitted"], json!([]));
    assert_eq!(all_served["system_text"]["tool_names"], json!(["ctx_keep"]));
    let none_served = answer(&json!({
        "preset": "session",
        "params": {"compacting": true, "tools_missing": "omit", "tools": ["gone"]},
    }));
    assert_eq!(none_served["tools"], json!([]));
    assert_eq!(none_served["omitted"], json!(["gone"]));

    for (params, field) in [
        (json!({"tools": ["gone"]}), "params.tools[0]"),
        (
            json!({"tools": ["ctx_keep"], "tools_missing": "refuse"}),
            "params.tools_missing",
        ),
        (json!({"tools_missing": "omit"}), "params.tools_missing"),
        (
            json!({"tools": ["gone", ""], "tools_missing": "omit"}),
            "params.tools[1]",
        ),
    ] {
        let error = refusal(json!({"preset": "session", "params": params}));
        assert_eq!(error.code, "invalid_request");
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
fn selecting_every_available_tool_preserves_catalog_bytes() {
    for preset in ["head", "worker", "reader", "dreamer"] {
        for compacting in [false, true] {
            for (surface, tool_descs) in [("light", "concise"), ("full", "full")] {
                for guidance_override in [None, Some("Custom head guidance.")] {
                    let mut config = example_catalog_config();
                    config.guidance_override = guidance_override.map(str::to_owned);
                    for excluded in std::iter::once(None)
                        .chain(definition().tools.iter().map(|tool| Some(&tool.name)))
                    {
                        let mut request = json!({"preset": preset,
                            "params": {"compacting": compacting, "tool_descs": tool_descs}});
                        if let Some(excluded) = excluded {
                            request["params"]["exclude"] = json!([excluded]);
                        }
                        // Discover the starting tools even if asking for text is refused.
                        let starting = catalog_answer(&request, &config).unwrap();
                        let names: Vec<_> = starting["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .rev()
                            .map(|tool| &tool["name"])
                            .collect();
                        let text_params = if preset == "dreamer" {
                            json!({"text": "Task guidance."})
                        } else {
                            json!({"surface": surface})
                        };
                        request["system_text"] = json!({"preset": preset, "params": text_params});
                        let legacy = catalog_bytes_or_refusal(&request, &config);
                        request["params"]["tools"] = json!(names);
                        for direct in [false, true] {
                            if direct {
                                request["params"]["direct"] = json!(names);
                            }
                            if names.is_empty() {
                                // An empty starting set has no legal all-tools selector.
                                let err = catalog_answer(&request, &config)
                                    .unwrap_err()
                                    .into_refusal();
                                assert_eq!(err.code, "invalid_request", "{request}");
                                assert_eq!(
                                    err.detail,
                                    Some(json!({"field": "params.tools"})),
                                    "{request}"
                                );
                            } else {
                                let selected = catalog_bytes_or_refusal(&request, &config);
                                assert!(selected == legacy,
                                    "catalog bytes differ: {request}, override={guidance_override:?}");
                            }
                        }
                    }
                }
            }
        }
    }
}

fn catalog_bytes_or_refusal(request: &Value, config: &CatalogConfig) -> Result<Vec<u8>, Vec<u8>> {
    catalog_answer_bytes(request, config)
        .map_err(|error| serde_json::to_vec(&error.into_refusal()).unwrap())
}

#[test]
fn existing_guidance_admission_precedes_selector_specific_checks() {
    let mut request = json!({"preset": "worker",
        "params": {"compacting": true, "exclude": ["ctx_keep"],
                   "tools": ["ctx_expand", "ctx_reduce", "ctx_search"]},
        "system_text": {"preset": "worker", "params": {}},
    });
    let served = answer(&request);
    assert_eq!(
        served["system_text"]["tool_names"],
        request["params"]["tools"]
    );
    assert!(served["system_text"]["text"]
        .as_str()
        .unwrap()
        .contains("ctx_keep"));

    request["params"]["exclude"] = json!(["ctx_expand"]);
    request["params"]["tools"] = json!(["ctx_reduce", "ctx_search", "ctx_keep"]);
    assert_missing_expand(refusal(request.clone()));
    request["params"]["direct"] = json!(["ctx_reduce", "ctx_keep"]);
    assert_missing_expand(refusal(request));

    let mut config = example_catalog_config();
    config.guidance_override = Some("Custom head guidance.".to_owned());
    request = json!({"preset": "head",
        "params": {"compacting": true, "exclude": ["ctx_expand"],
                   "tools": ["ctx_reduce", "ctx_note", "ctx_memory", "ctx_search"]},
        "system_text": {"preset": "head", "params": {}},
    });
    assert_missing_expand(
        catalog_answer(&request, &config)
            .unwrap_err()
            .into_refusal(),
    );
}

fn assert_missing_expand(error: Refusal) {
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.detail, Some(json!({"field": "system_text"})));
    assert_eq!(
        error.message,
        "no shipped text describes a session without ctx_expand"
    );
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
fn host_mode_overrides_the_plan_compacting_flag_for_tools_and_text() {
    use crate::management::Management;
    let config = example_catalog_config();
    let request = json!({
        "preset": "head",
        "params": {"compacting": true},
        "system_text": {"preset": "head", "params": {"compacting": true}}
    });
    let selected = |mode| {
        serde_json::from_slice::<Value>(
            &catalog_answer_for_management(&request, &config, mode).unwrap(),
        )
        .unwrap()
    };
    let head = selected(Management::HeadOnly);
    let tools = head["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "ctx_search"));
    for tool in ["ctx_reduce", "ctx_expand"] {
        assert!(tools.iter().all(|entry| entry["name"] != tool));
        assert!(!head["system_text"]["text"].as_str().unwrap().contains(tool));
    }
    let nothing = selected(Management::Nothing);
    assert_eq!(nothing["tools"], json!([]));
    assert_eq!(nothing["system_text"]["text"], "");
    assert_eq!(Management::HeadOnly.negotiate(None), Management::Managed);
    assert_eq!(
        Management::Nothing.negotiate(Some(false)),
        Management::Managed
    );
}

#[test]
fn lab_catalog_refuses_selectors_before_reading_frozen_entries() {
    for (params, key) in [
        (json!({"tools": ["z"]}), "tools"),
        (json!({"direct": []}), "direct"),
        (json!({"tools": ["z"], "direct": ["z"]}), "direct"),
    ] {
        let arguments = json!({"preset": "dreamer", "params": params,
            "system_text": {"preset": "dreamer", "params": {"text": "Task guidance."}},
        });
        let error = lab_answer_bytes(&arguments, &[json!({"missing_name": true})])
            .unwrap_err()
            .into_refusal();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(
            error.detail,
            Some(json!({"field": format!("params.{key}")}))
        );
        assert_eq!(error.message, format!("unknown param {key:?}; Magic Context accepts [\"scope\", \"tool_descs\", \"exclude\", \"behavior\", \"model\", \"compacting\"]"));
    }
}

#[test]
fn lab_catalog_keeps_frozen_entries_and_task_text() {
    let tools = [
        json!({"name": "z", "extension": true}),
        json!({"name": "a"}),
    ];
    let arguments = json!({"preset": "dreamer",
        "system_text": {"preset": "dreamer", "params": {"text": "Task text may name a."}},
    });
    let bytes = lab_answer_bytes(&arguments, &tools).unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["tools"], json!(tools));
    assert_eq!(answer["system_text"]["tool_names"], json!(["a", "z"]));
    assert_eq!(answer["system_text"]["text"], "Task text may name a.");
}

#[test]
fn selector_refusal_without_field_names_the_parameter() {
    for field in ["params.tools", "params.direct"] {
        let body = subc_protocol::ErrorBody::new("invalid_request", "bad selector");
        let error = CatalogError::invalid_selector(body, field).into_refusal();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(error.detail, Some(json!({"field": field})));
        assert_eq!(error.message, "bad selector");
    }
}
