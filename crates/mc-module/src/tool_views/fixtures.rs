//! Synthetic payloads built from the same serializers as the provider bindings.

use serde::Serialize;
use serde_json::{to_value, Value};

use super::{detail::*, read::*, record::*, summary::*, ToolView};

fn wire(value: impl Serialize) -> Value {
    to_value(value).expect("serialize view fixture")
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).into()).collect()
}

pub(crate) fn record(view: ToolView) -> Value {
    fn example<A: Serialize, F: Serialize>(
        action: A,
        effect: Effect,
        outcome: Outcome,
        count: i64,
        label: Option<&str>,
        fields: F,
    ) -> Value {
        wire(Record {
            duration_ms: 12,
            outcome,
            common: Common {
                action: Some(action),
                effect: Some(effect),
                count: Some(count),
            },
            label: Label {
                label: label.map(str::to_owned),
            },
            fields,
        })
    }

    use {
        Effect::{Applied, None as Read},
        Outcome::{Partial, Success},
        ScalarOrList::{List, Scalar},
    };
    match view {
        ToolView::Reduce => example(
            ReduceAction::Drop,
            Applied,
            Partial,
            3,
            None,
            Reduce {
                ranges: Ranges {
                    ranges: Some(Scalar("3-5".into())),
                },
                fields: ReduceFields {
                    self_count: Some(1),
                    skipped: Some(4),
                    skip_reasons: Some(List(vec![
                        ReduceSkipReason::ProtectedNotice,
                        ReduceSkipReason::ProtectedFile,
                        ReduceSkipReason::ProviderFraming,
                        ReduceSkipReason::BeforeCut,
                    ])),
                },
            },
        ),
        ToolView::Keep => example(
            KeepAction::Keep,
            Applied,
            Partial,
            2,
            None,
            Keep {
                ranges: Ranges {
                    ranges: Some(List(strings(&["3", "5"]))),
                },
                fields: KeepFields {
                    not_found: Some(1),
                    over_limit: Some(1),
                },
            },
        ),
        ToolView::Expand => example(
            ExpandAction::Expand,
            Read,
            Success,
            2,
            None,
            Expand {
                selector: expand_selector(),
                page: ExpandPage {
                    first_message: Some(120),
                    last_message: Some(121),
                    returned: Some(2),
                    offset: Some(0),
                    more: Some(true),
                    cut: Some(true),
                    unsent: Some(true),
                },
            },
        ),
        ToolView::Search => example(
            SearchAction::Search,
            Read,
            Success,
            6,
            Some("éclair"),
            Search {
                shown: Some(6),
                total: Some(8),
                hidden_visible: Some(2),
            },
        ),
        ToolView::Memory => example(
            MemoryAction::Merge,
            Applied,
            Success,
            2,
            None,
            Memory {
                ids: ItemIds {
                    ids: Some(List(strings(&["7", "8"]))),
                    read_ids: Some(List(strings(&["7", "8"]))),
                },
                fields: MemoryFields {
                    categories: Some(Scalar("mc:unmapped".into())),
                    levels: Some(Scalar("project".into())),
                    survivor: Some("7".into()),
                    merged: Some(Scalar("8".into())),
                    archive_reason: None,
                },
            },
        ),
        ToolView::Note => example(
            NoteAction::Read,
            Read,
            Success,
            2,
            None,
            Note {
                ids: ItemIds {
                    ids: Some(List(strings(&["9", "10"]))),
                    read_ids: Some(List(strings(&["9", "10"]))),
                },
                fields: NoteFields {
                    status: Some(Scalar("pending".into())),
                },
            },
        ),
    }
}

pub(crate) fn expand_selector() -> ExpandSelector {
    ExpandSelector {
        from_message: Some(120),
        to_message: Some(245),
        ..Default::default()
    }
}

pub(crate) fn search_start() -> Value {
    wire(Label {
        label: Some("éclair".into()),
    })
}

