use std::collections::{BTreeMap, BTreeSet};

use cortexkit_role_tool_display::schema::validate_record;
use cortexkit_role_tool_provider::{
    call::SchemaPin,
    views::{ViewManifest, ViewTool},
};
use occipital_lang::{
    evaluate_template, CatalogVersion, CheckContext, HostProjection, HostValues, Profile,
    ToolInputs, Tree, TreeNode, TreeValue,
};
use occipital_registry::view::{check_view, input, row_heights, view};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    catalog,
    tool_views::{fixtures, record::*, TEMPLATE_REVISION},
};

use super::{template, ToolView};

mod pages;
mod rows;

fn wire(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn record(
    tool: ToolView,
    outcome: Outcome,
    common: Common<impl Serialize>,
    fields: impl Serialize,
) -> Value {
    let value = wire(Record {
        duration_ms: 12,
        outcome,
        common,
        label: Label::default(),
        fields,
    });
    validate_record(value.as_object().unwrap(), &tool.record_schema()).unwrap();
    value
}

fn call(phase: &str, error: bool) -> Value {
    json!({
        "call": {"phase":phase,"isError":error,"startedAtMs":null,"finishedAtMs":null,"outputBytes":null,"unanswered":null},
        "record":null,"start":null,"completion":null,"output":null,"detail":null,"live":null,"reads":null,"media":[],
    })
}

fn schema(tool: ToolView) -> Value {
    catalog::input_schema(
        catalog::definition().tool(sample(tool).0).unwrap(),
        catalog::Surface::Full,
    )
    .unwrap()
}

fn sample(tool: ToolView) -> (&'static str, Value, &'static str) {
    match tool {
        ToolView::Reduce => ("ctx_reduce", json!({"drop":"3-5"}), "Stamped 3 items."),
        ToolView::Keep => (
            "ctx_keep",
            json!({"tags":"3,5", "note":"private progress sentinel"}),
            "Keeping 3, 5.",
        ),
        ToolView::Expand => (
            "ctx_expand",
            json!({"start":120,"end":245}),
            "**Stored history**\n[... tool output cut ...]",
        ),
        ToolView::Search => (
            "ctx_search",
            json!({"query":"private query sentinel","limit":8}),
            "The stored archive reply.",
        ),
        ToolView::Memory => (
            "ctx_memory",
            json!({"action":"merge","content":"private memory sentinel","category":"constraints","ids":[7,8]}),
            "Merged the stored memories.",
        ),
        ToolView::Note => (
            "ctx_note",
            json!({"action":"read","content":"private note sentinel","note_ids":[9,10]}),
            "The stored note reply.",
        ),
    }
}

fn evaluate(tool: ToolView, slot: &str, schema: &Value, arguments: Value, data: Value) -> Tree {
    let profile = if slot == "row" {
        Profile::ToolRow
    } else {
        Profile::ToolPage
    };
    let mut context = CheckContext::new(profile);
    context.catalog = CatalogVersion::Tool1_1;
    context.tool = Some(ToolInputs {
        input: HostProjection {
            value: arguments,
            schema: input(schema),
        },
        view: HostProjection {
            value: data,
            schema: view(&tool.record_schema(), profile),
        },
        truncated: false,
        truncated_fields: vec![],
    });
    let document = template(tool);
    let source = document[slot]["source"].as_str().unwrap();
    let rendered = evaluate_template(source.as_bytes(), &context, &HostValues::default())
        .unwrap_or_else(|error| panic!("{tool:?} {slot}: {error:?}\n{source}"));
    assert_eq!(rendered.abort, None, "{tool:?} {slot}");
    assert!(
        rendered
            .diagnostics
            .iter()
            .all(|d| d.severity() != occipital_lang::Severity::Error),
        "{tool:?} {slot}: {:?}",
        rendered.diagnostics
    );
    rendered.tree.unwrap()
}

fn render(tool: ToolView, slot: &str, data: Value) -> Tree {
    evaluate(tool, slot, &schema(tool), sample(tool).1, data)
}

fn parts<'a>(nodes: &'a [TreeNode], want: &'a str) -> impl Iterator<Item = &'a TreeNode> {
    fn visit<'a>(nodes: &'a [TreeNode], want: &str, result: &mut Vec<&'a TreeNode>) {
        for node in nodes {
            match node {
                TreeNode::Component { name, children, .. } => {
                    if name.as_str() == want {
                        result.push(node);
                    }
                    visit(children, want, result);
                }
                TreeNode::Markdown { children, .. } => visit(children, want, result),
                TreeNode::ErrorCell { .. } | TreeNode::ErrorMarker(_) => panic!("{node:?}"),
                _ => {}
            }
        }
    }
    let mut result = Vec::new();
    visit(nodes, want, &mut result);
    result.into_iter()
}

