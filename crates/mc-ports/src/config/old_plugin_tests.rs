use super::*;

#[test]
fn choices_and_nightly_match_the_handover_examples() {
    let mut modes = std::collections::BTreeSet::new();
    for (name, fixture) in recorded_reports("old-plugin-report-v2") {
        let actual = report_fixture(&fixture["old_settings"]);
        assert_eq!(actual["choices"], fixture["choices"], "{name}");
        assert_eq!(actual["nightly"], fixture["nightly"], "{name}");
        assert_eq!(actual["settings"], fixture["settings"], "{name}");
        assert_eq!(actual.get("left"), fixture.get("left"), "{name}");
        assert_eq!(actual["manages"], fixture["manages"], "{name}");
        let mode = actual["manages"].as_str().unwrap();
        assert_eq!(
            actual["settings"]
                .pointer("/own_chats/manage")
                .and_then(Value::as_str),
            match mode {
                "head" => Some("memories"),
                "nothing" => Some("nothing"),
                "context" => None,
                _ => panic!("{name}: {mode}"),
            },
            "{name}"
        );
        modes.insert(mode.to_owned());
    }
    assert_eq!(
        modes.into_iter().collect::<Vec<_>>(),
        ["context", "head", "nothing"]
    );
}

#[test]
fn published_v1_reports_are_readable_without_the_new_setting() {
    let reports = recorded_reports("old-plugin-report-v1");
    assert_eq!(reports.len(), 8);
    for (name, fixture) in reports {
        assert!(fixture["choices"]["apps"].is_array(), "{name}");
        assert!(fixture["nightly"].is_array(), "{name}");
        assert!(fixture["settings"].is_object(), "{name}");
        assert_eq!(fixture["manages"], "context", "{name}");
        assert!(fixture["settings"].get("own_chats").is_none(), "{name}");
    }
}

#[test]
fn the_setup_document_follows_the_stricter_app_choice() {
    let off = json!({"enabled": false});
    let memories = json!({"compaction": {"enabled": false}});
    let all = json!({"own_chats": {"manage": "all"}, "enabled": false});
    let authored = report(&all, &[]);
    assert_eq!(authored.manages, Manages::Context);
    assert_eq!(authored.settings["own_chats"]["manage"], "all");
    for (a, b, manages, choice) in [
        (&memories, &off, Manages::Nothing, "nothing"),
        (&all, &memories, Manages::Head, "memories"),
    ] {
        for (oc, pi) in [(a, b), (b, a)] {
            let result =
                report_for_app_files(&[(App::Opencode2, Some(oc)), (App::Pi, Some(pi))], &[]);
            assert_eq!(result.manages, manages);
            assert_eq!(result.settings["own_chats"]["manage"], choice);
            assert!(!result
                .left
                .iter()
                .any(|entry| entry.setting == "own_chats.manage"));
        }
    }
}

