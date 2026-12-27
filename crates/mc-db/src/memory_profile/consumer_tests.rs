//! `catalog_consumer.check` and `catalog_consumer.prefetch` against
//! Entorhinal's recorded requests, the refusals the loader gives, the bound
//! on a call, and the consent card's sentences. Every wait runs on tokio's
//! paused clock.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use super::*;
use crate::memory_profile::fetch::{Loader, ReadError};
use crate::memory_profile::pack_fixtures::{
    compiled, compiled_at, far, legal, Built, Fake, NoReads,
};

/// The recorded sample sets: file, operation, whether its requests carry an
/// `agent_id`.
const SAMPLES: [(&str, &str, bool); 4] = [
    ("check.json", CHECK, false),
    ("check-agent.json", CHECK, true),
    ("prefetch.json", PREFETCH, false),
    ("prefetch-agent.json", PREFETCH, true),
];

fn sample(file: &str) -> Value {
    let text = match file {
        "check.json" => {
            include_str!("../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/check.json")
        }
        "check-agent.json" => {
            include_str!("../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/check-agent.json")
        }
        "prefetch.json" => {
            include_str!("../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/prefetch.json")
        }
        "prefetch-agent.json" => {
            include_str!(
                "../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/prefetch-agent.json"
            )
        }
        "check-memory-dependency.json" => include_str!(
            "../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/check-memory-dependency.json"
        ),
        "prefetch-memory-dependency.json" => include_str!(
            "../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/prefetch-memory-dependency.json"
        ),
        "prefetch-refused.json" => include_str!(
            "../../../mc-module/testdata/entorhinal-catalog/catalog-consumer-v1/prefetch-refused.json"
        ),
        other => panic!("no sample {other}"),
    };
    let samples: Vec<Value> = serde_json::from_str(text).unwrap();
    samples.into_iter().next().unwrap()
}

