//! The settings schema ck-mc declares names the nightly tasks of the installed
//! memory packs ([`crate::config::review::settings_schema`]) as a closed group, and
//! the startup conversion removes the settings of any other task from the
//! user file, so the file always fits the schema.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use subc_config::{Layer, LayerValue, Schema, ValidationContext};

use crate::config::convert::{convert_0_49, convert_with_tasks};
use crate::config::edit::{apply, Edit};
use crate::config::review::{catalog_value, settings_schema};

fn kinds(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The enabled task kinds a pack body declares.
fn declared(body: &Value) -> BTreeSet<String> {
    body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|task| task["enabled"].as_bool().unwrap_or(true))
        .map(|task| task["kind"].as_str().unwrap().to_owned())
        .collect()
}

/// What ck-mc names when the install it recorded declares `recorded`: the
/// bundled packs' kinds are always there.
fn installed(recorded: &BTreeSet<String>) -> BTreeSet<String> {
    let mut all = crate::memory_profile::bundled_task_kinds();
    all.extend(recorded.iter().cloned());
    all
}

/// memory-base's user memory review and memory-swe 1.3.x's tasks.
const SWE_1_3: [&str; 10] = [
    "classify-memories",
    "compress-cues",
    "curate",
    "curate-workspace",
    "keeper",
    "lift-workspace",
    "maintain-docs",
    "reflect-events",
    "refresh-primers",
    "review-user-memories",
];

/// The tasks memory-swe 1.2.x declared that the keeper replaced.
const LEFT_FROM_SWE_1_2: [&str; 3] = ["map-memories", "verify", "verify-broad"];

