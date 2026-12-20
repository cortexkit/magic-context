use std::fmt::Write as _;

use crate::tool_views::{
    record::{Common, Effect},
    summary::{KeepAction, MemoryAction, NoteAction, ReduceAction},
    ToolView,
};
use serde_json::json;

#[derive(serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Icon {
    Stamp,
    Reader,
    Search,
    Memory,
    Checklist,
}

pub(super) fn source(tool: ToolView) -> String {
    let icon = match tool {
        ToolView::Reduce | ToolView::Keep => Icon::Stamp,
        ToolView::Expand => Icon::Reader,
        ToolView::Search => Icon::Search,
        ToolView::Memory => Icon::Memory,
        ToolView::Note => Icon::Checklist,
    };
    let summary = tool.summary();
    let neutral = summary.cases.last().expect("neutral summary case");
    let mut source = format!(
        r#"export const failed = view.call.isError == true || view.record.outcome == "error"
export const count = view.record.count ?? 0
export const label = Text((view.record == null ? view.start.label : view.record.label) ?? "")
export const labelSegment = label == "" ? "" : " · " + label
export const verb = failed ? {requested} : view.call.phase == "running" ? {requesting} : view.call.phase != "answered" ? {requested} : "#,
        requested = json!(neutral.verb),
        requesting = json!(neutral.now),
    );
    for case in &summary.cases[..summary.cases.len() - 1] {
        let when = case.when.as_ref().expect("routed summary case");
        let title = title_for(tool, &when.field, &when.is, &case.verb);
        write!(
            source,
            "view.record.{} == {} ? ({}) : ",
            when.field, when.is, title
        )
        .expect("write row source");
    }
    writeln!(source, "{}", json!(neutral.verb)).expect("write row fallback");
    if tool == ToolView::Reduce {
        writeln!(
            source,
            "export const noop = view.record.{} == {}",
            Common::<()>::EFFECT,
            json!(Effect::Noop)
        )
        .expect("write reduce effect check");
    }
    source.push_str(segments(tool));
    write!(
        source,
        r#"
<Slot width="fill">
<ToolHeader icon={icon} title={{verb + segments}} failed={{failed}} />
</Slot>
"#,
        icon = json!(icon),
    )
    .expect("write row header");
    source
}

fn title_for(tool: ToolView, field: &str, value: &serde_json::Value, verb: &str) -> String {
    if field != Common::<()>::ACTION {
        return json!(verb).to_string();
    }
    match tool {
        ToolView::Reduce if *value == json!(ReduceAction::Drop) => {
            r#"count == 0 ? "Requested stamping" : "Stamped " + Text(count) + (count == 1 ? " item" : " items")"#.into()
        }
        ToolView::Keep if *value == json!(KeepAction::Keep) => {
            r#"count == 0 ? "Kept context" : "Kept " + Text(count) + (count == 1 ? " item" : " items")"#.into()
        }
        ToolView::Memory if *value == json!(MemoryAction::Get) => {
            r#"count == 1 ? "Read a memory" : "Read memories""#.into()
        }
        ToolView::Memory if *value == json!(MemoryAction::Archive) => {
            r#"count == 1 ? "Archived a memory" : "Archived memories""#.into()
        }
        ToolView::Note if *value == json!(NoteAction::Read) => {
            r#"count == 1 ? "Read a note" : "Read notes""#.into()
        }
        ToolView::Note if *value == json!(NoteAction::Write) => r#""Noted""#.into(),
        ToolView::Note if *value == json!(NoteAction::Dismiss) => {
            r#"count == 1 ? "Dismissed a note" : "Dismissed notes""#.into()
        }
        _ => json!(verb).to_string(),
    }
}

fn segments(tool: ToolView) -> &'static str {
    match tool {
        ToolView::Reduce => {
            r#"export const skipped = view.record.skipped ?? 0
export const own = view.record.selfCount ?? 0
export const acknowledged = !failed && view.call.phase == "answered" && noop && count > 0 ? " · " + Text(count) + (count == 1 ? " item acknowledged" : " items acknowledged") : ""
export const segments = acknowledged + (own > 0 ? " · " + Text(own) + " from this call" : "") + (skipped > 0 ? " · " + Text(skipped) + " skipped" : "")
"#
        }
        ToolView::Keep => {
            r#"export const skipped = (view.record.notFound ?? 0) + (view.record.overLimit ?? 0)
export const segments = skipped > 0 ? " · " + Text(skipped) + " skipped" : ""
"#
        }
        ToolView::Expand => {
            r#"export const first = view.record.firstMessage
export const last = view.record.lastMessage
export const from = view.record.fromMessage ?? view.start.fromMessage ?? input.message ?? input.start
export const to = view.record.toMessage ?? view.start.toMessage ?? input.message ?? input.end
export const tag = view.record.tag ?? view.start.tag
export const segments = !failed && view.call.phase == "answered" && first != null && last != null ? (first == last ? " · message " + Text(first) : " · messages " + Text(first) + " to " + Text(last)) : (tag != null ? " · tag " + Text(tag) : from != null && to != null ? (from == to ? " · message " + Text(from) : " · messages " + Text(from) + " to " + Text(to)) : "")
"#
        }
        ToolView::Search => {
            r#"export const shown = view.record.shown
export const segments = labelSegment + (!failed && view.call.phase == "answered" && shown != null ? " · " + Text(shown) + (shown == 1 ? " result" : " results") : "")
"#
        }
        ToolView::Memory | ToolView::Note => {
            r#"export const segments = failed ? "" : labelSegment
"#
        }
    }
}
