use crate::{
    reduce::SkipReason,
    tool_facts::{
        context::{self, ContextFacts, ReduceObservation, SkippedStamp},
        Collector,
    },
    tool_views::summary::{MemoryAction, NoteAction, SearchAction},
};

use super::*;

fn assert_row(tool: ToolView, data: Value, title: &str, failed: bool) {
    let tree = render(tool, "row", data);
    let [slot] = tree.blocks.as_slice() else {
        panic!("{tree:?}")
    };
    assert_eq!(parts(&tree.blocks, "Slot").next(), Some(slot));
    assert!(prop(slot, "needs").is_none());
    let mut headers = parts(&tree.blocks, "ToolHeader");
    let header = headers.next().unwrap();
    assert!(headers.next().is_none());
    assert_eq!(text(prop(header, "title").unwrap()), title, "{tool:?}");
    assert_eq!(prop(header, "failed"), Some(&TreeValue::Boolean(failed)));
}

fn answered(record: Value) -> Value {
    let mut data = call("answered", false);
    data["record"] = record;
    data
}

#[test]
fn neutral_rows_do_not_claim_success_without_an_answer() {
    for (tool, object) in all_tools().into_iter().zip([
        "stamping",
        "context retention",
        "earlier history · messages 120 to 245",
        "an archive search",
        "a memory operation",
        "a note operation",
    ]) {
        let wanted = format!("Requested {object}");
        let working = format!("Requesting {object}");
        assert_row(tool, call("running", false), &working, false);
        assert_row(tool, call("unanswered", false), &wanted, false);
        assert_row(tool, call("answered", false), &wanted, false);
        assert_row(tool, call("answered", true), &wanted, true);
        let error = record(
            tool,
            Outcome::Error,
            Common::<()> {
                effect: Some(Effect::None),
                ..Default::default()
            },
            (),
        );
        assert_row(tool, answered(error), &wanted, true);
    }
    let mut data = call("running", false);
    data["start"] = fixtures::search_start();
    assert_row(
        ToolView::Search,
        data,
        "Requesting an archive search · éclair",
        false,
    );
    let mut data = call("running", false);
    data["start"] = wire(ExpandSelector {
        tag: Some(7),
        ..Default::default()
    });
    assert_row(
        ToolView::Expand,
        data,
        "Requesting earlier history · tag 7",
        false,
    );

    let mut data = answered(fixtures::record(ToolView::Search));
    data["call"]["isError"] = json!(true);
    assert_row(
        ToolView::Search,
        data,
        "Requested an archive search · éclair",
        true,
    );
}

#[test]
fn context_rows_use_applied_counts_and_the_neutral_zero_stamp_cases() {
    for (tags, title) in [
        ((1..=12).collect::<Vec<_>>(), "Stamped 12 items"),
        (vec![5], "Stamped 1 item"),
    ] {
        let (record, _) = ReduceObservation::accepted(&tags, 0, true, vec![])
            .facts
            .into_record(12);
        assert_row(ToolView::Reduce, answered(wire(record)), title, false);
    }
    let (record, _) = ReduceObservation::accepted(&[5], 0, false, vec![])
        .facts
        .into_record(12);
    assert_row(
        ToolView::Reduce,
        answered(wire(record)),
        "Made no change · 1 item acknowledged",
        false,
    );
    let (record, _) = ReduceObservation::accepted(&[], 1, false, vec![])
        .facts
        .into_record(12);
    assert_row(
        ToolView::Reduce,
        answered(wire(record)),
        "Requested stamping · 1 from this call",
        false,
    );
    for (own, title) in [
        (0, "Requested stamping · 1 skipped"),
        (1, "Requested stamping · 1 from this call · 1 skipped"),
    ] {
        let mut observed = ReduceObservation::accepted(
            &[],
            own,
            false,
            vec![SkippedStamp::new(5, SkipReason::ProtectedNotice, 0..4)],
        );
        observed.retain_reply(None);
        let (record, _) = observed.facts.into_record(12);
        let wire = wire(record);
        assert_eq!(
            wire["outcome"],
            if own == 0 { "success" } else { "partial" }
        );
        assert_row(ToolView::Reduce, answered(wire), title, false);
    }

    for (kept, missing, title) in [
        ((1..=9).collect::<Vec<_>>(), vec![], "Kept 9 items"),
        (vec![5], vec![], "Kept 1 item"),
        (vec![], vec![5], "Kept context · 1 skipped"),
    ] {
        let mut collector = Collector::default();
        context::kept(&mut collector, &kept, &missing, &[]);
        let ContextFacts::Keep(facts) = collector.context.unwrap() else {
            panic!("keep facts")
        };
        let (record, _) = facts.into_record(12);
        let wire = wire(record);
        assert_eq!(wire["effect"], "applied");
        assert_row(ToolView::Keep, answered(wire), title, false);
    }
}

