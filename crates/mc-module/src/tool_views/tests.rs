use cortexkit_role_tool_display::{
    schema::{validate_detail, validate_record, validate_start},
    InvalidParams,
};
use cortexkit_role_tool_provider::views::{Summary, SummaryCase, ViewManifest};
use serde_json::{json, to_value, Value};
use subc_protocol::ErrorBody;

use super::{
    detail::{Cut, SearchDetail},
    fixtures,
    read::{NoteFacts, ReadError, ReadItem},
    record::*,
    summary::*,
    ToolView, TEMPLATE_REVISION,
};

const TOOLS: [ToolView; 6] = [
    ToolView::Reduce,
    ToolView::Keep,
    ToolView::Expand,
    ToolView::Search,
    ToolView::Memory,
    ToolView::Note,
];

#[test]
fn revision_one_schemas_and_summaries_validate() {
    let contracts = [
        (
            "mc_ctx_reduce",
            json!({"ranges":"id", "selfCount":"integer", "skipped":"integer", "skipReasons":"code"}),
        ),
        (
            "mc_ctx_keep",
            json!({"ranges":"id", "notFound":"integer", "overLimit":"integer"}),
        ),
        (
            "mc_ctx_expand",
            json!({"tag":"integer", "fromMessage":"integer", "toMessage":"integer", "firstMessage":"integer", "lastMessage":"integer", "returned":"integer", "offset":"integer", "more":"boolean", "cut":"boolean", "unsent":"boolean"}),
        ),
        (
            "mc_ctx_search",
            json!({"shown":"integer", "total":"integer", "hiddenVisible":"integer"}),
        ),
        (
            "mc_ctx_memory",
            json!({"ids":"id", "readIds":"id", "categories":"id", "levels":"code", "survivor":"id", "merged":"id", "archiveReason":"label"}),
        ),
        (
            "mc_ctx_note",
            json!({"ids":"id", "readIds":"id", "status":"code"}),
        ),
    ];
    for (tool, (name, specific)) in TOOLS.into_iter().zip(contracts) {
        let schema = tool.record_schema();
        let summary = tool.summary();
        schema
            .validate()
            .unwrap_or_else(|error| panic!("{name} schema: {error}"));
        summary
            .validate_for(&schema)
            .unwrap_or_else(|error| panic!("{name} summary: {error}"));

        let common = json!({"action":"code", "effect":"code", "label":"label", "count":"integer"});
        let fields = specific
            .as_object()
            .unwrap()
            .iter()
            .chain(common.as_object().unwrap())
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(
            to_value(&schema).unwrap(),
            json!({"name":name, "revision":1, "fields":Value::Object(fields)})
        );
        validate_record(fixtures::record(tool).as_object().unwrap(), &schema).unwrap();

        let minimal = json!({"durationMs":0,"outcome":"success"});
        validate_record(minimal.as_object().unwrap(), &schema).unwrap();
        for invalid in [
            json!({"outcome":"success"}),
            json!({"durationMs":0}),
            json!({"durationMs":-1,"outcome":"success"}),
            json!({"durationMs":0,"outcome":"success","label":null}),
            json!({"durationMs":0,"outcome":"success","label":[]}),
        ] {
            assert!(
                validate_record(invalid.as_object().unwrap(), &schema).is_err(),
                "{name}: {invalid}"
            );
        }

        let manifest = ViewManifest::new(schema, tool.reads(), Value::Null)
            .with_template_revision(TEMPLATE_REVISION);
        let manifest = to_value(manifest).unwrap();
        assert_eq!(manifest["template_revision"], 1);
        let reads = match tool {
            ToolView::Memory => {
                json!([{"op":"view.memories", "name":"memories", "ids":{"from":"record", "field":"readIds"}}])
            }
            ToolView::Note => {
                json!([{"op":"view.notes", "name":"notes", "ids":{"from":"record", "field":"readIds"}}])
            }
            _ => json!([]),
        };
        assert_eq!(manifest["reads"], reads);
    }
}

fn selected<'a>(summary: &'a Summary, body: &Value) -> &'a SummaryCase {
    summary
        .cases
        .iter()
        .find(|case| {
            case.when
                .as_ref()
                .is_none_or(|when| body[&when.field] == when.is)
        })
        .unwrap()
}

