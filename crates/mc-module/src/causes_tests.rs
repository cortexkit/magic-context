use std::path::Path;

#[test]
fn an_answer_over_the_frame_says_that_it_is_too_large() {
    let long = serde_json::Value::from("x".repeat(crate::app_read::REPLY_BUDGET));
    let refusal = crate::app_read::reply_bytes("context.head", long).unwrap_err();
    let wire = serde_json::to_value(refusal).unwrap();
    assert_eq!(wire["code"], "reply_too_large");
    assert_eq!(wire["detail"]["causes"][0]["code"], "answer_too_large");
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
