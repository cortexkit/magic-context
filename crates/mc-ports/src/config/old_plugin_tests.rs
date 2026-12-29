use super::*;

#[test]
fn choices_and_nightly_match_the_handover_examples() {
    macro_rules! fixture {
        ($name:literal) => {
            (
                $name,
                include_str!(concat!(
                    "../../testdata/old-model-choices-v1/",
                    $name,
                    ".json"
                )),
            )
        };
    }
    for (name, fixture) in [
        fixture!("both-apps"),
        fixture!("chat-model-first"),
        fixture!("left-behind"),
        fixture!("nothing-set"),
        fixture!("project-file-names-a-nightly-model"),
        fixture!("project-uses-a-named-profile"),
        fixture!("mixed-sources-and-empty-overrides"),
    ] {
        let fixture: Value = serde_json::from_str(fixture).unwrap();
        let old = &fixture["old_settings"];
        let projects = old["projects"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(folder, settings)| Project {
                folder,
                project_id: Some("pj-0000000000000001"),
                settings,
            })
            .collect::<Vec<_>>();
        let actual = serde_json::to_value(report(&old["user"], &projects)).unwrap();
        assert_eq!(actual["choices"], fixture["choices"], "{name}");
        assert_eq!(actual["nightly"], fixture["nightly"], "{name}");
    }
}

#[test]
fn task_orders_resolve_effective_fallbacks_and_inherit_effort_from_the_default_entry() {
    let user = json!({"dreamer": {
        "opencode": {"model":{"model":"p/default","variant":"low"},"fallback_models":["p/fallback"],
            "tasks":{"verify":{"model":"p/verify","fallback_models":["p/own","p/own",{"model":"p/own","variant":"high"}]},
                "retrospective":{"model":"p/old"},"reflect-events":{"model":"p/new"}}},
        "pi":{"model":{"model":"p/default","thinking_level":"max"},"fallback_models":["p/fallback"],
            "tasks":{"verify":{"model":"p/verify","fallback_models":[]},"curate":{"thinking_level":"off"}}}
    }});
    let result = serde_json::to_value(report(&user, &[])).unwrap();
    let check = |app: usize, consumer: &str, expected: Value| {
        let choices = result["choices"]["apps"][app]["choices"]
            .as_array()
            .unwrap();
        let entry = choices.iter().find(|c| c["consumer"] == consumer).unwrap();
        assert_eq!(entry["order"], expected);
    };
    check(
        0,
        "magic-context.dream.keeper",
        json!([
            {"model":"p/verify","effort":"low"}, {"model":"p/own"}, {"model":"p/own","effort":"high"}
        ]),
    );
    check(
        0,
        "magic-context.dream.reflect-events",
        json!([
            {"model":"p/new","effort":"low"}, {"model":"p/fallback"}
        ]),
    );
    check(
        1,
        "magic-context.dream.keeper",
        json!([{"model":"p/verify","effort":"max"}]),
    );
    // The effort written inside a selected primary entry takes precedence.
    check(
        1,
        "magic-context.dream.curate",
        json!([
            {"model":"p/default","effort":"max"}, {"model":"p/fallback"}
        ]),
    );
}

#[test]
fn schema_defaults_do_not_count_as_authored_settings() {
    let result = serde_json::to_value(report(
        &json!({"execute_threshold_percentage":65,"dreamer":{}}),
        &[],
    ))
    .unwrap();
    assert_eq!(result["lost"], json!(["local_embedding"]));
    assert_eq!(result["keys"], json!([]));
    assert!(result.get("plugin").is_none());
    assert!(result["nightly"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["on"] == true));
    // An explicitly authored value that happens to equal a default is still set.
    let result = serde_json::to_value(report(
        &json!({"cache_ttl":"5m","smart_notes":{"enabled":true}}),
        &[],
    ))
    .unwrap();
    assert_eq!(
        result["lost"],
        json!(["smart_note_conditions", "local_embedding", "model_limits"])
    );
}

#[test]
fn search_by_meaning_is_lost_unless_another_provider_was_named() {
    let lost = |embedding: Value| {
        let user = json!({"embedding": embedding});
        serde_json::to_value(report(&user, &[]).lost).unwrap() == json!(["local_embedding"])
    };
    assert!(lost(Value::Null) && lost(json!({"provider":"local"})));
    // An endpoint without a provider still ran on the plugin's own model.
    assert!(lost(json!({"endpoint":"https://example.com/v1"})));
    assert!(lost(
        json!({"provider":"synapse","fallback_provider":"local"})
    ));
    assert!(!lost(json!({"provider":"openai-compatible"})));
    assert!(!lost(json!({"provider":"off"})));
    assert!(!lost(
        json!({"provider":"openai-compatible","local_dtype":"q8"})
    ));
}

