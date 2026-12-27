use super::*;
use crate::memory_profile::pack_fixtures::{
    build, legal, legal_parts, stacked, Built, Fake, NoReads,
};

fn policy_body() -> Value {
    json!({
        "extends": "@cortexkit/memory-base", "role": "project",
        "serves": ["@example/domain-one", "@example/domain-two"],
        "default_for": ["@example/domain-one"],
        "categories": [
            {"id": "example.pack:open", "visibility": "all-profiles", "sensitive": false},
            {"id": "example.pack:private", "visibility": "own-profile", "sensitive": false}
        ],
        "tasks": [{"id": "example.pack:review"}, {"id": "example.pack:curate", "enabled": false}],
        "retention": {"default_ttl_ms": 1000},
    })
}

macro_rules! asks_rule {
    ($name:ident, $edit:expr) => {
        #[test]
        fn $name() {
            let old = policy_body();
            let mut new = old.clone();
            ($edit)(&mut new);
            assert!(body_asks_more(&old, &new));
        }
    };
}

asks_rule!(asks_rule_new_parent, |new: &mut Value| new["extends"] =
    json!("@example/memory-parent"));
asks_rule!(asks_rule_new_role, |new: &mut Value| new["role"] =
    json!("agent"));
asks_rule!(asks_rule_new_serves, |new: &mut Value| new["serves"] =
    json!(["@example/domain-one"]));
asks_rule!(asks_rule_new_default, |new: &mut Value| new
    ["default_for"] =
    json!(["@example/domain-two"]));
asks_rule!(asks_rule_removed_category, |new: &mut Value| {
    new["categories"].as_array_mut().unwrap().remove(0);
});
asks_rule!(asks_rule_narrowed_visibility, |new: &mut Value| new
    ["categories"][0]["visibility"] =
    json!("own-profile"));
asks_rule!(asks_rule_opened_visibility, |new: &mut Value| new
    ["categories"][1]["visibility"] =
    json!("all-profiles"));
asks_rule!(asks_rule_sensitive_category, |new: &mut Value| new
    ["categories"][0]["sensitive"] =
    json!(true));