pub(crate) fn search_hits() -> Vec<SearchHit> {
    [
        (
            SearchLocator::Memory { id: "7".into() },
            "Memory 7",
            Some(MatchHow::Words),
        ),
        (SearchLocator::Note { id: "9".into() }, "Note 9", None),
        (
            SearchLocator::Primer { id: "17".into() },
            "Primer 17",
            Some(MatchHow::Both),
        ),
        (
            SearchLocator::Message(MessageRange {
                first_message: 120,
                last_message: 120,
            }),
            "Message 120",
            None,
        ),
        (
            SearchLocator::Chunk {
                title: "Earlier work".into(),
                range: None,
            },
            "Earlier work",
            Some(MatchHow::Meaning),
        ),
        (
            SearchLocator::Commit {
                hash: "0123456789abcdef0123456789abcdef01234567".into(),
                subject: "Draft menu".into(),
            },
            "Draft menu",
            Some(MatchHow::Words),
        ),
    ]
    .into_iter()
    .map(|(locator, title, how)| {
        let lexical = matches!(how, Some(MatchHow::Words | MatchHow::Both));
        SearchHit {
            hit: HitMetadata {
                locator,
                score: Some(0.75),
                date: Some("2026-03-04".into()),
            },
            group: MatchGroup {
                title: title.into(),
                subtitle: None,
                open: None,
                lines: vec![MatchLine {
                    n: None,
                    text: if lexical {
                        "éclair and notes"
                    } else {
                        "A brief menu update"
                    }
                    .into(),
                    how,
                    spans: if lexical {
                        vec![MatchSpan { start: 0, end: 7 }]
                    } else {
                        vec![]
                    },
                }],
            },
        }
    })
    .collect()
}

pub(crate) fn detail(view: ToolView) -> Option<Value> {
    Some(match view {
        ToolView::Reduce => wire(ReduceDetail {
            ranges: strings(&["3-5"]),
            skipped: [
                ("6", ReduceSkipReason::ProtectedNotice),
                ("7", ReduceSkipReason::ProtectedFile),
                ("8", ReduceSkipReason::ProviderFraming),
                ("9", ReduceSkipReason::BeforeCut),
            ]
            .map(|(range, reason)| ReduceSkip {
                range: range.into(),
                reason,
            })
            .into(),
            cut: None,
        }),
        ToolView::Keep => wire(KeepDetail {
            ranges: strings(&["3", "5"]),
            not_found: strings(&["20"]),
            over_limit: strings(&["6"]),
            cut: None,
        }),
        ToolView::Expand => return None,
        ToolView::Search => wire(SearchDetail::new(search_hits(), None).unwrap()),
        ToolView::Memory => wire(ItemDetail {
            items: vec![
                MemoryItem {
                    id: "7".into(),
                    facts: memory_facts(),
                },
                MemoryItem {
                    id: "8".into(),
                    facts: MemoryFacts::default(),
                },
            ],
            cut: None,
        }),
        ToolView::Note => wire(ItemDetail {
            items: vec![
                NoteItem {
                    id: "9".into(),
                    facts: note_facts(),
                    age: Some("5m".into()),
                },
                NoteItem {
                    id: "10".into(),
                    facts: NoteFacts::default(),
                    age: Some("3h".into()),
                },
            ],
            cut: None,
        }),
    })
}

fn memory_facts() -> MemoryFacts {
    MemoryFacts {
        category: Some("mc:unmapped".into()),
        level: Some("project".into()),
    }
}

fn note_facts() -> NoteFacts {
    NoteFacts {
        status: Some("pending".into()),
    }
}

pub(crate) fn read(view: ToolView) -> Option<Value> {
    Some(match view {
        ToolView::Memory => wire(ReadReply {
            items: vec![
                ReadItem::Found {
                    id: "7".into(),
                    text: "Current memory text.".into(),
                    facts: memory_facts(),
                },
                ReadItem::Missing { id: "8".into() },
            ],
        }),
        ToolView::Note => wire(ReadReply {
            items: vec![
                ReadItem::Found {
                    id: "9".into(),
                    text: "Current note text.".into(),
                    facts: note_facts(),
                },
                ReadItem::Missing { id: "10".into() },
            ],
        }),
        _ => return None,
    })
}
