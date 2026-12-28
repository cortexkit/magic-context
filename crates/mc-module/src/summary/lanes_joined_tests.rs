use std::collections::BTreeMap;

use crate::lanes::{drop_ops, duplicate_lookups, Edited};
use mc_view::lanes::test_support::{context, index};

#[test]
fn ordinary_tool_view_and_chunk_stay_byte_identical() {
    use crate::view_builder::{next_view_cached, ViewPolicy};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};

    let index = index();
    let (edited, tools) = (Edited::default(), BTreeMap::new());
    let ctx = context(&index, &edited, &tools);
    let (ops, _) = drop_ops(&ctx, &duplicate_lookups(&ctx, Some(4)));
    let view = next_view_cached(
        None,
        index.entries(),
        ops,
        ViewPolicy {
            rules: &ProviderRules::new(SignedParts::None, EditCost::Suffix),
            version: 1,
            built_through: Some("m5".into()),
            new_signed: None,
            signed_floor: None,
            force: false,
            cut_anchor: None,
        },
        |_| false,
        &mut Default::default(),
    )
    .unwrap()
    .unwrap();
    let chunk = crate::summary::chunk::build(
        index.entries(),
        10_000,
        crate::count::Counter::for_model(None),
    )
    .unwrap();
    assert_eq!(chunk.input, "Messages 1-5:\n\n[1] U: Go.\n[2-5] A: TC: read(b.rs) / TC: read(b.rs) / TC: read(b.rs) / TC: read(b.rs) / TC: read(b.rs)");
    assert_eq!(
        serde_json::to_string(&view).unwrap(),
        concat!(
            r#"{"version":1,"checksum":"af803744f200c99ff3abfff9788ff365947458aee8501be20fb2d3889bcf3e59","#,
            r#""edits":[{"since":1,"op":"drop","mid":"m2","part":"p2"}],"built_through":"m5"}"#,
        )
    );
}