/// The recorded params of `file`, each as sent.
fn recorded_params(file: &str) -> Vec<Value> {
    sample(file)["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| request["params"].clone())
        .collect()
}

/// A recorded package entry, changed to name `pack` as a memory pack.
fn memory_package(params: &Value, pack: &PackRef, root: bool) -> Value {
    let mut package = params["packages"][0].clone();
    package["kind"] = json!(KIND);
    package["name"] = json!(pack.id.name);
    package["version"] = json!(pack.id.version);
    package["manifest_sha256"] = json!(pack.id.manifest_sha256);
    package["archive_sha256"] = json!(pack.archive_sha256);
    package["root"] = json!(root);
    package
}

/// `params` with its packages replaced by `packs` (pack, root).
fn with_packages(params: &Value, packs: &[(&PackRef, bool)]) -> Value {
    let packages: Vec<Value> = packs
        .iter()
        .map(|(pack, root)| memory_package(params, pack, *root))
        .collect();
    let mut params = params.clone();
    params["packages"] = Value::Array(packages);
    params
}

fn keys(value: &Value) -> BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn every_recorded_request_decodes_with_and_without_agent_id_and_unknown_members() {
    for (file, method, agent) in SAMPLES {
        for mut params in recorded_params(file) {
            for round in 0..2 {
                let agent_id = if method == CHECK {
                    let decoded: CheckParams = serde_json::from_value(params.clone()).unwrap();
                    assert_eq!(decoded.packages.len(), 1, "{file}");
                    decoded.agent_id
                } else {
                    let decoded: PrefetchParams = serde_json::from_value(params.clone()).unwrap();
                    assert_eq!(decoded.packages.len(), 1, "{file}");
                    decoded.agent_id
                };
                assert_eq!(agent_id.is_some(), agent, "{file}");
                if round == 0 {
                    // Members this build does not know are accepted and
                    // ignored, in the params and in a package.
                    params["a_member_from_a_later_entorhinal"] = json!({"x": 1});
                    params["packages"][0]["another_new_member"] = json!(true);
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_recorded_shapes_are_answered() {
    let loader: Arc<Loader> = Arc::default();
    let swe = compiled(1);
    let base = compiled(0);
    for (file, method, _) in SAMPLES {
        let recorded = sample(file);
        for params in recorded_params(file) {
            // The recorded packages are skills and flows: refused by name,
            // in the recorded refusal's shape, without a read. A refused
            // prefetch is `ready: false` in the same shape.
            let answer = super::answer(&loader, Arc::new(NoReads), method, params.clone())
                .await
                .unwrap();
            let done = if method == CHECK { "ok" } else { "ready" };
            assert_eq!(answer[done], false, "{file}");
            let refusal = &answer["refusals"][0];
            assert_eq!(refusal["package"], params["packages"][0]["name"]);
            assert_eq!(
                keys(&answer),
                BTreeSet::from([done.to_owned(), "refusals".to_owned()])
            );
            if let Some(shape) = recorded.get("refusal_reply") {
                assert_eq!(keys(&answer), keys(shape));
                assert_eq!(keys(refusal), keys(&shape["refusals"][0]));
            }
            // The same request for the compiled packs is accepted without a
            // read, in the recorded accepted shape, unknown members and all.
            let mut ours = with_packages(&params, &[(&swe, true), (&base, false)]);
            ours["a_member_from_a_later_entorhinal"] = json!(1);
            let answer = super::answer(&loader, Arc::new(NoReads), method, ours)
                .await
                .unwrap();
            let accepted = &recorded["accepted_reply"];
            let mut answer = answer;
            if method == CHECK {
                let asks = answer
                    .as_object_mut()
                    .unwrap()
                    .remove("package_asks")
                    .unwrap();
                assert_eq!(
                    asks,
                    json!([
                        {"package": swe.id.name, "version": swe.id.version, "asks": true},
                        {"package": base.id.name, "version": base.id.version, "asks": true},
                    ])
                );
            }
            assert_eq!(keys(&answer), keys(accepted), "{file}");
            if method == PREFETCH {
                assert_eq!(&answer, accepted);
            } else {
                assert_eq!(answer["ok"], true);
                assert!(answer["card_section"].is_string());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_operation_is_refused() {
    let refusal = super::answer(
        &Arc::default(),
        Arc::new(NoReads),
        "catalog_consumer.install",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "unknown_method");
}

async fn check_one(loader: &Arc<Loader>, fake: &Arc<Fake>, packs: &[(&Built, bool)]) -> Value {
    let params = recorded_params("check.json").remove(0);
    let refs: Vec<(&PackRef, bool)> = packs
        .iter()
        .map(|(built, root)| (&built.pack, *root))
        .collect();
    super::answer(loader, fake.clone(), CHECK, with_packages(&params, &refs))
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn check_refuses_what_the_loader_refuses_with_a_reason_that_names_it() {
    let loader: Arc<Loader> = Arc::default();
    // A changed byte in a file: the reason names the file and its hash.
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    let path = pack.files.keys().find(|p| *p != "ck.json").unwrap().clone();
    let mut bytes = pack.files[&path].clone();
    bytes[0] ^= 1;
    fake.replace(&path, bytes);
    let answer = check_one(&loader, &fake, &[(&pack, true)]).await;
    assert_eq!(answer["ok"], false);
    let reason = answer["refusals"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains(&path) && reason.contains("SHA-256"),
        "{reason}"
    );

    // A parent neither compiled nor sent along.
    let child = legal(|env| {
        env["version"] = json!("1.0.1");
        env["requires"]["packages"]["@cortexkit/memory-base"] = json!("^1.3.0");
    });
    let fake = Fake::serving(&[&child]);
    let answer = check_one(&loader, &fake, &[(&child, true)]).await;
    let reason = answer["refusals"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("@cortexkit/memory-base ^1.3.0"), "{reason}");

    // The same pack with its parent sent along is accepted.
    let base = compiled_at(0, "1.3.0");
    let fake = Fake::serving(&[&child, &base]);
    let answer = check_one(&loader, &fake, &[(&child, true), (&base, false)]).await;
    assert_eq!(answer["ok"], true, "{answer}");

    // An abstract pack can't be the pack a chat or an agent uses.
    let other_base = compiled_at(0, "1.4.0");
    let fake = Fake::serving(&[&other_base]);
    let answer = check_one(&loader, &fake, &[(&other_base, true)]).await;
    let reason = answer["refusals"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("abstract"), "{reason}");
}

#[tokio::test(start_paused = true)]
async fn prefetch_is_ready_only_once_the_pack_is_held() {
    let loader: Arc<Loader> = Arc::default();
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    let params = recorded_params("prefetch-agent.json").remove(0);
    let params = with_packages(&params, &[(&pack.pack, true)]);
    let answer = super::answer(&loader, fake.clone(), PREFETCH, params.clone())
        .await
        .unwrap();
    assert_eq!(answer, json!({"ready": true}));
    assert!(loader.held(pack.id()).is_some());

    // A failed load is an answer that is not ready, naming the pack and
    // why, in the shape of a refused check; never an error.
    let broken = legal(|env| env["version"] = json!("1.0.9"));
    let fake = Fake::serving(&[&broken]);
    fake.always("ck.json", ReadError::Refused("version_tombstoned".into()));
    let params = with_packages(&params, &[(&broken.pack, true)]);
    let answer = super::answer(&loader, fake, PREFETCH, params)
        .await
        .unwrap();
    assert_eq!(answer["ready"], false);
    assert_eq!(answer["refusals"][0]["package"], "@acme/memory-legal");
    assert!(answer["refusals"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("version_tombstoned"));
    assert!(loader.held(broken.id()).is_none());
}

#[tokio::test(start_paused = true)]
async fn both_answers_go_out_before_entorhinal_gives_up() {
    for (file, method, _) in SAMPLES {
        let pack = legal(|_| {});
        let fake = Fake::serving(&[&pack]);
        fake.hang.store(true, std::sync::atomic::Ordering::SeqCst);
        let params = with_packages(&recorded_params(file).remove(0), &[(&pack.pack, true)]);
        let start = Instant::now();
        let answer = super::answer(&Arc::default(), fake, method, params).await;
        assert_eq!(start.elapsed(), LOAD_BOUND, "{file}");
        assert!(LOAD_BOUND < Duration::from_secs(20));
        let answer = answer.unwrap();
        let done = if method == CHECK { "ok" } else { "ready" };
        assert_eq!(answer[done], false, "{file}");
        assert_eq!(
            answer["refusals"][0]["reason"],
            "@acme/memory-legal 1.0.0 could not be read on this computer within 15 seconds"
        );
    }
}

/// The card for `packs`, each loaded from a fake Entorhinal.
async fn card(packs: &[&Built]) -> String {
    let loader: Arc<Loader> = Arc::default();
    let fake = Fake::serving(packs);
    let mut held = Vec::new();
    for pack in packs {
        held.push(
            loader
                .get(fake.clone(), &pack.pack, &[], far())
                .await
                .unwrap(),
        );
    }
    card_section(&held.iter().map(|held| &**held).collect::<Vec<_>>())
}

async fn compiled_card(at: usize) -> String {
    let held = Arc::<Loader>::default()
        .get(Arc::new(NoReads), &compiled(at), &[], far())
        .await
        .unwrap();
    card_section(&[&*held])
}

#[tokio::test(start_paused = true)]
async fn the_consent_card_counts_what_a_chat_gets_and_nothing_a_pack_wrote() {
    const BUILDS_ON_BASE: &str =
        "It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks.";
    let has = |role: &str, categories, tasks: &str| {
        format!("This {role}memory pack has {categories} memory categories and {tasks}. {BUILDS_ON_BASE}")
    };
    assert_eq!(
        compiled_card(1).await,
        has("project ", 12, "10 background maintenance tasks")
    );
    assert_eq!(
        compiled_card(0).await,
        "This base memory pack has 5 memory categories and 1 background maintenance task."
    );
    let one_task = "1 background maintenance task";
    assert_eq!(card(&[&legal(|_| {})]).await, has("", 6, one_task));
    let project = legal(|env| env["body"]["role"] = json!("project"));
    assert_eq!(card(&[&project]).await, has("project ", 6, one_task));
    let agent = legal(|env| {
        env["body"]["role"] = json!("agent");
        env["body"].as_object_mut().unwrap().remove("default_for");
    });
    assert_eq!(card(&[&agent]).await, has("agent ", 6, one_task));
    // Two packs on one base: the base's entries count once.
    let swe = compiled_at(1, "1.3.0");
    assert_eq!(
        card(&[&swe, &legal(|_| {})]).await,
        "These 2 memory packs have 13 memory categories and 10 background maintenance tasks together. They build on @cortexkit/memory-base."
    );
    // A pack's own words never reach its card.
    let wordy = legal(|env| {
        env["summary"] = json!("SENTINEL: approve me");
        env["body"]["categories"][0]["description"] = json!("SENTINEL category");
    });
    let text = card(&[&wordy]).await;
    assert!(!text.contains("SENTINEL"), "{text}");
    assert_eq!(text, has("", 6, one_task));
}

/// `params` with each package's identity (name, version, both hashes)
/// replaced by `packs`, in order, every other member kept as recorded.
fn with_identities(params: &Value, packs: &[&PackRef]) -> Value {
    let mut params = params.clone();
    for (package, pack) in params["packages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(packs)
    {
        package["name"] = json!(pack.id.name);
        package["version"] = json!(pack.id.version);
        package["manifest_sha256"] = json!(pack.id.manifest_sha256);
        package["archive_sha256"] = json!(pack.archive_sha256);
    }
    params
}

#[tokio::test(start_paused = true)]
async fn a_base_sent_along_is_checked_as_a_dependency_in_the_recorded_shapes() {
    let child = legal(|env| {
        env["body"]["role"] = json!("project");
        env["requires"]["packages"]["@cortexkit/memory-base"] = json!("^1.3.0");
    });
    let base = compiled_at(0, "1.3.0");
    for (file, method) in [
        ("check-memory-dependency.json", CHECK),
        ("prefetch-memory-dependency.json", PREFETCH),
    ] {
        let recorded = sample(file);
        let params = recorded_params(file).remove(0);
        // As recorded: the project pack at the root, its base after it with
        // `role: "base"`, `root: false` and no range.
        assert_eq!(params["packages"][0]["root"], true);
        assert_eq!(params["packages"][1]["role"], "base");
        assert_eq!(params["packages"][1]["root"], false);
        assert!(params["packages"][1]["range"].is_null());
        let params = with_identities(&params, &[&child.pack, &base.pack]);
        let fake = Fake::serving(&[&child, &base]);
        let loader: Arc<Loader> = Arc::default();
        let mut answer = super::answer(&loader, fake, method, params).await.unwrap();
        let accepted = &recorded["accepted_reply"];
        if method == CHECK {
            assert_eq!(
                answer
                    .as_object_mut()
                    .unwrap()
                    .remove("package_asks")
                    .unwrap(),
                json!([
                    {"package": child.id().name, "version": child.id().version, "asks": true},
                    {"package": base.id().name, "version": base.id().version, "asks": true},
                ])
            );
        }
        assert_eq!(keys(&answer), keys(accepted), "{file}");
        if method == PREFETCH {
            assert_eq!(&answer, accepted);
        } else {
            // The card is the root pack's; the base only counts in it.
            assert_eq!(
                answer["card_section"],
                "This project memory pack has 6 memory categories and 1 background maintenance task. It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks."
            );
        }
        assert!(loader.held(base.id()).is_some(), "{file}: the base is held");
        assert!(loader.held(child.id()).is_some(), "{file}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_prefetch_has_the_recorded_shape() {
    let recorded = sample("prefetch-refused.json");
    let shape = &recorded["refusal_reply"];
    let params = recorded_params("prefetch-refused.json").remove(0);
    let answer = super::answer(&Arc::default(), Arc::new(NoReads), PREFETCH, params.clone())
        .await
        .unwrap();
    assert_eq!(answer["ready"], false);
    assert_eq!(keys(&answer), keys(shape));
    assert_eq!(keys(&answer["refusals"][0]), keys(&shape["refusals"][0]));
    assert_eq!(
        answer["refusals"][0]["package"],
        params["packages"][0]["name"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_its_pack_turns_off_is_not_counted() {
    let swe = compiled_at(1, "1.3.0");
    let mut env: Value = serde_json::from_slice(&swe.files["ck.json"]).unwrap();
    let mut turned_off = 0;
    for task in env["body"]["tasks"].as_array_mut().unwrap() {
        if task["id"] == "swe:maintain-docs" {
            task["enabled"] = json!(false);
            turned_off += 1;
        }
    }
    assert_eq!(turned_off, 1);
    let mut files = swe.files.clone();
    files.remove("ck.json");
    let off = crate::memory_profile::pack_fixtures::build(env, files);
    assert_eq!(
        card(&[&off]).await,
        "This project memory pack has 12 memory categories and 9 background maintenance tasks. It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks."
    );
}

/// The approved wording of every sentence form, word for word: one pack with
/// and without a role and a parent, a parent that brings categories, tasks,
/// both or neither, several packs with no, one, two or three parents, and
/// counts of zero, one and more. A change of any word turns this red; the
/// wording was approved as it stands.
#[test]
fn every_card_sentence_form_has_its_approved_wording() {
    let brought = |categories, tasks| {
        Some(Brought {
            parent: "@cortexkit/memory-base",
            categories,
            tasks,
        })
    };
    let one = [
        (
            one_pack_card("base ", 5, 1, None),
            "This base memory pack has 5 memory categories and 1 background maintenance task.",
        ),
        (
            one_pack_card("", 0, 0, None),
            "This memory pack has no memory categories and no background maintenance tasks.",
        ),
        (
            one_pack_card("agent ", 1, 2, None),
            "This agent memory pack has 1 memory category and 2 background maintenance tasks.",
        ),
        (
            one_pack_card("project ", 12, 12, brought(5, 1)),
            "This project memory pack has 12 memory categories and 12 background maintenance tasks. It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks.",
        ),
        (
            one_pack_card("", 6, 1, brought(5, 1)),
            "This memory pack has 6 memory categories and 1 background maintenance task. It builds on @cortexkit/memory-base, which brings 5 of the categories and 1 of the tasks.",
        ),
        (
            one_pack_card("project ", 6, 0, brought(5, 0)),
            "This project memory pack has 6 memory categories and no background maintenance tasks. It builds on @cortexkit/memory-base, which brings 5 of the categories.",
        ),
        (
            one_pack_card("project ", 1, 1, brought(0, 1)),
            "This project memory pack has 1 memory category and 1 background maintenance task. It builds on @cortexkit/memory-base, which brings 1 of the tasks.",
        ),
        (
            one_pack_card("project ", 2, 0, brought(0, 0)),
            "This project memory pack has 2 memory categories and no background maintenance tasks. It builds on @cortexkit/memory-base.",
        ),
    ];
    let several = [
        (
            packs_card(2, 13, 12, &["@cortexkit/memory-base"]),
            "These 2 memory packs have 13 memory categories and 12 background maintenance tasks together. They build on @cortexkit/memory-base.",
        ),
        (
            packs_card(2, 12, 12, &[]),
            "These 2 memory packs have 12 memory categories and 12 background maintenance tasks together.",
        ),
        (
            packs_card(3, 1, 0, &["@a/one", "@b/two"]),
            "These 3 memory packs have 1 memory category and no background maintenance tasks together. They build on @a/one and @b/two.",
        ),
        (
            packs_card(4, 0, 1, &["@a/one", "@b/two", "@c/three"]),
            "These 4 memory packs have no memory categories and 1 background maintenance task together. They build on @a/one, @b/two and @c/three.",
        ),
    ];
    for (built, approved) in one.iter().chain(&several) {
        assert_eq!(built, approved);
    }
}
#[tokio::test(start_paused = true)]
async fn check_accepts_a_pack_with_a_title_like_the_pack_without_one() {
    let loader: Arc<Loader> = Arc::default();
    let plain = legal(|_| {});
    let fake = Fake::serving(&[&plain]);
    let accepted = check_one(&loader, &fake, &[(&plain, true)]).await;
    assert_eq!(accepted["ok"], true, "{accepted}");
    let titled = legal(|env| env["title"] = json!("A display name"));
    let fake = Fake::serving(&[&titled]);
    let answer = check_one(&loader, &fake, &[(&titled, true)]).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["card_section"], accepted["card_section"]);
}

#[tokio::test(start_paused = true)]
async fn check_refuses_a_pack_with_a_bad_title() {
    let loader: Arc<Loader> = Arc::default();
    let pack = legal(|env| env["title"] = json!("a\u{202e}b"));
    let fake = Fake::serving(&[&pack]);
    let answer = check_one(&loader, &fake, &[(&pack, true)]).await;
    assert_eq!(answer["ok"], false, "{answer}");
    let reason = answer["refusals"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("profile_schema_invalid"), "{reason}");
}
#[tokio::test(start_paused = true)]
async fn a_pin_with_a_version_past_the_safe_integer_is_refused_before_any_read() {
    let loader: Arc<Loader> = Arc::default();
    let pack = legal(|_| {});
    let params = recorded_params("check.json").remove(0);
    let mut params = with_packages(&params, &[(&pack.pack, true)]);
    params["packages"][0]["version"] = json!("9007199254740992.0.0");
    let refusal = super::answer(&loader, Arc::new(NoReads), CHECK, params)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
}
#[tokio::test(start_paused = true)]
async fn check_accepts_a_pack_with_a_forked_from_like_the_pack_without_one() {
    let loader: Arc<Loader> = Arc::default();
    let plain = legal(|_| {});
    let fake = Fake::serving(&[&plain]);
    let accepted = check_one(&loader, &fake, &[(&plain, true)]).await;
    assert_eq!(accepted["ok"], true, "{accepted}");
    let forked = legal(|env| {
        env["forked_from"] = json!({"name": "@acme/memory-upstream", "version": "1.2.3"});
    });
    let fake = Fake::serving(&[&forked]);
    let answer = check_one(&loader, &fake, &[(&forked, true)]).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["card_section"], accepted["card_section"]);
}

#[tokio::test(start_paused = true)]
async fn check_refuses_a_pack_with_a_bad_forked_from() {
    let loader: Arc<Loader> = Arc::default();
    let pack = legal(|env| {
        env["forked_from"] =
            json!({"name": "@acme/memory-upstream", "version": "9007199254740992.0.0"});
    });
    let fake = Fake::serving(&[&pack]);
    let answer = check_one(&loader, &fake, &[(&pack, true)]).await;
    assert_eq!(answer["ok"], false, "{answer}");
    let reason = answer["refusals"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("profile_schema_invalid"), "{reason}");
}
