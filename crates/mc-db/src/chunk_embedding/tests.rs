use super::*;

#[test]
fn chunk_text_and_windows_match_plugin_generated_fixture() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../mc-module/tests/fixtures/chunk-embedding.json"
    ))
    .unwrap();
    let rows: Vec<FtsRow> = serde_json::from_value(fixture["rows"].clone()).unwrap();
    assert_eq!(canonical_text(&rows), fixture["canonical"]);
    assert_eq!(
        summary_fallback(
            "  Empty raw span  ",
            "  Useful fallback.\nSecond line. ",
            "Ignored legacy content."
        ),
        fixture["fallback"]
    );
    for case in fixture["cases"].as_array().unwrap() {
        let actual = windows(
            case["text"].as_str().unwrap(),
            case["start"].as_i64().unwrap(),
            case["end"].as_i64().unwrap(),
            case["max"].as_u64().unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            case["windows"],
            "max={}",
            case["max"]
        );
    }
}

/// The embedding service refuses a text over its limit, so a long summary is
/// cut to one window. A short one is sent whole.
#[test]
fn a_long_summary_is_cut_to_what_the_model_takes() {
    let long = "Hawthorn roots need drainage. ".repeat(400);
    let cut = summary_window(&long, 1, 9, 100, SUMMARY_WINDOW).unwrap();
    let tokens = mc_tokenizer::estimate_tokens(&cut.text);
    assert!((60..=90).contains(&tokens), "{tokens} tokens of 100");
    assert!(long.starts_with(&cut.text));
    let short = summary_window(" Title \n\n Hawthorn. ", 1, 9, 100, SUMMARY_WINDOW).unwrap();
    assert_eq!(short.text, "Title\nHawthorn.");
}
