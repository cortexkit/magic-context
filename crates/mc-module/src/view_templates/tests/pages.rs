use crate::tool_views::{
    detail::{Cut, SearchDetail},
    read::{ReadError, ReadReply},
    summary::{MemoryAction, NoteAction},
};

use super::*;

pub(super) fn assert_stored_reply(page: &Tree, reply: &str) {
    let folds: Vec<_> = parts(&page.blocks, "Fold").collect();
    assert_eq!(folds.len(), 1, "{page:?}");
    assert_eq!(text(prop(folds[0], "text").unwrap()), reply);
    assert_eq!(prop(folds[0], "markdown"), Some(&TreeValue::Boolean(false)));
}

fn answered(tool: ToolView) -> Value {
    let mut call = call("answered", false);
    call["record"] = fixtures::record(tool);
    call["output"] = json!(sample(tool).2);
    call
}

fn has_hint(page: &Tree, needle: &str) -> bool {
    parts(&page.blocks, "Hint").any(|part| text(prop(part, "text").unwrap()).contains(needle))
}

#[test]
fn expansion_page_uses_only_the_delivered_plain_text() {
    let tool = ToolView::Expand;
    let mut data = answered(tool);
    data["detail"] = json!({"text":"not the delivered history"});
    let page = render(tool, "page", data);
    assert_stored_reply(&page, sample(tool).2);
    assert!(!format!("{page:?}").contains("not the delivered history"));
}

#[test]
fn search_page_draws_serialized_groups_and_preserves_byte_spans() {
    let tool = ToolView::Search;
    let mut data = answered(tool);
    data["detail"] = fixtures::detail(tool).unwrap();
    let page = render(tool, "page", data);
    let matches = parts(&page.blocks, "Matches").next().unwrap();
    let TreeValue::List(groups) = prop(matches, "groups").unwrap() else {
        panic!("{matches:?}")
    };
    assert_eq!(groups.len(), 6);
    let line = |index: usize| {
        let TreeValue::List(lines) = member(&groups[index], "lines").unwrap() else {
            panic!("{groups:?}")
        };
        assert_eq!(lines.len(), 1);
        &lines[0]
    };
    let TreeValue::List(spans) = member(line(0), "spans").unwrap() else {
        panic!("{groups:?}")
    };
    assert_eq!(spans.len(), 1);
    assert_eq!(member(&spans[0], "start"), Some(&number(0)));
    assert_eq!(member(&spans[0], "end"), Some(&number(7)));
    assert_eq!(text(member(line(0), "text").unwrap()), "éclair and notes");
    assert_eq!(text(member(line(4), "how").unwrap()), "meaning");
    assert!(member(line(4), "spans").is_none());
    assert!(parts(&page.blocks, "Fold").next().is_none());
    assert!(!format!("{page:?}").contains("private query sentinel"));
}

fn member<'a>(value: &'a TreeValue, name: &str) -> Option<&'a TreeValue> {
    let TreeValue::Record(fields) = value else {
        panic!("{value:?}")
    };
    fields
        .iter()
        .find(|(key, _)| key.as_str() == name)
        .map(|(_, value)| value)
}

fn number(value: i128) -> TreeValue {
    TreeValue::Number(occipital_lang::Decimal::from_integer(value).unwrap())
}

#[test]
fn cut_search_detail_counts_only_its_groups_and_says_it_is_partial() {
    let tool = ToolView::Search;
    let mut data = answered(tool);
    let hits = fixtures::search_hits().into_iter().take(2).collect();
    data["detail"] = wire(SearchDetail::new(hits, Some(Cut::new(Some(4), None))).unwrap());
    let page = render(tool, "page", data);
    let matches = parts(&page.blocks, "Matches").next().unwrap();
    assert_eq!(prop(matches, "shown"), Some(&number(2)));
    assert_eq!(prop(matches, "total"), Some(&number(8)));
    assert!(has_hint(&page, "Only part of the match detail was kept"));
}

#[test]
fn absent_zero_failed_and_oversized_search_parts_fall_back_to_the_reply() {
    let tool = ToolView::Search;
    let mut expired = answered(tool);
    expired["detail"] = Value::Null;
    let mut zero = answered(tool);
    zero["record"][Search::SHOWN] = json!(0);
    let mut failed = answered(tool);
    failed["call"]["isError"] = json!(true);
    failed["detail"] = fixtures::detail(tool).unwrap();
    let mut oversized = answered(tool);
    let mut hits = fixtures::search_hits();
    for hit in &mut hits {
        hit.group.lines[0].text = "a".repeat(50_000);
    }
    oversized["detail"] = wire(SearchDetail::new(hits, None).unwrap());

    for (data, unavailable) in [
        (expired, true),
        (zero, false),
        (failed, false),
        (oversized, true),
    ] {
        let page = render(tool, "page", data);
        assert!(parts(&page.blocks, "Matches").next().is_none());
        assert_eq!(has_hint(&page, "Match detail is unavailable"), unavailable);
        assert_stored_reply(&page, sample(tool).2);
        assert!(!format!("{page:?}").contains("private query sentinel"));
    }
}