#[test]
fn summaries_use_effect_then_action_then_neutral_words() {
    let action_cases: [&[(&str, &str, &str, &str)]; 6] = [
        &[("drop", "Stamped items", "Stamping items", "housekeeping")],
        &[("keep", "Kept context", "Keeping context", "housekeeping")],
        &[(
            "ctx_expand",
            "Opened earlier history",
            "Opening earlier history",
            "read",
        )],
        &[(
            "ctx_search",
            "Searched the archive",
            "Searching the archive",
            "read",
        )],
        &[
            ("get", "Read memories", "Reading memories", "read"),
            ("list", "Listed memories", "Listing memories", "read"),
            ("write", "Saved a memory", "Saving a memory", "edit"),
            (
                "review",
                "Sent a fact for review",
                "Sending a fact for review",
                "edit",
            ),
            ("update", "Updated a memory", "Updating a memory", "edit"),
            ("archive", "Archived memories", "Archiving memories", "edit"),
            ("merge", "Merged memories", "Merging memories", "edit"),
            ("restore", "Restored a memory", "Restoring a memory", "edit"),
            ("accept", "Accepted a change", "Accepting a change", "edit"),
            ("keep", "Kept a memory", "Keeping a memory", "edit"),
            ("match", "Recognized a memory", "Checking a memory", "edit"),
        ],
        &[
            ("read", "Read notes", "Reading notes", "read"),
            ("write", "Saved a note", "Saving a note", "edit"),
            ("update", "Updated a note", "Updating a note", "edit"),
            ("dismiss", "Dismissed notes", "Dismissing notes", "edit"),
        ],
    ];
    let neutral = [
        ("stamping", "housekeeping"),
        ("context retention", "housekeeping"),
        ("earlier history", "read"),
        ("an archive search", "read"),
        ("a memory operation", "other"),
        ("a note operation", "other"),
    ];
    for ((tool, actions), (object, fallback)) in TOOLS.into_iter().zip(action_cases).zip(neutral) {
        let summary = tool.summary();
        assert_eq!(summary.cases.len(), actions.len() + 3);
        let first = &summary.cases[0];
        assert_eq!(
            to_value(&first.when).unwrap(),
            json!({"field":"effect","is":"noop"})
        );
        assert_eq!(
            (&*first.verb, &*first.now),
            ("Made no change", "Checking for changes")
        );
        let second = &summary.cases[1];
        assert_eq!(
            to_value(&second.when).unwrap(),
            json!({"field":"effect","is":"replayed"})
        );
        assert_eq!(
            (&*second.verb, &*second.now),
            ("Reused a result", "Reusing a result")
        );
        assert_eq!(
            first.display_kind(),
            if fallback == "other" {
                "edit"
            } else {
                fallback
            }
        );
        assert_eq!(first.display_kind(), second.display_kind());

        for (case, &(action, verb, now, kind)) in summary.cases.iter().skip(2).zip(actions) {
            assert_eq!(
                to_value(&case.when).unwrap(),
                json!({"field":"action","is":action})
            );
            assert_eq!(
                (&*case.verb, &*case.now, case.display_kind()),
                (verb, now, kind)
            );
        }
        let last = summary.cases.last().unwrap();
        assert!(last.when.is_none());
        assert_eq!(last.verb, format!("Requested {object}"));
        assert_eq!(last.now, format!("Requesting {object}"));
        assert_eq!(last.display_kind(), fallback);
        assert!(summary.cases.iter().all(|case| {
            case.same.is_none() && case.one.is_none() && case.many.is_none() && case.what.is_none()
        }));

        let record = fixtures::record(tool);
        assert!(std::ptr::eq(
            selected(&summary, &record),
            &summary.cases[2 + actions
                .iter()
                .position(|(action, _, _, _)| record["action"] == *action)
                .unwrap()]
        ));
        assert!(std::ptr::eq(selected(&summary, &Value::Null), last));
    }

    let reduce = ToolView::Reduce.summary();
    for (effect, verb) in [
        (Effect::Noop, "Made no change"),
        (Effect::Replayed, "Reused a result"),
    ] {
        let value = to_value(Record {
            duration_ms: 0,
            outcome: Outcome::Success,
            common: Common {
                action: Some(ReduceAction::Drop),
                effect: Some(effect),
                count: Some(1),
            },
            label: Label::default(),
            fields: Reduce::default(),
        })
        .unwrap();
        assert_eq!(selected(&reduce, &value).verb, verb);
    }
    let memory = ToolView::Memory.summary();
    for (action, effect, outcome, count, verb) in [
        (
            Some(MemoryAction::List),
            Effect::None,
            Outcome::Success,
            Some(100),
            "Listed memories",
        ),
        (
            Some(MemoryAction::Match),
            Effect::Applied,
            Outcome::Success,
            Some(1),
            "Recognized a memory",
        ),
        (
            None,
            Effect::None,
            Outcome::Error,
            None,
            "Requested a memory operation",
        ),
    ] {
        let value = to_value(Record {
            duration_ms: 0,
            outcome,
            common: Common {
                action,
                effect: Some(effect),
                count,
            },
            label: Label::default(),
            fields: Memory::default(),
        })
        .unwrap();
        validate_record(
            value.as_object().unwrap(),
            &ToolView::Memory.record_schema(),
        )
        .unwrap();
        assert_eq!(selected(&memory, &value).verb, verb);
    }
}

#[test]
fn start_facts_are_the_same_fields_in_records() {
    for (view, start) in [
        (
            ToolView::Expand,
            to_value(fixtures::expand_selector()).unwrap(),
        ),
        (ToolView::Search, fixtures::search_start()),
    ] {
        validate_start(start.as_object().unwrap(), &view.record_schema()).unwrap();
        let record = fixtures::record(view);
        for (field, value) in start.as_object().unwrap() {
            assert_eq!(&record[field], value);
        }
        assert!(start.get("action").is_none());
    }
}