#[test]
fn expansion_rows_distinguish_requested_and_returned_ranges() {
    let selector = ExpandSelector {
        from_message: Some(109),
        to_message: Some(321),
        ..Default::default()
    };
    for (page, ok, title, failed) in [
        (
            ExpandPage {
                first_message: Some(120),
                last_message: Some(245),
                returned: Some(126),
                cut: Some(true),
                ..Default::default()
            },
            true,
            "Opened earlier history · messages 120 to 245",
            false,
        ),
        (
            ExpandPage::default(),
            true,
            "Requested earlier history · messages 109 to 321",
            false,
        ),
        (
            ExpandPage::default(),
            false,
            "Requested earlier history · messages 109 to 321",
            true,
        ),
    ] {
        let mut collector = Collector::default();
        context::expanded(&mut collector, selector.clone(), page, ok);
        let ContextFacts::Expand(facts) = collector.context.unwrap() else {
            panic!("expand facts")
        };
        let (record, _) = facts.into_record(12);
        assert_row(ToolView::Expand, answered(wire(record)), title, failed);
    }
}

#[test]
fn search_counts_survive_a_suppressed_label() {
    assert_row(
        ToolView::Search,
        answered(fixtures::record(ToolView::Search)),
        "Searched the archive · éclair · 6 results",
        false,
    );
    for (shown, title) in [
        (8, "Searched the archive · 8 results"),
        (1, "Searched the archive · 1 result"),
    ] {
        let wire = record(
            ToolView::Search,
            Outcome::Success,
            Common {
                action: Some(SearchAction::Search),
                effect: Some(Effect::None),
                count: Some(shown),
            },
            Search {
                shown: Some(shown),
                ..Default::default()
            },
        );
        assert_row(ToolView::Search, answered(wire), title, false);
    }
}

#[test]
fn item_rows_follow_observed_actions_not_the_input_or_the_body() {
    for (action, effect, title) in [
        (MemoryAction::Get, Effect::None, "Read a memory"),
        (MemoryAction::List, Effect::None, "Listed memories"),
        (MemoryAction::Write, Effect::Applied, "Saved a memory"),
        (
            MemoryAction::Review,
            Effect::Applied,
            "Sent a fact for review",
        ),
        (MemoryAction::Update, Effect::Applied, "Updated a memory"),
        (MemoryAction::Archive, Effect::Applied, "Archived a memory"),
        (MemoryAction::Merge, Effect::Applied, "Merged memories"),
        (MemoryAction::Restore, Effect::Applied, "Restored a memory"),
        (MemoryAction::Accept, Effect::Applied, "Accepted a change"),
        (MemoryAction::Keep, Effect::Applied, "Kept a memory"),
        (MemoryAction::Match, Effect::Applied, "Recognized a memory"),
    ] {
        let wire = record(
            ToolView::Memory,
            Outcome::Success,
            Common {
                action: Some(action),
                effect: Some(effect),
                count: Some(1),
            },
            Memory::default(),
        );
        assert_row(ToolView::Memory, answered(wire), title, false);
    }
    for (action, effect, title) in [
        (NoteAction::Read, Effect::None, "Read a note"),
        (NoteAction::Write, Effect::Applied, "Noted"),
        (NoteAction::Update, Effect::Applied, "Updated a note"),
        (NoteAction::Dismiss, Effect::Applied, "Dismissed a note"),
    ] {
        let wire = record(
            ToolView::Note,
            Outcome::Success,
            Common {
                action: Some(action),
                effect: Some(effect),
                count: Some(1),
            },
            Note::default(),
        );
        assert_row(ToolView::Note, answered(wire), title, false);
    }
    let synthetic = |action| {
        wire(Record {
            duration_ms: 12,
            outcome: Outcome::Success,
            common: Common {
                action: Some(action),
                effect: Some(Effect::Applied),
                count: Some(1),
            },
            label: Label {
                label: Some("Draft menu".into()),
            },
            fields: (),
        })
    };
    assert_row(
        ToolView::Note,
        answered(synthetic(NoteAction::Write)),
        "Noted · Draft menu",
        false,
    );
}
