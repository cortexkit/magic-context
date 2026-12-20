use super::*;

use occipital_lang::{
    evaluate_template, CatalogVersion, CheckContext, HostProjection, HostValues, Profile,
    ToolInputs, Tree, TreeNode, TreeValue,
};
use occipital_registry::view::{check_view, input, row_heights, view};
use sha2::{Digest, Sha256};

use crate::tool_views::{
    fixtures,
    record::{Common, Effect, Label, Outcome, Record},
};

const UNKNOWN: &str = "fixture-unknown-pin";
const CASES: [(&str, ToolView); 6] = [
    ("ctx_reduce", ToolView::Reduce),
    ("ctx_keep", ToolView::Keep),
    ("ctx_expand", ToolView::Expand),
    ("ctx_search", ToolView::Search),
    ("ctx_memory", ToolView::Memory),
    ("ctx_note", ToolView::Note),
];

fn pins() -> Vec<String> {
    let mut pins: Vec<_> = catalog::pin_report()
        .iter()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(' ').collect();
            (fields[3] == "current").then(|| {
                SchemaPin::new(fields[0], fields[2], fields[1].parse().unwrap())
                    .encode()
                    .unwrap()
            })
        })
        .collect();
    pins.sort();
    assert_eq!(pins.len(), 7);
    pins.push(UNKNOWN.into());
    pins
}

struct Example {
    args: Value,
    output: &'static str,
    title: &'static str,
    verb: &'static str,
    neutral: &'static str,
    failed: &'static str,
}

fn example(tool: ToolView) -> Example {
    use ToolView::*;
    let (args, output, title, verb, neutral, failed) = match tool {
        Reduce => (
            json!({"drop":"3-10"}),
            "3 tags stamped.\nSkipped: 4 tags.",
            "Stamped 3 items · 1 from this call · 4 skipped",
            "Stamped items",
            "Requested stamping",
            "No tags were found.",
        ),
        Keep => (
            json!({"tags":"3,5,6,20","note":"Keep the fictional menu draft."}),
            "Marked 2 tags to keep.\nSkipped: 2 tags.",
            "Kept 2 items · 2 skipped",
            "Kept context",
            "Requested context retention",
            "Invalid tags.",
        ),
        Expand => (
            json!({"start":120,"end":245}),
            "Message 120: **Earlier work**\nMessage 121: Menu draft\n[... tool output cut ...]",
            "Opened earlier history · messages 120 to 121",
            "Opened earlier history",
            "Requested earlier history",
            "Requested history is not available.",
        ),
        Search => (
            json!({"query":"éclair","limit":8}),
            "éclair and notes\nA brief menu update",
            "Searched the archive · 6 results",
            "Searched the archive",
            "Requested an archive search",
            "The archive search is unavailable.",
        ),
        Memory => (
            json!({"action":"merge","ids":[7,8],"category":"CONSTRAINTS","content":"A synthetic menu idea."}),
            "Merged the stored memories.",
            "Merged memories",
            "Merged memories",
            "Requested a memory operation",
            "The selected memories could not be merged.",
        ),
        Note => (
            json!({"action":"read","content":"","note_ids":[9,10]}),
            "The stored note reply.",
            "Read notes",
            "Read notes",
            "Requested a note operation",
            "Notes are not available.",
        ),
    };
    Example {
        args,
        output,
        title,
        verb,
        neutral,
        failed,
    }
}

fn projection(
    output: &str,
    record: Value,
    detail: Option<Value>,
    reads: Option<Value>,
    failed: bool,
) -> Value {
    json!({
        "call":{"phase":"answered","isError":failed,"startedAtMs":null,"finishedAtMs":null,
            "outputBytes":output.len(),"unanswered":null},
        "record":record,"start":null,"completion":null,"output":output,
        "detail":detail,"live":null,"reads":reads,"media":[],
    })
}