fn named(schema: &Value) -> BTreeSet<String> {
    schema
        .pointer("/properties/dreamer/properties/tasks/properties")
        .and_then(Value::as_object)
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

/// The daemon's own `config.declare` check, defaults included.
fn declare(schema: &Value) -> Schema {
    Schema::new(schema.clone()).unwrap_or_else(|refusal| panic!("{refusal:?}"))
}

fn context() -> ValidationContext {
    ValidationContext::new("magic-context", None)
}

/// A user file that sets every setting of each task in `tasks`, keeper's
/// project list and apply choice included.
fn every_task_setting(tasks: &BTreeSet<String>) -> Value {
    let mut file = json!({"dreamer": {"tasks": {}}});
    for kind in tasks {
        let entry = if kind == "keeper" {
            json!({
                "schedule": "0 1 * * *",
                "projects": {"kind": "listed", "projects": ["pj-0000000000000001"]},
                "apply": "propose"
            })
        } else {
            json!({"schedule": "0 1 * * *"})
        };
        file["dreamer"]["tasks"][kind] = entry;
    }
    file
}

#[test]
fn the_declared_tasks_follow_the_installed_packs() {
    let swe = crate::memory_profile::bundled_swe().unwrap();
    // memory-pa 1.0.0 declares pa:curate, pa:classify-memories and
    // pa:compress-cues, all enabled, and builds on memory-base, which brings
    // the user memory review.
    let pa = kinds(&[
        "curate",
        "classify-memories",
        "compress-cues",
        "review-user-memories",
    ]);
    let mut swe_and_pa = declared(&swe.body);
    swe_and_pa.extend(pa);
    // Not a published pack: one that adds two kinds the bundled packs lack.
    let adds_two = kinds(&["verify", "verify-broad"]);
    let legacy = declared(&crate::memory_profile::legacy_swe().body);
    let cases = [
        ("nothing recorded", BTreeSet::new(), SWE_1_3.to_vec()),
        ("memory-swe 1.3.x", declared(&swe.body), SWE_1_3.to_vec()),
        ("memory-swe and memory-pa", swe_and_pa, SWE_1_3.to_vec()),
        (
            "a pack adding two kinds",
            adds_two,
            [SWE_1_3.as_slice(), &["verify", "verify-broad"]].concat(),
        ),
        (
            "memory-swe 1.2.1",
            legacy,
            [SWE_1_3.as_slice(), LEFT_FROM_SWE_1_2.as_slice()].concat(),
        ),
    ];
    for (case, recorded, expected) in cases {
        let schema = settings_schema(&installed(&recorded));
        assert_eq!(named(&schema), kinds(&expected), "{case}");
        // A closed group of named tasks: the Settings page shows it inline,
        // and nothing else is accepted under it.
        let tasks = &schema["properties"]["dreamer"]["properties"]["tasks"];
        assert!(tasks.get("patternProperties").is_none(), "{case}");
        assert!(tasks.get("additionalProperties").is_none(), "{case}");
        assert_eq!(tasks["unevaluatedProperties"], json!(false), "{case}");
        let declared = declare(&schema);
        // The defaults give each named task its schedule and nothing else.
        let defaults = declared
            .review_tuple(&[], &context())
            .unwrap()
            .effective
            .pointer("/dreamer/tasks")
            .and_then(Value::as_object)
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        assert_eq!(defaults, kinds(&expected), "{case}");
        // A file setting everything each named task takes is valid, keeper's
        // projects and apply included; a task the schema doesn't name is
        // refused at its own pointer.
        let expected = kinds(&expected);
        let mut user = every_task_setting(&expected);
        let task_settings = &mut user["dreamer"]["tasks"];
        task_settings["curate"]["schedule"] = json!("  0,30 9-17/2 * * 1-5,7  ");
        task_settings["lift-workspace"]["schedule"] = json!("");
        task_settings["maintain-docs"]["schedule"] = json!(" \t\n");
        assert_eq!(
            convert_with_tasks(&user, &expected),
            (vec![], vec![]),
            "{case}"
        );
        let tuple = declared
            .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context())
            .unwrap_or_else(|refusal| panic!("{case}: {refusal:?}"));
        assert_eq!(
            tuple.effective["dreamer"]["tasks"],
            user["dreamer"]["tasks"]
        );
        let mut invalid_step = user.clone();
        invalid_step["dreamer"]["tasks"]["curate"]["schedule"] = json!("*/4294967296 * * * *");
        let refusal = declared
            .review_tuple(&[LayerValue::new(Layer::User, invalid_step)], &context())
            .expect_err("a step above u32::MAX is not a runnable cron schedule");
        assert_eq!(refusal.path, "/dreamer/tasks/curate/schedule", "{case}");
        let mut extra = user;
        extra["dreamer"]["tasks"]["retired-task"] = json!({"schedule": ""});
        let refusal = declared
            .review_tuple(&[LayerValue::new(Layer::User, extra)], &context())
            .expect_err(case);
        assert_eq!(refusal.path, "/dreamer/tasks/retired-task", "{case}");
    }
}

#[test]
fn every_kind_ck_mc_knows_has_settings() {
    assert_eq!(
        named(catalog_value()),
        kinds(&crate::config::test_support::TASK_KINDS),
        "the asset has settings for every task kind a pack may declare"
    );
    let tasks = &catalog_value()["properties"]["dreamer"]["properties"]["tasks"];
    assert!(tasks.get("patternProperties").is_none());
    assert_eq!(tasks["unevaluatedProperties"], json!(false));
}