#[test]
fn one_app_keeps_shared_project_prompts_but_omits_other_app_choices() {
    let user = json!({
        "historian": {"opencode":{"model":"p/oc-summary"},"pi":{"model":"p/pi-summary"}},
        "pi": {"subagent_extensions":["my-extension"]},
        "todowrite": {"enabled":true}
    });
    let project = json!({
        "dreamer": {"opencode":{"model":"p/oc-dream"},"pi":{"model":"p/pi-dream"}},
        "system_prompt_injection": {"enabled":false}
    });
    let result = serde_json::to_value(report_for_apps(
        &user,
        &[Project {
            folder: "/synthetic/folder",
            project_id: Some("pj-0000000000000001"),
            settings: &project,
        }],
        &[App::Opencode2],
    ))
    .unwrap();
    assert_eq!(result["choices"]["apps"].as_array().unwrap().len(), 1);
    assert_eq!(result["choices"]["apps"][0]["app"], "opencode2");
    assert_eq!(result["choices"]["projects"].as_array().unwrap().len(), 1);
    assert_eq!(result["choices"]["projects"][0]["app"], "opencode2");
    assert_eq!(result["nightly"].as_array().unwrap().len(), 1);
    assert_eq!(result["nightly"][0]["app"], "opencode2");
    assert_eq!(result["plugin"]["projects"][0]["guidance"], false);
    assert!(result["plugin"].get("pi_subagent_extensions").is_none());
    assert!(!result["lost"]
        .as_array()
        .unwrap()
        .contains(&json!("pi_todo_tool")));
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
    // Setup can carry over a user-authored endpoint in the settings document,
    // but no endpoint belongs in the model choices passed on to Routing.
    assert_eq!(
        report.settings["embedding"]["endpoint"],
        "https://private.example"
    );
    assert!(!format!("{:?}", report.choices).contains("private.example"));
    for output in [
        serde_json::to_string(&report).unwrap(),
        format!("{report:?}"),
    ] {
        for forbidden in [
            "literal-embedding-key",
            "literal-rerank-key",
            "private-historian-prompt",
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
fn every_file_gets_a_settings_document_also_an_empty_or_a_module_shaped_one() {
    let user = json!({
        "execute_threshold_percentage": {"default": 76},
        "project_docs": {"enabled": false},
        "dreamer": {"enabled": false},
        "memory": {"enabled": false}
    });
    // Beside the plugin's old store nothing in the shared file counts for the
    // module, so a missing document would mean its defaults.
    for user in [user, json!({})] {
        let result = serde_json::to_value(report(&user, &[])).unwrap();
        assert_eq!(result["settings"], user);
        assert!(result.get("left").is_none());
    }
}

#[test]
fn the_document_says_that_nightly_work_was_on_and_is_silent_when_it_was_not() {
    let enabled = |user: Value| {
        report(&user, &[]).settings["dreamer"]
            .get("enabled")
            .cloned()
    };
    // The plugin's file without a `dreamer` member ran no nightly work.
    assert_eq!(enabled(json!({"language": "Deutsch"})), None);
    assert_eq!(enabled(json!({"dreamer": {}})), Some(json!(true)));
    assert_eq!(
        enabled(json!({"dreamer": {"opencode": {"model": "example/model"}}})),
        Some(json!(true))
    );
    assert_eq!(
        enabled(json!({"dreamer": {"disable": true}})),
        Some(json!(false))
    );
    assert_eq!(enabled(json!({"enabled": false, "dreamer": {}})), None);
}

#[test]
fn settings_document_keeps_explicit_offs_and_names_invalid_values_as_authored() {
    let user = json!({
        "enabled": false,
        "compaction":{"enabled": false},
        "historian":{"disable":true,"opencode":{"model":"example/summary"}},
        "dreamer":{"disable":true,"maxTokens":9007199254740992_u64,"inject_docs":false,"tasks": {
            "retrospective":{"schedule":""}, "promote-primers":{"schedule":""},
            "verify":{"schedule":""}, "verify-broad":{"schedule":""}
        }},
        "memory":{"enabled":false,"auto_search":{"enabled":false}},
        "embedding":{"provider":"off","dimensions":9000},
        "rerank":{"provider":"off","endpoint":"{env:PRIVATE_ENDPOINT}"},
        "keep_subagents":false
    });
    let report = report(&user, &[]);
    assert!(matches!(report.manages, Manages::Nothing));
    assert!(!report.summaries);
    let settings = &report.settings;
    for (path, expected) in [
        ("/dreamer/enabled", json!(false)),
        ("/project_docs/enabled", json!(false)),
        ("/memory/enabled", json!(false)),
        ("/memory/auto_search/enabled", json!(false)),
        ("/embedding/provider", json!("off")),
        ("/rerank/enabled", json!(false)),
        ("/dreamer/tasks/reflect-events/schedule", json!("")),
        ("/dreamer/tasks/refresh-primers/schedule", json!("")),
        ("/dreamer/tasks/keeper/schedule", json!("")),
    ] {
        assert_eq!(settings.pointer(path), Some(&expected), "{path}");
    }
    assert!(settings.get("historian").is_none());
    assert!(settings.get("execute_threshold_percentage").is_none());
    assert!(settings["embedding"].get("dimensions").is_none());
    assert!(settings["rerank"].get("endpoint").is_none());
    assert_eq!(
        serde_json::to_value(&report.left).unwrap(),
        json!([
            {"setting":"dreamer.maxTokens","reason":"no_counterpart"},
            {"setting":"embedding.dimensions","reason":"no_counterpart"},
            {"setting":"rerank.endpoint","reason":"no_counterpart"}
        ])
    );
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("PRIVATE_ENDPOINT"));
    assert!(!serialized.contains("9007199254740992"));
}

#[test]
fn settings_do_not_forward_expansion_keys_or_credentials_in_other_values() {
    for (embedding, rerank) in [
        (
            json!("{env:PRIVATE_EMBEDDING}"),
            json!("{file:PRIVATE_RERANK}"),
        ),
        (
            json!({"env":"PRIVATE_EMBEDDING"}),
            json!({"file":"PRIVATE_RERANK"}),
        ),
        (json!("PRIVATE_EMBEDDING"), json!("PRIVATE_RERANK")),
    ] {
        let report = report(
            &json!({
                "enabled": true,
                "embedding":{"api_key":embedding,"endpoint":"https://api.example/PRIVATE_EMBEDDING"},
                "rerank":{"api_key":rerank},
            }),
            &[],
        );
        assert_eq!(
            serde_json::to_value(&report.keys).unwrap(),
            json!(["embedding", "rerank"])
        );
        let settings = &report.settings;
        for section in ["embedding", "rerank", "rerank_backend"] {
            assert!(settings[section].get("api_key").is_none());
        }
        // `keys` already asks for them. As settings without a counterpart they
        // would look lost.
        assert!(!report
            .left
            .iter()
            .any(|left| left.setting.contains("api_key")));
        for printable in [
            serde_json::to_string(&report).unwrap(),
            format!("{report:?}"),
        ] {
            assert!(!printable.contains("PRIVATE_RERANK"));
            // A literal credential duplicated into an ordinary setting must not leak there either.
            if embedding.is_string() && embedding == "PRIVATE_EMBEDDING" {
                assert!(!printable.contains("PRIVATE_EMBEDDING"));
            }
        }
    }
}

#[test]
fn a_credential_inside_a_name_never_leaves_the_file() {
    let report = report(
        &json!({
            "embedding": {"api_key": "PRIVATE_EMBEDDING"},
            "execute_threshold_percentage": {
                "default": 70,
                "example/model": 75,
                "example/PRIVATE_EMBEDDING": 80
            }
        }),
        &[],
    );
    let thresholds = &report.settings["execute_threshold_percentage"];
    assert_eq!(*thresholds, json!({"default": 70, "example/model": 75}));
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("PRIVATE_EMBEDDING"), "{serialized}");
}

#[test]
fn every_value_that_the_module_refuses_is_named() {
    for (user, name) in [
        (
            json!({"memory": {"enabled": "sometimes"}}),
            "memory.enabled",
        ),
        (json!({"language": 7}), "language"),
        // Outside the limits of the module's own schema.
        (
            json!({"embedding": {"provider": "local", "dimensions": 99_999}}),
            "embedding.dimensions",
        ),
        (json!({"rerank": {"top_n": 99}}), "rerank.top_n"),
        (json!({"clock_note": "often"}), "clock_note"),
        (
            json!({"memory": {"auto_search": {"min_prompt_chars": 9_999}}}),
            "memory.auto_search.min_prompt_chars",
        ),
        (
            json!({"execute_threshold_percentage": {"default": 65, "example/model": "high"}}),
            "execute_threshold_percentage.example/model",
        ),
    ] {
        let left: Vec<_> = report(&user, &[])
            .left
            .into_iter()
            .map(|left| left.setting)
            .collect();
        assert_eq!(left, [name], "{user}");
    }
}

#[cfg(feature = "managed-settings")]
#[path = "old_plugin_full_settings_tests.rs"]
mod full_settings;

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

fn recorded_reports(version: &str) -> Vec<(String, Value)> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(version);
    let mut files: Vec<_> = std::fs::read_dir(from)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let fixture = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            (name, fixture)
        })
        .collect()
}

fn report_fixture(old: &Value) -> Value {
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
    serde_json::to_value(report(&old["user"], &projects)).unwrap()
}

/// Write the whole report beside each example's old settings:
/// `OLD_PLUGIN_REPORT_OUT=<folder> cargo test -p mc-ports --features managed-settings --lib record_old_plugin_reports -- --ignored`.
#[test]
#[ignore = "recorder"]
fn record_old_plugin_reports() {
    let out = std::path::PathBuf::from(std::env::var_os("OLD_PLUGIN_REPORT_OUT").unwrap());
    let mut examples = recorded_reports("old-plugin-report-v1");
    examples.extend([
        (
            "own-chats-memories.json".into(),
            json!({"old_settings": {"user": {"compaction": {"enabled": false}}}}),
        ),
        (
            "own-chats-nothing.json".into(),
            json!({"old_settings": {"user": {"enabled": false, "compaction": {"enabled": false}}}}),
        ),
    ]);
    for (name, fixture) in examples {
        let mut recorded = report_fixture(&fixture["old_settings"]);
        recorded["old_settings"] = fixture["old_settings"].clone();
        let text = format!("{}\n", serde_json::to_string_pretty(&recorded).unwrap());
        std::fs::write(out.join(name), text).unwrap();
    }
}
