use super::*;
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
    scan(&root.join("src"));
    scan(&root.join("tests"));
}