fn prop<'a>(node: &'a TreeNode, key: &str) -> Option<&'a TreeValue> {
    let TreeNode::Component { props, .. } = node else {
        panic!("{node:?}")
    };
    props
        .iter()
        .find(|(name, _)| name.as_str() == key)
        .map(|(_, value)| value)
}

fn text(value: &TreeValue) -> &str {
    let TreeValue::String(value) = value else {
        panic!("{value:?}")
    };
    value.as_str()
}

fn all_tools() -> [ToolView; 6] {
    [
        ToolView::Reduce,
        ToolView::Keep,
        ToolView::Expand,
        ToolView::Search,
        ToolView::Memory,
        ToolView::Note,
    ]
}

#[test]
fn every_current_pin_checks_and_keeps_its_row_height() {
    let mut schemas = BTreeMap::new();
    let mut config =
        crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
    for smart in [true, false] {
        config.smart_notes_enabled = smart;
        for surface in ["full", "concise"] {
            for preset in [catalog::Preset::Head, catalog::Preset::Worker] {
                let answer = catalog::catalog_answer(
                    &json!({"preset":preset.as_str(),"params":{"tool_descs":surface,"compacting":true}}),
                    &config,
                )
                .unwrap();
                for entry in answer["tools"].as_array().unwrap() {
                    let name = entry["name"].as_str().unwrap();
                    let digest = entry["schema_digest"].as_str().unwrap();
                    let semantics = entry["semantics"].as_u64().unwrap();
                    schemas.insert(
                        format!("{name} {semantics} {digest} current"),
                        (
                            name.to_owned(),
                            digest.to_owned(),
                            semantics,
                            entry["input_schema"].clone(),
                        ),
                    );
                }
            }
        }
    }
    let current: BTreeSet<_> = catalog::pin_report()
        .into_iter()
        .filter(|line| line.ends_with(" current"))
        .collect();
    assert_eq!(current.len(), 7);
    assert_eq!(current, schemas.keys().cloned().collect());
    for (_, (name, digest, semantics, schema)) in schemas {
        let tool = all_tools()
            .into_iter()
            .find(|tool| sample(*tool).0 == name)
            .unwrap();
        let pin = SchemaPin::new(name.as_str(), digest, semantics);
        catalog::check_pin(&pin).unwrap_or_else(|error| panic!("{name}: {}", error.code));
        let manifest = ViewManifest::new(tool.record_schema(), tool.reads(), template(tool))
            .with_tool(ViewTool::new(name, schema.clone(), semantics))
            .with_template_revision(TEMPLATE_REVISION)
            .with_summary(tool.summary());
        assert!(manifest.check_pin(&pin.encode().unwrap()).unwrap());
        let reports = check_view(&manifest.template, &manifest.record_schema, &schema).unwrap();
        let expected: &[&str] = match tool {
            ToolView::Keep | ToolView::Reduce => &["row"],
            _ => &["row", "page"],
        };
        assert_eq!(
            reports.iter().map(|report| report.slot).collect::<Vec<_>>(),
            expected
        );
        assert!(
            reports.iter().all(|report| report.passed()),
            "{tool:?}: {reports:#?}"
        );
        for report in reports {
            let slot = report.slot;
            assert_eq!(manifest.template[slot]["reads"], json!([]));
            let (_, arguments, reply) = sample(tool);
            let rendered = evaluate(
                tool,
                slot,
                &schema,
                arguments.clone(),
                call("running", false),
            );
            if slot == "page" {
                assert!(
                    parts(&rendered.blocks, "Hint")
                        .any(|part| text(prop(part, "text").unwrap())
                            == "No tool reply is available.")
                );
                let mut old = call("answered", false);
                old["output"] = json!(reply);
                let page = evaluate(tool, slot, &schema, arguments, old);
                pages::assert_stored_reply(&page, reply);
            } else {
                let heights = row_heights(
                    &manifest.template[slot],
                    &manifest.record_schema,
                    &schema,
                    &arguments,
                    Some(&fixtures::record(tool)),
                    None,
                )
                .unwrap();
                assert_eq!(
                    heights
                        .iter()
                        .map(|height| height.width)
                        .collect::<Vec<_>>(),
                    [320, 720]
                );
                assert!(
                    heights.iter().all(|height| height.waiting == height.filled
                        && height.filled == heights[0].filled),
                    "{tool:?}: {heights:?}"
                );
            }
        }
    }
}
