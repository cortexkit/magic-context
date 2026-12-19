//! The settings schema ck-mc declares names the nightly tasks of the installed
//! memory packs ([`super::review::settings_schema`]), and keeps a setting
//! for any other task valid and ignored.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use subc_client_rs::config::{Layer, LayerValue, Schema, ValidationContext};

use super::review::{catalog_value, settings_schema};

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
            [
                SWE_1_3.as_slice(),
                &["map-memories", "verify", "verify-broad"],
            ]
            .concat(),
        ),
    ];
    for (case, recorded, expected) in cases {
        let schema = settings_schema(&installed(&recorded));
        assert_eq!(named(&schema), kinds(&expected), "{case}");
        let tasks = &schema["properties"]["dreamer"]["properties"]["tasks"];
        let patterns = tasks["patternProperties"].as_object().unwrap();
        assert_eq!(
            patterns.keys().collect::<Vec<_>>(),
            [super::nightly_tasks::TASK_PATTERN],
            "{case}"
        );
        // Every named kind fits the pattern too, so a pack's removal
        // leaves its settings valid.
        assert!(
            named(&schema)
                .iter()
                .all(|kind| super::nightly_tasks::fits_task_pattern(kind)),
            "{case}"
        );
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
    }
}

#[test]
fn every_kind_ck_mc_knows_has_settings_and_fits_the_pattern() {
    let catalog = named(catalog_value());
    assert_eq!(
        catalog,
        kinds(&super::nightly_tasks::TASK_KINDS),
        "the asset has settings for every task kind a pack may declare"
    );
    for kind in super::nightly_tasks::TASK_KINDS {
        assert!(super::nightly_tasks::fits_task_pattern(kind), "{kind}");
    }
    for refused in ["", "-keeper", "Keeper", "swe:keeper", "keeper_2", "kéeper"] {
        assert!(
            !super::nightly_tasks::fits_task_pattern(refused),
            "{refused}"
        );
    }
    // The pattern the readers check is the one the schema declares.
    let pattern = regex::Regex::new(super::nightly_tasks::TASK_PATTERN).unwrap();
    for id in ["keeper", "verify-broad", "a", "9x", "", "-a", "a_b", "A"] {
        assert_eq!(
            pattern.is_match(id),
            super::nightly_tasks::fits_task_pattern(id),
            "{id}"
        );
    }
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

/// The leftover schedules on a computer that ran memory-swe 1.2.x: valid
/// under memory-swe 1.3.x, kept as written, and never scheduled.
fn leftovers() -> Value {
    json!({"dreamer": {"tasks": {
        "map-memories": {"schedule": ""},
        "verify": {"schedule": ""},
        "verify-broad": {"schedule": "0 4 * * 0"},
    }}})
}

#[test]
fn leftover_task_schedules_get_a_valid_view_and_never_run() {
    let schema = declare(&settings_schema(&kinds(&SWE_1_3)));
    let user = leftovers();
    let tuple = schema
        .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context())
        .unwrap_or_else(|refusal| panic!("{refusal:?}"));
    for kind in ["map-memories", "verify", "verify-broad"] {
        assert_eq!(
            tuple.effective["dreamer"]["tasks"][kind], user["dreamer"]["tasks"][kind],
            "{kind} is kept as written"
        );
    }
    assert_eq!(
        super::review::checks(&tuple.effective, std::path::Path::new("user.jsonc")),
        vec![]
    );
    // The startup conversion leaves the file alone.
    let (edits, notes) = super::convert::convert_0_49(&user);
    assert_eq!(edits, vec![], "{notes:?}");
    // A task name ck-mc no longer knows is kept too, with its schedule.
    let gone = json!({"dreamer": {"tasks": {"retired-task": {"schedule": "0 1 * * *"}}}});
    assert!(schema
        .review_tuple(&[LayerValue::new(Layer::User, gone.clone())], &context())
        .is_ok());
    assert_eq!(super::convert::convert_0_49(&gone).0, vec![]);
    // A bad schedule on a leftover is still refused by name.
    let mut bad = tuple.effective.clone();
    bad["dreamer"]["tasks"]["verify"]["schedule"] = json!("not cron");
    assert_eq!(
        super::review::checks(&bad, std::path::Path::new("user.jsonc"))
            .into_iter()
            .map(|(pointer, _)| pointer)
            .collect::<Vec<_>>(),
        ["/dreamer/tasks/verify/schedule"]
    );

    // The dreamer schedules only the tasks the project's pack declares.
    let view = subc_client_rs::config::ConfigView::new(
        1,
        tuple.effective.clone(),
        tuple.sources.clone(),
        vec![],
        subc_client_rs::config::ConfigStatus::Active,
    );
    let tier = super::UserTier::from_view(&view.effective, &view.sources);
    let settings = super::dreamer_settings(Some(tier.value())).unwrap();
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

/// A change to a leftover task's schedule is described as a change of that
/// task's own setting, like a change to a named task's.
#[test]
fn a_leftover_schedule_change_is_one_field_change() {
    let schema = super::review::schema();
    let review = |user: Value| {
        let tuple = schema
            .review_tuple(&[LayerValue::new(Layer::User, user)], &context())
            .unwrap();
        subc_client_rs::config::ConfigView::new(
            1,
            tuple.effective,
            tuple.sources,
            vec![],
            subc_client_rs::config::ConfigStatus::Active,
        )
    };
    let before = review(leftovers());
    let mut user = leftovers();
    user["dreamer"]["tasks"]["verify-broad"]["schedule"] = json!("");
    user["dreamer"]["tasks"]["keeper"] = json!({"schedule": "0 1 * * *"});
    let after = review(user);
    let changes = super::review::changes(
        "magic-context",
        Some(&before),
        &after.effective,
        &after.sources,
    );
    assert_eq!(
        changes
            .iter()
            .map(|change| change.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/dreamer/tasks/keeper/schedule",
            "/dreamer/tasks/verify-broad"
        ]
    );
}