pub(super) fn evaluate(
    view_manifest: &ViewManifest,
    slot: &str,
    args: &Value,
    data: &Value,
) -> Tree {
    let profile = if slot == "row" {
        Profile::ToolRow
    } else {
        Profile::ToolPage
    };
    let binding = view_manifest.tool.as_ref().unwrap();
    let mut context = CheckContext::new(profile);
    context.catalog = CatalogVersion::Tool1_1;
    context.tool = Some(ToolInputs {
        input: HostProjection {
            value: args.clone(),
            schema: input(&binding.input_schema),
        },
        view: HostProjection {
            value: data.clone(),
            schema: view(&view_manifest.record_schema, profile),
        },
        truncated: false,
        truncated_fields: vec![],
    });
    let source = view_manifest.template[slot]["source"].as_str().unwrap();
    let draw = |context: &CheckContext, reader: &str| {
        let rendered = evaluate_template(source.as_bytes(), context, &HostValues::default())
            .unwrap_or_else(|error| panic!("{} {slot} ({reader}): {error:?}", binding.name));
        assert_eq!(rendered.abort, None);
        assert!(
            rendered
                .diagnostics
                .iter()
                .all(|diag| diag.severity() != occipital_lang::Severity::Error),
            "{slot} ({reader}): {:?}",
            rendered.diagnostics
        );
        rendered.tree.unwrap()
    };
    let checked = draw(&context, "registry");
    // Chat Views checks the schemas, but the apps receive only the values.
    // A page can pass the registry check and still be rejected on opening.
    let tool = context.tool.as_mut().unwrap();
    tool.input.schema = Default::default();
    tool.view.schema = Default::default();
    let displayed = draw(&context, "app");
    assert_eq!(displayed, checked, "{} {slot}", binding.name);
    displayed
}

fn parts<'a>(nodes: &'a [TreeNode], want: &str) -> Vec<&'a TreeNode> {
    let mut found = Vec::new();
    for node in nodes {
        match node {
            TreeNode::Component { name, children, .. } => {
                if name.as_str() == want {
                    found.push(node);
                }
                found.extend(parts(children, want));
            }
            TreeNode::Markdown { children, .. } => found.extend(parts(children, want)),
            TreeNode::ErrorCell { .. } | TreeNode::ErrorMarker(_) => panic!("{node:?}"),
            _ => {}
        }
    }
    found
}

fn prop<'a>(node: &'a TreeNode, key: &str) -> &'a TreeValue {
    let TreeNode::Component { props, .. } = node else {
        panic!("{node:?}")
    };
    &props
        .iter()
        .find(|(name, _)| name.as_str() == key)
        .unwrap()
        .1
}

fn string<'a>(node: &'a TreeNode, key: &str) -> &'a str {
    let TreeValue::String(value) = prop(node, key) else {
        panic!("{node:?}")
    };
    value.as_str()
}

fn row_title(view: &ViewManifest, args: &Value, data: &Value, expected: &str, failed: bool) {
    let tree = evaluate(view, "row", args, data);
    let headers = parts(&tree.blocks, "ToolHeader");
    assert_eq!(headers.len(), 1);
    assert_eq!(string(headers[0], "title"), expected);
    assert_eq!(prop(headers[0], "failed"), &TreeValue::Boolean(failed));
}

pub(super) fn fallback(view: &ViewManifest, args: &Value, data: &Value, output: &str, read: bool) {
    let page = evaluate(view, "page", args, data);
    let folds = parts(&page.blocks, "Fold");
    assert_eq!(folds.len(), 1, "{page:?}");
    assert_eq!(string(folds[0], "text"), output);
    assert_eq!(prop(folds[0], "markdown"), &TreeValue::Boolean(false));
    if read {
        let hints = parts(&page.blocks, "Hint");
        assert_eq!(hints.len(), 1);
        assert_eq!(
            string(hints[0], "text"),
            "Current text is unavailable. The stored reply is shown when available."
        );
    }
}

pub(super) fn assert_live_note(
    view: &ViewManifest,
    args: &Value,
    output: &str,
    record: Value,
    detail: Value,
    read: Value,
) {
    let data = projection(
        output,
        record,
        Some(detail),
        Some(json!({"notes":{"status":"ready","value":read}})),
        false,
    );
    row_title(view, args, &data, "Read a note", false);
    let page = evaluate(view, "page", args, &data);
    let folds = parts(&page.blocks, "Fold");
    assert_eq!(folds.len(), 2);
    assert_eq!(string(folds[0], "text"), "A current session note.");
    assert_eq!(string(folds[1], "text"), output);
    assert!(
        parts(&page.blocks, "Fact")
            .iter()
            .any(|fact| string(fact, "label") == "Current status"
                && string(fact, "value") == "active")
    );
}