fn assert_schedule_hints(case: &str, schema: &Value, expected: &[&str]) {
    fn collect(node: &Value, path: &str, found: &mut BTreeSet<String>) {
        match node {
            Value::Object(object) => {
                assert!(
                    !object.contains_key("x-ck-unit"),
                    "unexpected unit at {path}"
                );
                if node["x-ck-kind"] == "schedule" {
                    assert_eq!(node["type"], "string", "{path}");
                    assert_eq!(node["x-ck-layers"], json!(["user"]), "{path}");
                    found.insert(path.to_owned());
                }
                for (key, child) in object {
                    collect(child, &crate::config::edit::child(path, key), found);
                }
            }
            Value::Array(children) => {
                for (i, child) in children.iter().enumerate() {
                    collect(child, &format!("{path}/{i}"), found);
                }
            }
            _ => {}
        }
    }

    let mut found = BTreeSet::new();
    collect(schema, "", &mut found);
    let expected = expected
        .iter()
        .map(|kind| {
            format!("/properties/dreamer/properties/tasks/properties/{kind}/properties/schedule")
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(found, expected, "{case}");
    declare(schema);
}

#[test]
fn task_schedule_display_hint_inventory_is_exact() {
    assert_schedule_hints(
        "static catalog",
        catalog_value(),
        &crate::config::test_support::TASK_KINDS,
    );
    assert_schedule_hints(
        "bundled packs",
        crate::config::review::schema_value(),
        &SWE_1_3,
    );
    let extra = [SWE_1_3.as_slice(), &["verify"]].concat();
    assert_schedule_hints("one extra kind", &settings_schema(&kinds(&extra)), &extra);
    assert_schedule_hints("no kinds", &settings_schema(&BTreeSet::new()), &[]);
}

#[test]
fn the_same_packs_give_the_same_digest_and_a_new_title_changes_it() {
    let swe = kinds(&SWE_1_3);
    let first = declare(&settings_schema(&swe)).digest().unwrap();
    let again = declare(&settings_schema(&swe)).digest().unwrap();
    assert_eq!(first, again);
    let mut retitled = settings_schema(&swe);
    retitled["properties"]["dreamer"]["properties"]["tasks"]["properties"]["keeper"]["title"] =
        json!("Memory keeper, renamed");
    assert_ne!(declare(&retitled).digest().unwrap(), first);
    let mut more = swe.clone();
    more.insert("verify".to_owned());
    assert_ne!(declare(&settings_schema(&more)).digest().unwrap(), first);
}

/// A file from a computer that ran memory-swe 1.2.x: a setting of every task
/// memory-swe 1.3.x declares, beside the schedules of the tasks the keeper
/// replaced.
fn leftovers() -> Value {
    let mut file = every_task_setting(&kinds(&SWE_1_3));
    file["dreamer"]["tasks"]["map-memories"] = json!({"schedule": ""});
    file["dreamer"]["tasks"]["verify"] = json!({"schedule": ""});
    file["dreamer"]["tasks"]["verify-broad"] = json!({"schedule": "0 4 * * 0"});
    file
}

/// The conversion's edits and notes for `file` when the declared schema
/// names `installed`, and the file with the edits applied.
fn convert(file: &Value, installed: &BTreeSet<String>) -> (Value, Vec<Edit>, Vec<String>) {
    let (edits, notes) = convert_with_tasks(file, installed);
    let text = apply(&file.to_string(), &edits).expect("the edits apply");
    (serde_json::from_str(&text).unwrap(), edits, notes)
}

fn removed(kinds: &[&str]) -> (Vec<Edit>, Vec<String>) {
    kinds
        .iter()
        .map(|kind| {
            (
                Edit::remove(format!("/dreamer/tasks/{kind}")),
                format!("/dreamer/tasks/{kind}: no installed memory pack runs the {kind:?} task; removed"),
            )
        })
        .unzip()
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

/// Without a recorded install (as in tests) the declared schema names the
/// bundled packs' kinds. A kind without settings of its own changes nothing.
#[test]
fn only_kinds_with_settings_change_the_declared_tasks() {
    let with = |more: &[&str]| kinds(&[SWE_1_3.as_slice(), more].concat());
    assert!(!crate::config::review::names_other_tasks(&with(&[])));
    assert!(!crate::config::review::names_other_tasks(&with(&[
        "unheard-of"
    ])));
    assert!(crate::config::review::names_other_tasks(&with(&["verify"])));
    assert!(crate::config::review::names_other_tasks(&kinds(
        &SWE_1_3[1..]
    )));
}

#[test]
fn the_startup_conversion_removes_the_tasks_no_installed_pack_runs() {
    // Without a recorded install (as in tests) the declared schema names the
    // bundled packs' kinds, and the conversion keeps exactly those.
    assert_eq!(
        crate::config::review::declared_task_kinds(),
        kinds(&SWE_1_3)
    );
    let file = leftovers();
    let (edits, notes) = convert_0_49(&file);
    assert_eq!(
        (edits.clone(), notes.clone()),
        convert_with_tasks(&file, &kinds(&SWE_1_3))
    );
    let (expected_edits, expected_notes) = removed(&LEFT_FROM_SWE_1_2);
    assert_eq!(edits.len(), 3, "{edits:?}");
    for edit in &expected_edits {
        assert!(edits.contains(edit), "{edit:?} in {edits:?}");
    }
    assert_eq!(sorted(notes), sorted(expected_notes));
    // Every installed task's settings are untouched.
    let (converted, _, _) = convert(&file, &kinds(&SWE_1_3));
    assert_eq!(converted, every_task_setting(&kinds(&SWE_1_3)));
    // Converting again edits nothing.
    assert_eq!(convert_0_49(&converted), (vec![], vec![]));

    // A pack that declares `verify` keeps its settings while installed; once
    // the pack is gone, the next start removes them.
    let with_verify = [SWE_1_3.as_slice(), &["verify"]].concat();
    let (converted, edits, notes) = convert(&file, &kinds(&with_verify));
    assert_eq!(edits.len(), 2, "{edits:?}");
    assert_eq!(
        sorted(notes),
        sorted(removed(&["map-memories", "verify-broad"]).1)
    );
    assert_eq!(
        converted["dreamer"]["tasks"]["verify"],
        json!({"schedule": ""})
    );
    assert_eq!(
        convert_with_tasks(&converted, &kinds(&with_verify)).0,
        vec![]
    );
    let (_, edits, notes) = convert(&converted, &kinds(&SWE_1_3));
    assert_eq!((edits, notes), removed(&["verify"]));
}

/// The leftover schedules on a computer that ran memory-swe 1.2.x: the
/// declared schema refuses them as written, the startup conversion removes
/// them, the converted file gets a valid view, and the tasks never run.
#[test]
fn leftover_task_schedules_are_removed_and_never_run() {
    let schema = crate::config::review::schema();
    let user = leftovers();
    let refusal = schema
        .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context())
        .expect_err("the closed task group refuses a task it doesn't name");
    assert!(
        LEFT_FROM_SWE_1_2
            .iter()
            .any(|kind| refusal.path == format!("/dreamer/tasks/{kind}")),
        "{refusal:?}"
    );

    let (converted, _, _) = convert(&user, &crate::config::review::declared_task_kinds());
    let tuple = schema
        .review_tuple(
            &[LayerValue::new(Layer::User, converted.clone())],
            &context(),
        )
        .unwrap_or_else(|refusal| panic!("{refusal:?}"));
    for kind in LEFT_FROM_SWE_1_2 {
        assert!(
            tuple.effective["dreamer"]["tasks"].get(kind).is_none(),
            "{kind} is gone from the view"
        );
    }
    assert_eq!(
        crate::config::review::checks(&tuple.effective, std::path::Path::new("user.jsonc")),
        vec![]
    );

    // The dreamer schedules only the tasks the project's pack declares.
    let view = subc_client_rs::config::ConfigView::new(
        1,
        tuple.effective.clone(),
        tuple.sources.clone(),
        vec![],
        subc_client_rs::config::ConfigStatus::Active,
    );
    let tier = crate::config::UserTier::from_view(&view.effective, &view.sources);
    let settings = crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = crate::context_db::ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let engine = crate::dreamer::engine::Engine::new("test", crate::dreamer::tasks());
    let profile = std::sync::Arc::new(crate::memory_profile::bundled_swe().unwrap());
    let project = "pj-0000000000000001";
    engine.see_project(&db, project, "/nowhere", profile, &settings, 0);
    let owner = crate::dreamer::store::OwnerKey::project(project);
    let schedule = |task: &str| {
        db.with_connection(|conn| crate::dreamer::store::schedule_of(conn, &owner, task))
            .unwrap()
    };
    assert!(schedule("swe:keeper").is_some(), "the keeper is scheduled");
    for task in [
        "map-memories",
        "verify",
        "verify-broad",
        "swe:map-memories",
        "swe:verify",
        "swe:verify-broad",
    ] {
        assert!(schedule(task).is_none(), "{task} is never scheduled");
    }
}