#[test]
fn detail_fixtures_omit_unobserved_facts_and_cut_whole_search_hits() {
    for view in TOOLS {
        if let Some(detail) = fixtures::detail(view) {
            validate_detail(detail.as_object().unwrap()).unwrap();
            assert!(detail.get("truncated").is_none());
        } else {
            assert_eq!(view, ToolView::Expand);
        }
    }
    let reduce = fixtures::detail(ToolView::Reduce).unwrap();
    assert_eq!(
        reduce,
        json!({
            "ranges":["3-5"],
            "skipped":[{"range":"6","reason":"protected_notice"}, {"range":"7","reason":"protected_file"},
                       {"range":"8","reason":"provider_framing"}, {"range":"9","reason":"before_cut"}],
        })
    );
    let keep = fixtures::detail(ToolView::Keep).unwrap();
    assert_eq!(
        keep,
        json!({"ranges":["3","5"], "notFound":["20"], "overLimit":["6"]})
    );
    assert_eq!(
        fixtures::detail(ToolView::Memory).unwrap()["items"][1],
        json!({"id":"8","facts":{}})
    );
    assert_eq!(
        fixtures::detail(ToolView::Note).unwrap()["items"][0],
        json!({"id":"9","facts":{"status":"pending"},"age":"5m"})
    );

    let full = fixtures::detail(ToolView::Search).unwrap();
    let mut hits = fixtures::search_hits();
    hits.truncate(5);
    let cut = SearchDetail::new(hits, Some(Cut::new(Some(1), None))).unwrap();
    let cut = to_value(cut).unwrap();
    validate_detail(cut.as_object().unwrap()).unwrap();
    assert_eq!(cut["truncated"], true);
    assert_eq!(cut["omittedItems"], 1);
    assert!(cut.get("omittedBytes").is_none());
    for path in ["hits", "groups"] {
        assert_eq!(
            cut[path].as_array().unwrap().as_slice(),
            &full[path].as_array().unwrap()[..5]
        );
    }
    assert_eq!(
        cut["hits"][0],
        json!({"source":"memory", "locator":{"id":"7"}, "score":0.75, "date":"2026-03-04"})
    );
    assert_eq!(
        cut["groups"][0],
        json!({"title":"Memory 7", "lines":[{
            "text":"éclair and notes", "spans":[{"start":0,"end":7}], "how":"words",
        }]})
    );
    assert_eq!(
        cut["groups"][1]["lines"][0],
        json!({"text":"A brief menu update"})
    );
    assert_eq!(cut["hits"][4]["locator"], json!({"title":"Earlier work"}));
    assert_eq!(
        cut["groups"][4]["lines"][0],
        json!({"text":"A brief menu update","how":"meaning"})
    );
    assert_eq!(fixtures::record(ToolView::Search)["shown"], 6);
    assert!(SearchDetail::new(vec![], None).is_none());
    let item = fixtures::search_hits().pop().unwrap();
    assert!(SearchDetail::new(vec![item.clone(); 200], None).is_some());
    assert!(SearchDetail::new(vec![item; 201], None).is_none());
}

#[test]
fn read_fixtures_keep_order_and_expose_only_the_typed_reply_or_error() {
    for (view, expected) in [
        (
            ToolView::Memory,
            json!({"items":[
                {"id":"7","found":true,"text":"Current memory text.","facts":{"category":"mc:unmapped","level":"project"}},
                {"id":"8","found":false},
            ]}),
        ),
        (
            ToolView::Note,
            json!({"items":[
                {"id":"9","found":true,"text":"Current note text.","facts":{"status":"pending"}},
                {"id":"10","found":false},
            ]}),
        ),
    ] {
        let reply = fixtures::read(view).unwrap();
        assert_eq!(reply, expected);
        let ids = reply["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].clone())
            .collect();
        assert_eq!(fixtures::record(view)["readIds"], Value::Array(ids));
    }
    let unknown_facts = to_value(ReadItem::Found {
        id: "9".into(),
        text: "Current note text.".into(),
        facts: NoteFacts::default(),
    })
    .unwrap();
    assert_eq!(unknown_facts["facts"], json!({}));

    for (error, code, detail) in [
        (ReadError::Denied, "display_read_denied", None),
        (ReadError::ScopeUnavailable, "view_scope_unavailable", None),
        (ReadError::TooLarge, "view_read_too_large", None),
        (
            ReadError::InvalidParams(InvalidParams::new("ids[0]")),
            "invalid_params",
            Some(json!({"field":"ids[0]"})),
        ),
    ] {
        let wire = to_value(ErrorBody::from(error)).unwrap();
        assert_eq!(wire["code"], code);
        assert_eq!(wire.get("detail"), detail.as_ref());
        assert!(wire.get("items").is_none());
    }
}