#[test]
fn nightly_switches_follow_the_plugin_task_schema() {
    let mut tasks = serde_json::Map::new();
    for &task in TASKS {
        tasks.insert(task.into(), json!({"schedule":""}));
    }
    let user = |tasks: Value, disable| json!({"dreamer":{"tasks":tasks, "disable":disable}});
    let on = |value: &Value| report(value, &[]).nightly.iter().all(|app| app.on);
    assert!(!on(&user(json!(tasks), false)));
    tasks.remove("verify-broad");
    assert!(
        !on(&user(json!(tasks), false)),
        "verify-broad follows verify"
    );
    tasks.remove("promote-primers");
    assert!(
        on(&user(json!(tasks), false)),
        "omitting a task restores its default schedule"
    );
    assert!(!on(&user(json!(tasks), true)));
    assert!(!on(&json!({})));
}

#[test]
fn keys_tokens_and_unrelated_values_never_appear_in_report_or_debug() {
    let user = json!({
        "historian": {"prompt":"private-historian-prompt", "opencode": {"model":"literal-embedding-key"}},
        "dreamer": {"pi":{"model":"p/m","fallback_models":["p/literal-rerank-key","{env:PRIVATE_TOKEN}"],
            "thinking_level":"literal-rerank-key"}},
        "embedding":{"api_key":"literal-embedding-key","endpoint":"https://private.example"},
        "rerank":{"api_key":"literal-rerank-key","token_budget":123456789},
        "system_prompt_injection":{"skip_signatures":["literal-rerank-key"]}
    });
    let report = report(&user, &[]);
    assert_eq!(
        serde_json::to_value(&report.keys).unwrap(),
        json!(["embedding", "rerank"])
    );
    for output in [
        serde_json::to_string(&report).unwrap(),
        format!("{report:?}"),
    ] {
        for forbidden in [
            "literal-embedding-key",
            "literal-rerank-key",
            "private-historian-prompt",
            "private.example",
            "123456789",
            "PRIVATE_TOKEN",
        ] {
            assert!(
                !output.contains(forbidden),
                "{forbidden} was copied into the report"
            );
        }
    }
}

#[test]
fn projects_cannot_choose_summary_models_extensions_or_report_an_unresolved_id() {
    let user = json!({
        "historian":{"opencode":{"model":"p/trusted"},"disable":true},
        "compaction":{"enabled":false}, "todowrite":{"enabled":true,"overlay":false},
        "system_prompt_injection":{"enabled":true,"skip_signatures":["<!-- my marker -->"]},
        "pi":{"subagent_extensions":["my-extension"]}
    });
    let project = json!({
        "historian":{"opencode":{"model":"p/foreign-summary"}},
        "system_prompt_injection":{"enabled":false,"skip_signatures":[]},
        "pi":{"subagent_extensions":["foreign-extension"]}
    });
    let result = serde_json::to_value(report(
        &user,
        &[
            Project {
                folder: "/future",
                project_id: None,
                settings: &project,
            },
            Project {
                folder: "/project",
                project_id: Some("pj-0000000000000002"),
                settings: &project,
            },
        ],
    ))
    .unwrap();
    assert_eq!(result["manages"], "head");
    assert_eq!(result["summaries"], false);
    assert_eq!(result["lost"], json!(["local_embedding", "pi_todo_tool"]));
    assert_eq!(result["choices"]["projects"], json!([]));
    assert_eq!(
        result["choices"]["left"],
        json!([{"setting":"project","reason":"no_counterpart"}])
    );
    assert_eq!(
        result["plugin"],
        json!({
            "guidance":true, "skip_signatures":["<!-- my marker -->"],
            "pi_subagent_extensions":["my-extension"], "projects":[{
                "project_id":"pj-0000000000000002", "set_by":"project_file", "guidance":false,"skip_signatures":[]
            }]
        })
    );
    let result = serde_json::to_value(report(
        &json!({"enabled":false,"todowrite":{"overlay":true}}),
        &[],
    ))
    .unwrap();
    assert_eq!(result["manages"], "nothing");
    assert_eq!(result["lost"], json!([]));
}