pub(super) fn assert_failed_read_falls_back(view: &ViewManifest, failure: Value) {
    let output = "Previously delivered: the original workspace observation.";
    let data = projection(
        output,
        fixtures::record(ToolView::Memory),
        None,
        Some(json!({"memories":{"status":"failed","code":failure["code"]}})),
        false,
    );
    fallback(
        view,
        &json!({"action":"get","content":"","category":"","ids":[7]}),
        &data,
        output,
        true,
    );
}

pub(super) fn assert_expansion_page(
    view: &ViewManifest,
    args: &Value,
    output: &str,
    record: Value,
) {
    let data = projection(output, record, None, None, false);
    fallback(view, args, &data, output, false);
}

fn checked_samples(name: &str, tool: ToolView, pin: &str, manifest: &ViewManifest) -> Value {
    let example = example(tool);
    let binding = manifest.tool.as_ref().unwrap();
    assert_eq!(binding.name, name);
    let pin_value = SchemaPin::parse(pin).unwrap();
    assert!(catalog::check_pin(&pin_value).is_ok(), "{pin}");
    let def = catalog::definition().tool(name).unwrap();
    assert_eq!(binding.semantics, def.semantics);
    assert!(catalog::current_schemas(def).any(|schema| schema == binding.input_schema));

    let mut green = fixtures::record(tool);
    green.as_object_mut().unwrap().remove("label");
    let red = serde_json::to_value(Record::<(), ()> {
        duration_ms: 12,
        outcome: Outcome::Error,
        common: Common {
            action: None,
            effect: Some(Effect::None),
            count: None,
        },
        label: Label::default(),
        fields: (),
    })
    .unwrap();
    for (record, outcome, verb) in [
        (
            &green,
            if matches!(tool, ToolView::Reduce | ToolView::Keep) {
                "partial"
            } else {
                "success"
            },
            example.verb,
        ),
        (&red, "error", example.neutral),
    ] {
        assert_eq!(record["outcome"], outcome);
        validate_record(record.as_object().unwrap(), &manifest.record_schema).unwrap();
        assert_eq!(summary(manifest, record), verb);
    }
    assert_eq!(summary(manifest, &Value::Null), example.neutral);
    let detail = fixtures::detail(tool);
    if let Some(detail) = &detail {
        validate_detail(detail.as_object().unwrap()).unwrap();
    }
    let read = fixtures::read(tool);
    let read_name = match tool {
        ToolView::Memory => Some("memories"),
        ToolView::Note => Some("notes"),
        _ => None,
    };
    assert_eq!(manifest.reads.len(), usize::from(read_name.is_some()));
    let reads = read_name.zip(read.as_ref()).map(|(name, reply)| {
        assert_eq!(manifest.reads[0].name.as_deref(), Some(name));
        assert_eq!(
            serde_json::to_value(&manifest.reads[0]).unwrap()["ids"],
            json!({"from":"record","field":"readIds"})
        );
        json!({name:{"status":"ready","value":reply}})
    });
    let good = projection(example.output, green.clone(), detail, reads, false);
    let fail = projection(example.failed, red, None, None, true);
    let legacy = projection(example.output, Value::Null, None, None, false);
    let reports = check_view(
        &manifest.template,
        &manifest.record_schema,
        &binding.input_schema,
    )
    .unwrap();
    let has_page = !matches!(tool, ToolView::Reduce | ToolView::Keep);
    assert_eq!(
        reports.iter().map(|report| report.slot).collect::<Vec<_>>(),
        if has_page {
            vec!["row", "page"]
        } else {
            vec!["row"]
        }
    );
    assert!(reports.iter().all(|report| report.passed()), "{reports:#?}");
    for report in reports {
        assert_eq!(manifest.template[report.slot]["reads"], json!([]));
    }
    let heights = row_heights(
        &manifest.template["row"],
        &manifest.record_schema,
        &binding.input_schema,
        &example.args,
        Some(&green),
        None,
    )
    .unwrap_or_else(|error| panic!("{pin} {name} row heights: {error}"));
    assert_eq!(
        heights
            .iter()
            .map(|height| height.width)
            .collect::<Vec<_>>(),
        [320, 720]
    );
    assert!(heights
        .iter()
        .all(|height| height.waiting == height.filled && height.filled == heights[0].filled));
    row_title(manifest, &example.args, &good, example.title, false);
    let neutral = if tool == ToolView::Expand {
        format!("{} · messages 120 to 245", example.neutral)
    } else {
        example.neutral.into()
    };
    row_title(manifest, &example.args, &fail, &neutral, true);
    row_title(manifest, &example.args, &legacy, &neutral, false);
    if has_page {
        fallback(
            manifest,
            &example.args,
            &legacy,
            example.output,
            read_name.is_some(),
        );
        fallback(
            manifest,
            &example.args,
            &fail,
            example.failed,
            read_name.is_some(),
        );
    }
    match tool {
        ToolView::Expand => {
            assert_eq!(green["cut"], true);
            assert_eq!(green["firstMessage"], 120);
            assert_eq!(green["lastMessage"], 121);
            fallback(manifest, &example.args, &good, example.output, false);
        }
        ToolView::Search => {
            let lexical = &good["detail"]["groups"][0]["lines"][0];
            assert_eq!(
                lexical,
                &json!({"text":"éclair and notes","how":"words","spans":[{"start":0,"end":7}]})
            );
            let semantic = &good["detail"]["groups"][4]["lines"][0];
            assert_eq!(
                semantic,
                &json!({"text":"A brief menu update","how":"meaning"})
            );
            let tree = evaluate(manifest, "page", &example.args, &good);
            let matches = parts(&tree.blocks, "Matches");
            assert_eq!(matches.len(), 1);
            let TreeValue::List(groups) = prop(matches[0], "groups") else {
                panic!("{matches:?}")
            };
            assert_eq!(groups.len(), 6);
            assert!(parts(&tree.blocks, "Fold").is_empty());
        }
        ToolView::Memory | ToolView::Note => {
            let (ids, current, missed) = if tool == ToolView::Memory {
                (json!(["7", "8"]), "Current memory text.", "8")
            } else {
                (json!(["9", "10"]), "Current note text.", "10")
            };
            assert_eq!(green["readIds"], ids);
            let page = evaluate(manifest, "page", &example.args, &good);
            let folds = parts(&page.blocks, "Fold");
            assert_eq!(folds.len(), 2);
            assert_eq!(string(folds[0], "text"), current);
            assert_eq!(string(folds[1], "text"), example.output);
            assert!(
                parts(&page.blocks, "Hint")
                    .iter()
                    .any(|hint| string(hint, "text")
                        == format!("Item {missed} is not available now."))
            );
        }
        _ => {}
    }
    json!({
        "manifest":manifest,
        "green":{"call":{"name":name,"arguments":example.args,"schema_pin":pin,"call_key":"fixture-green"}, "view":good},
        "red":{"call":{"name":name,"arguments":example.args,"schema_pin":pin,"call_key":"fixture-red"}, "view":fail},
        "legacy":{"call":{"name":name,"arguments":example.args}, "view":legacy},
    })
}