asks_rule!(asks_rule_added_private_category, |new: &mut Value| {
    new["categories"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "example.pack:another", "visibility": "own-profile"}));
});
asks_rule!(asks_rule_added_nightly_task, |new: &mut Value| {
    new["tasks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "example.pack:another"}));
});
asks_rule!(asks_rule_added_disabled_task, |new: &mut Value| {
    new["tasks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "example.pack:another", "enabled": false}));
});
asks_rule!(asks_rule_removed_nightly_task, |new: &mut Value| {
    new["tasks"].as_array_mut().unwrap().remove(0);
});
asks_rule!(asks_rule_enabled_nightly_task, |new: &mut Value| new
    ["tasks"][1]["enabled"] =
    json!(true));
asks_rule!(asks_rule_retention_change, |new: &mut Value| new
    ["retention"]["default_ttl_ms"] =
    json!(2000));
// Current pack schema has no archive member. The comparison also guards archive values
// if the loader later accepts one, without accepting it in the current schema.
asks_rule!(asks_rule_archive_change, |new: &mut Value| new["archive"] =
    json!({"after_ms": 1000}));

#[test]
fn asks_rule_ignores_new_open_categories_and_presentation_changes() {
    let old = policy_body();
    let mut new = old.clone();
    new["categories"].as_array_mut().unwrap().push(
        json!({"id": "example.pack:another", "visibility": "all-profiles", "sensitive": false}),
    );
    new["prompts"] = json!({"historian/system": {"sections": []}});
    new["main_agent"]["memory_examples"] = json!([]);
    new["render_slots"] = json!([]);
    new["prompts"]["decision-checks"] = json!({"sections": []});
    new["tasks"].as_array_mut().unwrap().reverse();
    assert!(!body_asks_more(&old, &new));
}

fn package(pack: &Built) -> Value {
    json!({"name": pack.id().name, "version": pack.id().version, "kind": KIND,
        "archive_sha256": pack.pack.archive_sha256, "manifest_sha256": pack.id().manifest_sha256,
        "root": true})
}

fn update(old: &Built, new: &Built) -> Value {
    let mut entry = package(new);
    let mut replaces = package(old);
    replaces.as_object_mut().unwrap().remove("root");
    entry["replaces"] = replaces;
    entry
}

async fn served(
    packages: Vec<Value>,
    source: Arc<dyn PackSource>,
    active: impl Future<Output = Option<Vec<Package>>>,
) -> Value {
    answer_with_active(
        &Arc::default(),
        source,
        CHECK,
        json!({"plan_id": "test", "packages": packages}),
        active,
    )
    .await
    .unwrap()
}

fn closure(packages: &[&Built]) -> Option<Vec<Package>> {
    Some(
        packages
            .iter()
            .map(|p| serde_json::from_value(package(p)).unwrap())
            .collect(),
    )
}

fn legal_update() -> (Built, Built) {
    (legal(|_| {}), legal(|env| env["version"] = json!("1.1.0")))
}

fn check_refusal(reply: &Value, name: &str, code: &str) {
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["refusals"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(reply["refusals"][0]["package"], name);
    assert!(
        reply["refusals"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{code}: ")),
        "{reply}"
    );
    assert!(reply.get("card_section").is_none());
    assert!(reply.get("package_asks").is_none());
}

#[tokio::test(start_paused = true)]
async fn asks_check_compares_every_pin_field_to_the_active_record() {
    let (old, new) = legal_update();
    for (field, different) in [
        ("name", json!("@example/another-pack")),
        ("version", json!("1.0.1")),
        ("kind", json!("plugin")),
        ("archive_sha256", json!("1".repeat(64))),
        ("manifest_sha256", json!("2".repeat(64))),
    ] {
        let mut entry = update(&old, &new);
        entry["replaces"][field] = different;
        let reply = served(
            vec![entry],
            Arc::new(NoReads),
            std::future::ready(closure(&[&old])),
        )
        .await;
        check_refusal(&reply, &new.id().name, "replaces_mismatch");
    }
    let reply = served(
        vec![update(&old, &new)],
        Arc::new(NoReads),
        std::future::ready(closure(&[])),
    )
    .await;
    check_refusal(&reply, &new.id().name, "replaces_mismatch");
}

#[tokio::test(start_paused = true)]
async fn asks_check_refuses_an_unreadable_replacement_or_active_record() {
    let (old, new) = legal_update();
    for active in [closure(&[&old]), None] {
        let reply = served(
            vec![update(&old, &new)],
            Fake::serving(&[&new]),
            std::future::ready(active),
        )
        .await;
        check_refusal(&reply, &new.id().name, "replaced_package_unavailable");
    }
    let started = Instant::now();
    let reply = served(
        vec![update(&old, &new)],
        Arc::new(NoReads),
        std::future::pending(),
    )
    .await;
    check_refusal(&reply, &new.id().name, "replaced_package_unavailable");
    assert_eq!(started.elapsed(), LOAD_BOUND);
}

#[tokio::test(start_paused = true)]
async fn asks_check_only_returns_verdicts_for_changed_packages() {
    let (old, new) = legal_update();
    let added = stacked("added", "1.0.0", "@cortexkit/memory-base", "^1.0.0");
    let other = stacked("present", "1.0.0", "@cortexkit/memory-base", "^1.0.0");
    let mut present = package(&other);
    present["status"] = json!("present");
    let reply = served(
        vec![package(&added), present, update(&old, &new)],
        Fake::serving(&[&old, &new, &other, &added]),
        std::future::ready(closure(&[&old])),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        reply["package_asks"],
        json!([
            {"package": added.id().name, "version": "1.0.0", "asks": true},
            {"package": new.id().name, "version": "1.1.0", "asks": false},
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn asks_check_uses_one_deadline_for_the_active_record_and_both_pack_loads() {
    let (old, new) = legal_update();
    let source = Fake::serving(&[&old, &new]);
    *source.delay.lock().unwrap() = Duration::from_secs(1);
    let started = Instant::now();
    let reply = served(vec![update(&old, &new)], source.clone(), async {
        tokio::time::sleep(LOAD_BOUND - Duration::from_millis(2500)).await;
        closure(&[&old])
    })
    .await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["refusals"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("could not be read on this computer"),
        "{reply}"
    );
    assert_eq!(source.reads_of("ck.json").len(), 2);
    assert_eq!(started.elapsed(), LOAD_BOUND);
}

#[tokio::test(start_paused = true)]
async fn asks_check_detects_changes_to_inherited_retention() {
    let (old, _) = legal_update();
    let new = legal(|env| {
        env["version"] = json!("1.1.0");
        env["body"]["overrides"] = json!({"retention.default_ttl_ms": 86_400_000});
    });
    let reply = served(
        vec![update(&old, &new)],
        Fake::serving(&[&old, &new]),
        std::future::ready(closure(&[&old])),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["package_asks"][0]["asks"], true, "{reply}");
}

const SAMPLES: &str = "testdata/mc-memory-pack-asks-v1";
const PACK: &str = "@example/memory-project-pack";
const REPLACES_SAMPLES: [(&str, &str, Option<&str>, &[bool]); 7] = [
    (
        "first-install",
        include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/first-install.json"),
        None,
        &[true],
    ),
    (
        "update",
        include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/update.json"),
        None,
        &[false],
    ),
    (
        "present-dependency",
        include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/present-dependency.json"),
        None,
        &[true],
    ),
    (
        "update-without-capability",
        include_str!(
            "../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/update-without-capability.json"
        ),
        None,
        &[true],
    ),
    (
        "null-update",
        include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/null-update.json"),
        None,
        &[false],
    ),
    (
        "replaces-mismatch",
        include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/replaces-mismatch.json"),
        Some("replaces_mismatch"),
        &[],
    ),
    (
        "replaced-package-unavailable",
        include_str!(
            "../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/replaced-package-unavailable.json"
        ),
        Some("replaced_package_unavailable"),
        &[],
    ),
];

fn example_pack(version: &str, added_task: bool) -> Built {
    let (mut env, mut files) = legal_parts();
    env["name"] = json!(PACK);
    env["version"] = json!(version);
    env["body"]["role"] = json!("project");
    env["body"]["serves"] = json!(["@example/domain-project"]);
    env["body"]["default_for"] = json!(["@example/domain-project"]);
    env["body"]["categories"][0]["id"] = json!("example.project-pack:matter-rules");
    env["body"]["retention"]["category_ttl_ms"] =
        json!({"example.project-pack:matter-rules": null});
    if added_task {
        let swe = &super::super::bundled::packages()[1];
        let task = list(&swe.env["body"], "tasks")
            .iter()
            .find(|t| t["id"] == "swe:maintain-docs")
            .unwrap();
        env["body"]["tasks"] = json!([serde_json::from_str::<Value>(
            &task
                .to_string()
                .replace("swe:maintain-docs", "example.project-pack:maintain-docs")
        )
        .unwrap()]);
        for role in ["system", "user"] {
            let doc = &swe.env["body"]["prompts"][format!("dreamer/swe:maintain-docs/{role}")];
            env["body"]["prompts"][format!("dreamer/example.project-pack:maintain-docs/{role}")] =
                doc.clone();
            let path = doc["sections"][0]["file"].as_str().unwrap();
            files.insert(path.into(), swe.files[path].clone());
        }
    }
    build(env, files)
}

fn exchange(sample: &str) -> Value {
    serde_json::from_str::<Vec<Value>>(sample)
        .unwrap()
        .remove(0)
}

fn request(row: &Value) -> Value {
    serde_json::from_str(row["request_bytes"].as_str().unwrap()).unwrap()
}

fn adapt_pin(entry: &mut Value, pack: &Built) {
    let pin = package(pack);
    for field in [
        "kind",
        "name",
        "version",
        "archive_sha256",
        "manifest_sha256",
    ] {
        entry[field] = pin[field].clone();
    }
    entry["role"] = json!("project");
}

async fn replay(request: &Value, packs: &[&Built], active: &[&Built]) -> Value {
    assert_eq!(request["method"], CHECK);
    let reply = answer_with_active(
        &Arc::default(),
        Fake::serving(packs),
        CHECK,
        request["params"].clone(),
        std::future::ready(closure(active)),
    )
    .await
    .unwrap();
    json!({"result": reply})
}

#[tokio::test(start_paused = true)]
async fn asks_check_replays_the_direct_entorhinal_replaces_requests() {
    let old = example_pack("1.0.0", false);
    let new = example_pack("1.1.0", false);
    let present = stacked("present", "1.0.0", "@cortexkit/memory-base", "^1.0.0");
    for (name, sample, refusal_code, expected_asks) in REPLACES_SAMPLES {
        let row = exchange(sample);
        let mut req = request(&row);
        let entries = req["params"]["packages"].as_array_mut().unwrap();
        for entry in entries.iter_mut() {
            let fixture = if entry["status"] == "present" {
                &present
            } else {
                &new
            };
            adapt_pin(entry, fixture);
            if let Some(replaces) = entry.get_mut("replaces") {
                adapt_pin(replaces, &old);
            }
        }
        let active = if refusal_code == Some("replaces_mismatch") {
            &new
        } else {
            &old
        };
        let mut packs = vec![&present, &new];
        if refusal_code != Some("replaced_package_unavailable") {
            packs.push(&old);
        }
        let reply = replay(&req, &packs, &[active]).await;
        let result = &reply["result"];
        if let Some(code) = refusal_code {
            let upstream: Value =
                serde_json::from_str(row["consumer_reply_bytes"].as_str().unwrap()).unwrap();
            assert!(upstream["result"]["refusals"][0]["reason"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{code}: ")));
            assert_eq!(
                result.as_object().unwrap().keys().collect::<Vec<_>>(),
                upstream["result"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                result["refusals"][0]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                upstream["result"]["refusals"][0]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>()
            );
            check_refusal(result, PACK, code);
        } else {
            assert_eq!(result["ok"], true, "{name}: {reply}");
            assert_eq!(
                result["package_asks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["asks"].as_bool().unwrap())
                    .collect::<Vec<_>>(),
                expected_asks,
                "{name}"
            );
        }
    }
}

fn automatic_example(old: &Built, new: &Built) -> (Value, String) {
    let sample = exchange(include_str!(
        "../../../mc-module/testdata/mc-memory-pack-asks-v1/upstream/memory-profile-package-asks.json"
    ));
    assert_eq!(sample["case"], "consumer-automatic");
    let mut req = request(&sample);
    let entry = &mut req["params"]["packages"][0];
    assert!(entry.get("replaces").is_none());
    assert_eq!(entry["name"], new.id().name);
    assert_eq!(entry["version"], new.id().version);
    adapt_pin(entry, new);
    entry["replaces"] = update(old, new)["replaces"].clone();
    (req, sample["reply_bytes"].as_str().unwrap().into())
}

#[tokio::test(start_paused = true)]
async fn asks_check_matches_the_automatic_reply_bytes_except_the_card_text() {
    let old = example_pack("1.0.0", false);
    let new = example_pack("1.1.0", false);
    let (req, expected) = automatic_example(&old, &new);
    let reply = replay(&req, &[&old, &new], &[&old]).await;
    const CARD: &str = "This project memory pack has 6 memory categories and 1 background maintenance task. It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks.";
    assert_eq!(reply["result"]["card_section"], CARD);
    let expected = expected.replace(
        "Adds a project memory pack for Magic Context to use when a project selects it.",
        CARD,
    );
    assert_eq!(reply.to_string(), expected);
}

#[tokio::test(start_paused = true)]
async fn asks_check_recorded_exchanges() {
    let old = example_pack("1.0.0", false);
    let new = example_pack("1.1.0", false);
    let new_with_task = example_pack("1.1.0", true);
    let mut samples = Vec::new();
    for (case, pack, active, read_old, code, asks) in [
        ("update-no-asks", &new, Some(&old), true, None, false),
        (
            "update-added-task",
            &new_with_task,
            Some(&old),
            true,
            None,
            true,
        ),
        ("first-install", &new, None, false, None, true),
        (
            "replaces-mismatch",
            &new,
            Some(&new),
            true,
            Some("replaces_mismatch"),
            true,
        ),
        (
            "replaced-package-unavailable",
            &new,
            Some(&old),
            false,
            Some("replaced_package_unavailable"),
            true,
        ),
    ] {
        let (mut req, _) = automatic_example(&old, pack);
        if active.is_none() {
            req["params"]["packages"][0]
                .as_object_mut()
                .unwrap()
                .remove("replaces");
        }
        let mut available = vec![pack];
        if read_old {
            available.push(&old);
        }
        let active: Vec<_> = active.into_iter().collect();
        let reply = replay(&req, &available, &active).await;
        let result = &reply["result"];
        if let Some(code) = code {
            check_refusal(result, PACK, code);
        } else {
            assert_eq!(result["ok"], true, "{case}: {reply}");
            assert_eq!(
                result["package_asks"],
                json!([{"package": PACK, "version": "1.1.0", "asks": asks}]),
                "{case}"
            );
        }
        samples.push(json!({"case": case, "outcome": "response", "active_packages": active.iter().map(|p| package(p)).collect::<Vec<_>>(),
            "request_bytes": req.to_string(), "reply_bytes": reply.to_string()}));
    }
    let bytes = format!("{}\n", serde_json::to_string_pretty(&samples).unwrap());
    if std::env::var_os("MC_WRITE_PACK_ASKS_VECTORS").is_some() {
        std::fs::write(
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module"))
                .join(SAMPLES)
                .join("exchanges.json"),
            bytes,
        )
        .unwrap();
    } else {
        assert_eq!(
            bytes,
            include_str!("../../../mc-module/testdata/mc-memory-pack-asks-v1/exchanges.json")
        );
    }
}