#[test]
fn project_can_clear_an_app_task_without_inheriting_or_claiming_a_personal_choice() {
    let user = json!({"dreamer":{"opencode":{"tasks":{
        "verify":{"fallback_models":["p/verify"]},
        "verify-broad":{"model":"p/broad"}, "map-memories":{"model":"p/map"}
    }}}});
    let project = json!({"dreamer":{"opencode":{"tasks":{"keeper":{"fallback_models":[]}}}}});
    let result = serde_json::to_value(report(
        &user,
        &[Project {
            folder: "/project",
            project_id: Some("pj-0000000000000001"),
            settings: &project,
        }],
    ))
    .unwrap();
    assert_eq!(
        result["choices"]["apps"][0]["choices"],
        json!([
            {"consumer":"magic-context.dream.keeper", "order":[{"model":"p/verify"}]}
        ])
    );
    assert_eq!(result["choices"]["projects"][0]["set_by"], "project_file");
    assert_eq!(
        result["choices"]["projects"][0]["choices"],
        json!([
            {"consumer":"magic-context.dream.keeper", "order":[]}
        ])
    );
    assert_eq!(
        result["choices"]["left"],
        json!([
            {"setting":"dreamer.opencode.tasks.map-memories","reason":"no_counterpart"},
            {"setting":"dreamer.opencode.tasks.verify-broad","reason":"no_counterpart"}
        ])
    );
}

#[test]
fn pi_does_not_export_fallbacks_for_a_historian_it_never_started() {
    let user = json!({"historian":{"pi":{"fallback_models":["p/unused"]}}});
    let choices = serde_json::to_value(report(&user, &[]).choices).unwrap();
    assert_eq!(choices["apps"][1]["choices"], json!([]));
    assert_eq!(
        choices["left"],
        json!([
            {"setting":"historian.pi.fallback_models","reason":"no_counterpart"}
        ])
    );
}

#[test]
fn folders_with_one_project_id_agree_per_consumer_and_plugin_setting() {
    let user = json!({
        "historian":{"opencode":{"model":"p/default-summary"}},
        "profiles":{"local":{"dreamer":{"opencode":{"model":"p/nightly"}},
            "historian":{"opencode":{"model":"p/summary"}}}},
        "dreamer":{"opencode":{"fallback_models":["p/fallback"]}}
    });
    let checkout_a = json!({
        "profile":"local",
        "dreamer":{"opencode":{"tasks":{
            "verify":{"model":"p/keeper"},"curate":{"model":"p/shared","fallback_models":[]}
        }}},
        "system_prompt_injection":{"enabled":true,"skip_signatures":[]}
    });
    let checkout_b = json!({
        "dreamer":{"opencode":{"model":"p/nightly","tasks":{
            "verify":{"fallback_models":[],"model":" "},"curate":{"model":"p/shared","fallback_models":[]}
        }}},
        "system_prompt_injection":{"enabled":false}
    });
    let id = "pj-0000000000000001";
    let mut projects = [
        Project {
            folder: "/a",
            project_id: Some(id),
            settings: &checkout_a,
        },
        Project {
            folder: "/b",
            project_id: Some(id),
            settings: &checkout_b,
        },
    ];
    let first = serde_json::to_value(report(&user, &projects)).unwrap();
    projects.swap(0, 1);
    let second = serde_json::to_value(report(&user, &projects)).unwrap();
    assert_eq!(first, second);
    assert_eq!(
        first["choices"]["projects"],
        json!([
            {"project_id":id,"app":"opencode2","set_by":"person","choices":[
                {"consumer":"magic-context.summary","order":[{"model":"p/summary"}]}
            ]},
            {"project_id":id,"app":"opencode2","set_by":"project_file","choices":[
                {"consumer":"magic-context.dream.curate","order":[{"model":"p/shared"}]}
            ]}
        ])
    );
    assert_eq!(
        first["choices"]["left"],
        json!([
            {"setting":"dreamer.opencode","reason":"folders_disagree","project_id":id},
            {"setting":"dreamer.opencode.tasks.keeper","reason":"folders_disagree","project_id":id},
            {"setting":"system_prompt_injection.enabled","reason":"folders_disagree","project_id":id}
        ])
    );
    assert_eq!(
        first["plugin"],
        json!({"projects":[{
            "project_id":id,"set_by":"project_file","skip_signatures":[]
        }]})
    );
}