#[tokio::test]
async fn samples_match_the_published_views_and_checked_bytes() {
    use std::{fmt::Write as _, path::PathBuf};

    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let route = direct(&mut harness).await;
    let views = discover(&mut harness, route, &pins()).await;
    assert_eq!(views.views.len(), 8);
    assert!(matches!(views.views[UNKNOWN], ViewEntry::Unknown));
    let mut files = std::collections::BTreeMap::new();
    for (name, tool) in CASES {
        let variants = views
            .views
            .keys()
            .filter(|pin| SchemaPin::parse(pin).is_ok_and(|pin| pin.tool == name))
            .map(|pin| checked_samples(name, tool, pin, manifest(&views, pin)))
            .collect::<Vec<_>>();
        assert_eq!(variants.len(), if tool == ToolView::Note { 2 } else { 1 });
        let mut bytes = serde_json::to_vec_pretty(&json!({"variants":variants})).unwrap();
        bytes.push(b'\n');
        files.insert(format!("{name}.json"), bytes);
    }
    let mut checksums = String::new();
    for (name, bytes) in &files {
        writeln!(checksums, "{:x}  {name}", Sha256::digest(bytes)).unwrap();
    }
    files.insert("SHA256SUMS".into(), checksums.into_bytes());
    if let Some(path) = std::env::var_os("MC_REGENERATE_TOOL_VIEW_SAMPLES") {
        let path = PathBuf::from(path);
        std::fs::create_dir_all(&path).unwrap();
        for (name, bytes) in files {
            std::fs::write(path.join(name), bytes).unwrap();
        }
    } else {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-tool-views-v1");
        for (name, bytes) in files {
            assert_eq!(
                std::fs::read(path.join(&name)).unwrap(),
                bytes,
                "sample drift in {name}; see README.md for regeneration"
            );
        }
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}
