use super::*;
use serde_json::json;
use std::path::Path;

#[test]
fn causes_stay_compatible_with_every_released_list() {
    let new = published_list();
    new.check().unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/causes-released");
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let old = CauseList::parse(std::fs::read(&path).unwrap())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let problems = cortexkit_causes::compatible(&old, &new);
            assert!(problems.is_empty(), "{}: {problems:?}", path.display());
        }
    }
}

/// A caller can write any text as a project. Only an id goes into the answer.
#[test]
fn only_a_project_id_becomes_a_value() {
    let values = |project| {
        let refusal = attach(
            Refusal::new("project_unknown", "No such project.", None),
            project_without_chats(project),
        );
        serde_json::to_value(refusal).unwrap()["detail"]["causes"][0]["values"].clone()
    };
    assert_ne!(values(Some("pj-0123456789abcdef")), serde_json::Value::Null);
    for text in [
        "pj-",
        "pj-0123456789abcde",
        "pj-0123456789ABCDEF",
        "/home/a",
    ] {
        assert_eq!(values(Some(text)), serde_json::Value::Null, "{text}");
    }
    assert_eq!(values(None), serde_json::Value::Null);
}

#[test]
fn an_answer_over_the_frame_says_that_it_is_too_large() {
    let long = serde_json::Value::from("x".repeat(crate::app_read::REPLY_BUDGET));
    let refusal = crate::app_read::reply_bytes("context.head", long).unwrap_err();
    let wire = serde_json::to_value(refusal).unwrap();
    assert_eq!(wire["code"], "reply_too_large");
    assert_eq!(wire["detail"]["causes"][0]["code"], "answer_too_large");
}

/// A detail that isn't an object has no place for causes and stays as it is.
#[test]
fn an_older_detail_of_another_shape_is_kept() {
    let old = serde_json::json!(["as before"]);
    let refusal = attach(
        Refusal::new("project_unknown", "No such project.", Some(old.clone())),
        project_without_chats(None),
    );
    assert_eq!(refusal.detail, Some(old));
}

#[test]
fn causes_are_only_built_in_their_ledger() {
    fn scan(dir: &Path) {
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            if path.is_dir() {
                scan(&path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.ends_with("causes.rs")
                && !path.ends_with("causes_tests.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                let compact: String = source.chars().filter(|ch| !ch.is_whitespace()).collect();
                assert!(
                    !compact.contains("Cause::new("),
                    "{} builds a cause outside the ledger",
                    path.display()
                );
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for src in crate::embedded_text_tests::shipped_source_roots() {
        scan(&src);
    }
    scan(&root.join("tests"));
}

fn entry_of(code: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut entry = json!({"code": code, "group": "settings"});
    entry
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    entry
}

/// Another module's causes are stored and shown under our name, so only what
/// an app can read goes on, with the module whose words it needs.
#[test]
fn causes_of_another_module_go_on_with_its_id_and_only_when_complete() {
    let detail = json!({"reason": "x", "causes": [
        entry_of("model_choice_disabled", json!({})),
        "no cause",
        entry_of("broken", json!({"values": {"field": "two\nlines"}})),
        {"code": "without_a_group"},
        entry_of("relayed", json!({"module": "marketplace"})),
    ]});
    assert_eq!(
        passed_on(&detail, "striatum"),
        [
            entry_of("model_choice_disabled", json!({"module": "striatum"})),
            entry_of("relayed", json!({"module": "marketplace"})),
        ]
    );
    for none in [json!(null), json!("text"), json!({}), json!({"causes": []})] {
        assert!(passed_on(&none, "striatum").is_empty(), "{none}");
    }
}

#[test]
fn passed_on_causes_leave_room_for_our_own_and_for_the_answer() {
    let eight: Vec<_> = (0..8)
        .map(|n| entry_of(&format!("c{n}"), json!({})))
        .collect();
    let kept = passed_on(&json!({"causes": eight}), "striatum");
    let row = json!({"causes": of_row(summary_without_model(), &kept)});
    let causes = Causes::from_object(&row).unwrap();
    causes.check().unwrap();
    assert_eq!(row["causes"].as_array().unwrap().len(), 8);
    assert_eq!(causes.first().code, "summary_without_model");
    assert_eq!(row["causes"][7]["code"], "c6");

    // Sixteen values of 400 characters are allowed, but not in a chat's row.
    let values: serde_json::Map<_, _> = (0..16)
        .map(|n| (format!("v{n}"), json!("x".repeat(400))))
        .collect();
    let large = entry_of("large", json!({"values": values}));
    let kept = passed_on(
        &json!({"causes": [entry_of("small", json!({})), large, entry_of("last", json!({}))]}),
        "striatum",
    );
    assert_eq!(kept, [entry_of("small", json!({"module": "striatum"}))]);
}

/// The entries that stand in a row, not in a refusal, are in the list, too.
#[test]
fn the_causes_of_a_row_are_published() {
    for own in [
        summary_without_model(),
        summary_approval_changed(),
        summary_totals_missing(),
    ] {
        let row = json!({"causes": of_row(own, &[])});
        let causes = Causes::from_object(&row).unwrap();
        published_list().allows(causes.first()).unwrap();
    }
}
