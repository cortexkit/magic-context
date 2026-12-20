use cortexkit_role_tool_provider::views::{Summary, SummaryCase, SummaryWhen};
use serde::Serialize;
use serde_json::json;

use super::{
    record::{Common, Effect},
    ToolView,
};

fn case(verb: &str, now: &str, kind: &str) -> SummaryCase {
    let mut case = SummaryCase::new(verb, now);
    case.kind = Some(kind.into());
    case
}

macro_rules! actions {
    ($name:ident { $($variant:ident = $code:literal => ($verb:literal, $now:literal, $kind:literal)),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, Serialize)]
        pub(crate) enum $name {
            $(#[serde(rename = $code)] $variant,)+
        }

        impl $name {
            fn cases() -> impl IntoIterator<Item = SummaryCase> {
                [$({
                    let mut case = case($verb, $now, $kind);
                    case.when = Some(SummaryWhen::new(Common::<Self>::ACTION, json!(Self::$variant)));
                    case
                }),+]
            }
        }
    };
}

actions!(ReduceAction {
    Drop = "drop" => ("Stamped items", "Stamping items", "housekeeping"),
});

actions!(KeepAction {
    Keep = "keep" => ("Kept context", "Keeping context", "housekeeping"),
});

actions!(ExpandAction {
    Expand = "ctx_expand" => ("Opened earlier history", "Opening earlier history", "read"),
});

actions!(SearchAction {
    Search = "ctx_search" => ("Searched the archive", "Searching the archive", "read"),
});

actions!(MemoryAction {
    Get = "get" => ("Read memories", "Reading memories", "read"),
    List = "list" => ("Listed memories", "Listing memories", "read"),
    Write = "write" => ("Saved a memory", "Saving a memory", "edit"),
    Review = "review" => ("Sent a fact for review", "Sending a fact for review", "edit"),
    Update = "update" => ("Updated a memory", "Updating a memory", "edit"),
    Archive = "archive" => ("Archived memories", "Archiving memories", "edit"),
    Merge = "merge" => ("Merged memories", "Merging memories", "edit"),
    Restore = "restore" => ("Restored a memory", "Restoring a memory", "edit"),
    Accept = "accept" => ("Accepted a change", "Accepting a change", "edit"),
    Keep = "keep" => ("Kept a memory", "Keeping a memory", "edit"),
    Match = "match" => ("Recognized a memory", "Checking a memory", "edit"),
});

actions!(NoteAction {
    Read = "read" => ("Read notes", "Reading notes", "read"),
    Write = "write" => ("Saved a note", "Saving a note", "edit"),
    Update = "update" => ("Updated a note", "Updating a note", "edit"),
    Dismiss = "dismiss" => ("Dismissed notes", "Dismissing notes", "edit"),
});

pub(super) fn for_tool(tool: ToolView) -> Summary {
    let (object, fallback, mutation) = match tool {
        ToolView::Reduce => ("stamping", "housekeeping", "housekeeping"),
        ToolView::Keep => ("context retention", "housekeeping", "housekeeping"),
        ToolView::Expand => ("earlier history", "read", "read"),
        ToolView::Search => ("an archive search", "read", "read"),
        ToolView::Memory => ("a memory operation", "other", "edit"),
        ToolView::Note => ("a note operation", "other", "edit"),
    };
    let mut cases: Vec<SummaryCase> = [
        (Effect::Noop, "Made no change", "Checking for changes"),
        (Effect::Replayed, "Reused a result", "Reusing a result"),
    ]
    .into_iter()
    .map(|(effect, verb, now)| {
        let mut case = case(verb, now, mutation);
        case.when = Some(SummaryWhen::new(Common::<()>::EFFECT, json!(effect)));
        case
    })
    .collect();
    match tool {
        ToolView::Reduce => cases.extend(ReduceAction::cases()),
        ToolView::Keep => cases.extend(KeepAction::cases()),
        ToolView::Expand => cases.extend(ExpandAction::cases()),
        ToolView::Search => cases.extend(SearchAction::cases()),
        ToolView::Memory => cases.extend(MemoryAction::cases()),
        ToolView::Note => cases.extend(NoteAction::cases()),
    }
    cases.push(case(
        &format!("Requested {object}"),
        &format!("Requesting {object}"),
        fallback,
    ));
    Summary::new(cases)
}