fn read_status(tool: ToolView, data: &mut Value, status: Value) {
    let read = tool.reads().pop().unwrap();
    let declared = wire(&read);
    assert_eq!(declared["ids"], json!({"from":"record","field":"readIds"}));
    assert_eq!(template(tool)["page"]["reads"], json!([]));
    data["reads"][read.name.unwrap()] = status;
}

#[test]
fn declared_reads_render_serialized_current_items_and_individual_misses() {
    for (tool, current, missed_id, facts) in [
        (
            ToolView::Memory,
            "Current memory text.",
            "8",
            &["mc:unmapped", "project"][..],
        ),
        (ToolView::Note, "Current note text.", "10", &["pending"][..]),
    ] {
        let mut data = answered(tool);
        data["detail"] = fixtures::detail(tool).unwrap();
        read_status(
            tool,
            &mut data,
            json!({"status":"ready", "value": fixtures::read(tool).unwrap()}),
        );
        let page = render(tool, "page", data);
        let folds: Vec<_> = parts(&page.blocks, "Fold").collect();
        assert_eq!(folds.len(), 2);
        assert_eq!(text(prop(folds[0], "text").unwrap()), current);
        assert_eq!(text(prop(folds[1], "text").unwrap()), sample(tool).2);
        assert!(has_hint(&page, "Stored tool reply"));
        let fact_parts: Vec<_> = parts(&page.blocks, "Fact").collect();
        assert_eq!(
            text(prop(fact_parts[0], "label").unwrap()),
            "Current text for item"
        );
        assert_eq!(
            fact_parts[1..]
                .iter()
                .map(|part| text(prop(part, "value").unwrap()))
                .collect::<Vec<_>>(),
            facts
        );
        assert!(has_hint(
            &page,
            &format!("Item {missed_id} is not available now")
        ));
        assert!(!has_hint(&page, "Current text is unavailable"));
    }
}

#[test]
fn long_notes_and_the_stored_reply_pass_through_without_rebuilding_strings() {
    use crate::tool_views::read::{NoteFacts, ReadItem};

    // One note is longer than a template-created string can be. Together
    // with the stored reply these notes also exceed the text-node limit.
    let tool = ToolView::Note;
    let mut data = answered(tool);
    let reply = "r".repeat(50_000);
    data["output"] = json!(reply);
    let ids = ["1", "2", "3", "4", "5"];
    data["record"]["ids"] = json!(ids);
    data["record"]["readIds"] = json!(ids);
    data["record"]["count"] = json!(ids.len());
    validate_record(data["record"].as_object().unwrap(), &tool.record_schema()).unwrap();
    let notes = [
        "a".repeat(70_000),
        "b".repeat(55_000),
        "c".repeat(55_000),
        "d".repeat(55_000),
    ];
    let mut items: Vec<_> = ids
        .iter()
        .zip(&notes)
        .map(|(id, text)| ReadItem::Found {
            id: (*id).into(),
            text: text.clone(),
            facts: NoteFacts {
                status: Some("active".into()),
            },
        })
        .collect();
    items.push(ReadItem::Missing { id: "5".into() });
    let read = wire(ReadReply { items });
    assert!(serde_json::to_vec(&read).unwrap().len() < 256 * 1024);
    read_status(tool, &mut data, json!({"status":"ready", "value":read}));
    let page = render(tool, "page", data);
    assert!(has_hint(&page, "Item 5 is not available now"));
    let mut folds = parts(&page.blocks, "Fold");
    for expected in notes.iter().chain([&reply]) {
        let value = text(prop(folds.next().unwrap(), "text").unwrap());
        assert!(
            value == expected,
            "expected {} bytes, got {}",
            expected.len(),
            value.len()
        );
    }
    assert!(folds.next().is_none());
}

#[test]
fn absent_failed_and_unsupported_reads_keep_the_stored_reply() {
    for tool in [ToolView::Memory, ToolView::Note] {
        let unavailable = answered(tool);
        let mut refused = answered(tool);
        let error = subc_protocol::ErrorBody::from(ReadError::ScopeUnavailable);
        read_status(
            tool,
            &mut refused,
            json!({"status":"failed", "code":error.code}),
        );
        let mut tool_error = refused.clone();
        tool_error["record"] = record(
            tool,
            Outcome::Error,
            Common::<()> {
                effect: Some(Effect::None),
                ..Default::default()
            },
            (),
        );
        let mut large_list = answered(tool);
        let common = |action| Common {
            action: Some(action),
            effect: Some(Effect::None),
            count: Some(100),
        };
        large_list["record"] = match tool {
            ToolView::Memory => record(
                tool,
                Outcome::Success,
                common(MemoryAction::List),
                Memory::default(),
            ),
            _ => record(
                tool,
                Outcome::Success,
                Common {
                    action: Some(NoteAction::Read),
                    effect: Some(Effect::None),
                    count: Some(100),
                },
                Note::default(),
            ),
        };
        let mut no_items = answered(tool);
        let empty = wire(ReadReply::<()> { items: vec![] });
        read_status(tool, &mut no_items, json!({"status":"ready","value":empty}));

        for data in [unavailable, refused, tool_error, large_list, no_items] {
            let page = render(tool, "page", data);
            assert_stored_reply(&page, sample(tool).2);
            assert!(has_hint(&page, "Current text is unavailable"));
            assert!(!has_hint(&page, "Item "));
            assert!(!format!("{page:?}").contains("private "));
        }
    }
}
