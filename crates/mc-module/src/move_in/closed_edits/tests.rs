use super::*;
use crate::move_in::closed::{SealedThrough, SourceEntry, SourcePart};
use cortexkit_role_compaction::move_list::EntryRef;
use cortexkit_role_compaction::{
    part::{Attachment, AttachmentItem, Delivered, FileMedia, ToolStatus},
    rules::{EditCost, SignedParts},
    tokens::PartTokens,
    view::{Edit, InsertedMessage},
};
use serde_json::json;

fn text(id: &str, text: &str) -> Part {
    Part::new(id, PartBody::Text { text: text.into() })
}

fn thought(id: &str, signed: bool) -> Part {
    let seal = if signed { Seal::Signed } else { Seal::None };
    Part::new(
        id,
        PartBody::Reasoning {
            text: Some("think".into()),
            text_bytes: Some(5),
        },
    )
    .with_seal(seal)
}

fn image(id: &str) -> Attachment {
    Attachment::new(
        id,
        AttachmentItem::File(FileMedia::inline("image/png", Some(10))),
    )
}

fn tool(id: &str, call_id: &str, output: &str) -> Part {
    Part::new(
        id,
        PartBody::Tool(
            ToolPart::new(
                call_id,
                "read",
                json!({"path":"old path"}),
                ToolStatus::Completed,
            )
            .with_output(output)
            .with_output_bytes(output.len() as u64)
            .with_attachments(vec![image("new-id"), image("same"), image("unselected")])
            .with_delivered(vec![
                Delivered::new("module", "ride a"),
                Delivered::new("module", "ride b"),
            ]),
        ),
    )
}

fn row(ordinal: u64, mid: &str, role: Role, parts: Vec<Part>, source: Vec<SourceEntry>) -> MoveRow {
    let source = (!source.is_empty()).then_some(source);
    MoveRow::new(Entry::new(ordinal, mid, role, 0, parts), source)
}

fn source(ordinal: u64, mid: &str, parts: &[(&str, &[&str])]) -> SourceEntry {
    let parts = parts
        .iter()
        .map(|(id, to)| SourcePart::new(*id, to.iter().map(|id| (*id).into()).collect()))
        .collect();
    SourceEntry::new(EntryRef::new(ordinal, mid), parts)
}

fn closed(kept: Vec<MoveRow>, ops: Vec<EditOp>) -> Closed {
    Closed {
        border: Some(SealedThrough::new(1, "border", 0)),
        view: view(ops),
        kept,
    }
}

fn view(ops: Vec<EditOp>) -> View {
    View::seal(1, ops.into_iter().map(|op| Edit::new(1, op)).collect())
}

fn drop(mid: &str, part: Option<&str>) -> EditOp {
    EditOp::Drop {
        mid: mid.into(),
        part: part.map(str::to_owned),
    }
}

fn replace(mid: &str, part: &Part, field: &str, value: Value) -> EditOp {
    EditOp::Replace {
        mid: mid.into(),
        part: part.id.clone(),
        field: field.into(),
        value,
        expect: part.digest.clone(),
    }
}

fn cut(mid: &str) -> EditOp {
    EditOp::Cut {
        through: mid.into(),
    }
}

fn head(id: &str, text: &str) -> EditOp {
    EditOp::Insert {
        at: InsertAt::Start,
        message: InsertedMessage::new(id, Role::User, vec![text.into()]),
    }
}

fn rules(signed: SignedParts) -> ProviderRules {
    ProviderRules::new(signed, EditCost::Suffix)
}

fn code(error: &str) -> &str {
    error.split_once(':').unwrap().0
}

#[test]
fn whole_drops_follow_split_and_merged_rows_without_dropping_other_sources() {
    let chat = closed(
        vec![
            row(
                2,
                "split",
                Role::User,
                vec![text("x", "one")],
                vec![source(2, "old-dropped", &[("a", &["x"])])],
            ),
            row(
                3,
                "merged",
                Role::User,
                vec![text("c", "keep"), text("b", "two")],
                vec![
                    source(2, "old-dropped", &[("b", &["b"])]),
                    source(3, "old-visible", &[("c", &["c"])]),
                ],
            ),
            row(
                4,
                "destination-only",
                Role::User,
                vec![text("kept", "added")],
                vec![],
            ),
        ],
        vec![drop("old-dropped", None)],
    );
    assert_eq!(
        carry(&chat, 1, &QueuedDrops::new()).unwrap().ops,
        [drop("split", None), drop("merged", Some("b"))]
    );
}

#[test]
fn part_drops_cover_all_counterparts_and_cut_parts_are_not_edited() {
    let chat = closed(
        vec![
            row(
                2,
                "cut-away",
                Role::User,
                vec![text("x", "before")],
                vec![source(2, "old", &[("a", &["x"])])],
            ),
            row(
                3,
                "split",
                Role::User,
                vec![text("z", "split two"), text("b", "split one")],
                vec![source(3, "old-2", &[("a", &["z", "b"]), ("gone", &[])])],
            ),
        ],
        vec![
            drop("old", Some("a")),
            drop("old-2", Some("a")),
            drop("old-2", Some("gone")),
        ],
    );
    let result = carry(&chat, 2, &QueuedDrops::new()).unwrap();
    assert_eq!(
        result.ops,
        [drop("split", Some("b")), drop("split", Some("z"))]
    );
    assert_eq!(result.restored, 0);
}

#[test]
fn one_source_message_can_drop_replace_and_keep_parts_across_rows() {
    let updated = text("translated", "translated original");
    let chat = closed(
        vec![
            row(
                2,
                "first",
                Role::User,
                vec![
                    text("drop-a", "first fragment"),
                    text("untouched", "keep me"),
                ],
                vec![source(
                    2,
                    "old",
                    &[
                        ("drop", &["drop-a"]),
                        ("replace", &[]),
                        ("keep", &["untouched"]),
                    ],
                )],
            ),
            row(
                3,
                "second",
                Role::User,
                vec![text("drop-b", "second fragment"), updated.clone()],
                vec![source(
                    2,
                    "old",
                    &[("drop", &["drop-b"]), ("replace", &["translated"])],
                )],
            ),
        ],
        vec![
            drop("old", Some("drop")),
            replace(
                "old",
                &text("replace", "source original"),
                "text",
                json!("replacement"),
            ),
        ],
    );
    let result = carry(&chat, 1, &QueuedDrops::new()).unwrap();
    assert_eq!(result.restored, 0);
    assert_eq!(
        result.ops,
        [
            drop("first", Some("drop-a")),
            drop("second", Some("drop-b")),
            replace("second", &updated, "text", json!("replacement"))
        ]
    );
    let rendered = rendered_parts(
        &with_cut_anchor(&chat.kept, Some((1, "border"))).unwrap(),
        &view([vec![cut("border")], result.ops].concat()),
    );
    assert_eq!(
        rendered
            .values()
            .filter_map(|(_, text)| text.as_deref())
            .collect::<Vec<_>>(),
        ["keep me", "replacement"]
    );
}

/// The destination joined messages from both sides of the applied cut. What
/// the source's view hid stays hidden, whatever kind of part it is, and none
/// of it counts as an original that came back.
#[test]
fn a_joined_row_hides_what_the_applied_cut_hid() {
    let words = text("words", "hidden words").with_tag(1);
    let picture = Part::new(
        "picture",
        PartBody::File(FileMedia::inline("image/png", Some(10))),
    )
    .with_tag(2);
    let call = tool("call", "one", "hidden result").with_tag(3);
    let live = text("live", "visible words").with_tag(4);
    let chat = closed(
        vec![
            row(
                2,
                "joined",
                Role::Assistant,
                vec![
                    words.clone(),
                    thought("signed", true),
                    thought("plain", false),
                    picture,
                    call.clone(),
                    live.clone(),
                ],
                vec![
                    source(
                        2,
                        "covered",
                        &[
                            ("w", &["words"]),
                            ("s", &["signed"]),
                            ("t", &["plain"]),
                            ("f", &["picture"]),
                        ],
                    ),
                    source(3, "covered-call", &[("c", &["call"])]),
                    source(4, "visible", &[("l", &["live"])]),
                ],
            ),
            row(
                3,
                "newest",
                Role::User,
                vec![text("u", "question")],
                vec![source(5, "question", &[("u", &["u"])])],
            ),
        ],
        vec![
            cut("covered-call"),
            // Neither can be told from a restored original by its count.
            replace("covered", &text("w", "hidden words"), "text", json!("cut")),
            replace(
                "covered-call",
                &tool("c", "one", "hidden result"),
                "attachments",
                json!(["gone"]),
            ),
            replace(
                "visible",
                &text("l", "visible words"),
                "text",
                json!("trimmed"),
            ),
        ],
    );
    // One was asked for before a summary took its message.
    let queued = [("covered".to_owned(), "w".to_owned())].into();
    let carried = carry(&chat, 1, &queued).unwrap();
    assert_eq!(
        carried.ops,
        [
            drop("joined", Some("call")),
            replace("joined", &live, "text", json!("trimmed")),
            drop("joined", Some("picture")),
            drop("joined", Some("plain")),
            drop("joined", Some("signed")),
            drop("joined", Some("words")),
        ]
    );
    assert_eq!(carried.restored, 0);
    assert!(carried.waiting.is_empty());
    let first = view([vec![head("h", "history"), cut("border")], carried.ops].concat());
    for signed in [SignedParts::None, SignedParts::Bound] {
        check_view(&first, &chat.kept, Some((1, "border")), &rules(signed)).unwrap();
    }
}

/// The results of a hidden call are in a message of their own, next to
/// visible words, and one hidden message was split over both rows.
#[test]
fn a_hidden_call_goes_with_the_result_in_a_later_row() {
    let chat = closed(
        vec![
            row(
                2,
                "call",
                Role::Assistant,
                vec![tool("call", "one", "hidden result").with_tag(1)],
                vec![source(2, "covered", &[("c", &["call"])])],
            ),
            row(
                3,
                "results",
                Role::User,
                vec![text("rest", "hidden rest"), text("live", "visible words")],
                vec![
                    source(2, "covered", &[("r", &["rest"])]),
                    source(3, "visible", &[("l", &["live"])]),
                ],
            ),
        ],
        vec![cut("covered")],
    );
    assert_eq!(
        carry(&chat, 1, &QueuedDrops::new()).unwrap().ops,
        [drop("call", Some("call")), drop("results", Some("rest"))]
    );
    // Behind the new cut there is nothing left to hide.
    assert_eq!(
        carry(&chat, 2, &QueuedDrops::new()).unwrap().ops,
        [drop("results", Some("rest"))]
    );
}

/// A request may not end without the call or the message it ends on.
#[test]
fn a_hidden_part_that_ends_the_request_is_cleared_instead() {
    let call = tool("call", "one", "hidden result");
    let words = text("words", "hidden words");
    let placeholder = json!("[dropped §7§]");
    for (part, tag, expected) in [
        (
            call.clone(),
            Some(7),
            vec![
                replace("joined", &call, "attachments", json!([])),
                replace("joined", &call, "output", placeholder.clone()),
            ],
        ),
        (
            words.clone(),
            Some(7),
            vec![replace("joined", &words, "text", placeholder)],
        ),
        // Without a number nothing says what stood there: the part stays.
        (call, None, vec![]),
        (words, None, vec![]),
    ] {
        let mut part = part;
        part.tag = tag;
        let id = part.id.clone();
        let chat = closed(
            vec![row(
                2,
                "joined",
                Role::Assistant,
                vec![text("first", "more hidden words"), part],
                vec![
                    source(2, "covered", &[("a", &["first"]), ("b", &[&id])]),
                    source(3, "visible", &[]),
                ],
            )],
            vec![cut("covered")],
        );
        let carried = carry(&chat, 1, &QueuedDrops::new()).unwrap();
        let mut all = expected;
        all.insert(
            usize::from(id == "call") * all.len(),
            drop("joined", Some("first")),
        );
        assert_eq!(carried.ops, all, "{id} {tag:?}");
        assert_eq!(carried.restored, 0);
        let first = view([vec![cut("border")], carried.ops].concat());
        check_view(
            &first,
            &chat.kept,
            Some((1, "border")),
            &rules(SignedParts::None),
        )
        .unwrap();
    }
}

/// The same holds for the last message before one with the system's own words,
/// because not every provider counts those as the end of a request.
#[test]
fn a_hidden_call_before_a_system_message_is_cleared_instead() {
    let call = tool("call", "one", "hidden result").with_tag(7);
    let chat = closed(
        vec![
            row(
                2,
                "joined",
                Role::Assistant,
                vec![
                    call.clone(),
                    text("hidden", "hidden words"),
                    text("live", "visible words"),
                ],
                vec![
                    source(2, "covered", &[("c", &["call"]), ("h", &["hidden"])]),
                    source(3, "visible", &[("l", &["live"])]),
                ],
            ),
            row(
                3,
                "date",
                Role::System,
                vec![text("d", "a new day")],
                vec![source(4, "date", &[("d", &["d"])])],
            ),
        ],
        vec![cut("covered")],
    );
    let carried = carry(&chat, 1, &QueuedDrops::new()).unwrap();
    assert_eq!(
        carried.ops,
        [
            replace("joined", &call, "attachments", json!([])),
            replace("joined", &call, "output", json!("[dropped §7§]")),
            drop("joined", Some("hidden")),
        ]
    );
}

/// The destination split one hidden part over two rows. Each row decides
/// about its own piece only.
#[test]
fn a_hidden_part_split_over_two_rows_is_judged_in_each_row() {
    let live = |mid: &str, id: &str| source(3, mid, &[("l", &[id])]);
    let second = || {
        row(
            3,
            "second",
            Role::User,
            vec![text("rest", "hidden rest"), text("live", "visible words")],
            vec![
                source(2, "covered", &[("a", &["rest"])]),
                live("visible", "live"),
            ],
        )
    };
    let split = |first: MoveRow| closed(vec![first, second()], vec![cut("covered")]);

    // The first piece is behind the new cut, where nothing may be edited.
    let chat = split(row(
        2,
        "first",
        Role::User,
        vec![text("begin", "hidden begin")],
        vec![source(2, "covered", &[("a", &["begin"])])],
    ));
    assert_eq!(
        carry(&chat, 2, &QueuedDrops::new()).unwrap().ops,
        [drop("second", Some("rest"))]
    );

    // Beside the first piece stands visible text whose place isn't named, so
    // that piece stays. The second row names all of its visible text.
    let chat = split(row(
        2,
        "first",
        Role::User,
        vec![text("begin", "hidden begin, visible words")],
        vec![
            source(2, "covered", &[("a", &["begin"])]),
            source(3, "visible", &[("unnamed", &[])]),
        ],
    ));
    assert_eq!(
        carry(&chat, 1, &QueuedDrops::new()).unwrap().ops,
        [drop("second", Some("rest"))]
    );
}

/// A list can name one owner for a part. When the place of visible text is
/// not named, it may be inside the hidden message's part, which then stays.
#[test]
fn hidden_text_stays_when_visible_text_has_no_place_of_its_own() {
    let chat = closed(
        vec![
            row(
                2,
                "joined",
                Role::User,
                vec![
                    text("both", "hidden words, visible words"),
                    tool("call", "one", "x"),
                ],
                vec![
                    source(2, "covered", &[("a", &["both"]), ("c", &["call"])]),
                    source(3, "visible", &[("b", &[])]),
                ],
            ),
            row(
                3,
                "newest",
                Role::User,
                vec![text("u", "question")],
                vec![source(4, "question", &[("u", &["u"])])],
            ),
        ],
        vec![cut("covered")],
    );
    assert_eq!(
        carry(&chat, 1, &QueuedDrops::new()).unwrap().ops,
        [drop("joined", Some("call"))]
    );
}

#[test]
fn an_edit_of_a_message_that_is_gone_is_left_out() {
    let chat = closed(
        vec![row(
            2,
            "destination",
            Role::User,
            vec![text("kept", "hello")],
            vec![source(2, "known", &[("part", &["kept"])])],
        )],
        vec![
            drop("undone", Some("part")),
            drop("undone-whole", None),
            replace(
                "undone",
                &text("other", "original"),
                "text",
                json!("replacement"),
            ),
        ],
    );
    let queued = [("undone".into(), "part".into())].into();
    let carried = carry(&chat, 1, &queued).unwrap();
    assert_eq!(carried, CarriedEdits::default());
}

#[test]
fn missing_targets_refuse_instead_of_looking_like_removed_counterparts() {
    for (ops, queued, mid, part) in [
        (
            vec![drop("known", Some("absent"))],
            QueuedDrops::new(),
            "known",
            "absent",
        ),
        (
            vec![replace(
                "known",
                &text("missing", "original"),
                "text",
                json!("replacement"),
            )],
            QueuedDrops::new(),
            "known",
            "missing",
        ),
        (
            vec![],
            [("known".into(), "queued-missing".into())].into(),
            "known",
            "queued-missing",
        ),
    ] {
        let chat = closed(
            vec![row(
                2,
                "destination",
                Role::User,
                vec![],
                vec![source(2, "known", &[("gone", &[])])],
            )],
            ops,
        );
        let error = carry(&chat, 2, &queued).unwrap_err();
        assert_eq!(code(&error), "source_incomplete");
        assert!(error.contains(mid) && error.contains(part), "{error}");
    }
}

#[test]
fn queued_drops_and_signed_thoughts_win_over_replacements_in_message_part_order() {
    let replaced = text("old", "original");
    let chat = closed(
        vec![
            row(
                2,
                "hidden",
                Role::Assistant,
                vec![thought("signed-before", true)],
                vec![source(2, "old-early", &[("hidden", &["signed-before"])])],
            ),
            row(
                3,
                "z-message",
                Role::Assistant,
                vec![
                    thought("s", true),
                    thought("unsigned", false),
                    text("q", "short").with_tag(7),
                ],
                vec![source(3, "old", &[("old", &["q"]), ("vanished", &[])])],
            ),
            row(
                4,
                "a-message",
                Role::User,
                vec![text("a", "later")],
                vec![source(4, "later", &[("a", &["a"])])],
            ),
        ],
        vec![
            replace("old", &replaced, "text", json!("replacement")),
            drop("later", Some("a")),
            head("old-head", "old history"),
            cut("border"),
        ],
    );
    let queue = [
        ("old".into(), "old".into()),
        ("old".into(), "vanished".into()),
        ("old-early".into(), "hidden".into()),
    ]
    .into();
    let result = carry(&chat, 2, &queue).unwrap();
    assert_eq!(
        result.ops,
        [
            replace(
                "z-message",
                &text("q", "short"),
                "text",
                json!("[dropped §7§]")
            ),
            drop("z-message", Some("s")),
            drop("a-message", Some("a"))
        ]
    );
    assert_eq!(result.queued_applied, 1);
    assert_eq!(result.restored, 0);
}

/// Each waiting drop gets the shape a rebuild gives it, and one that can't
/// land yet goes on waiting under the new ids.
#[test]
fn queued_drops_take_the_shape_of_a_rebuild() {
    let call = |id: &str, tag: u64, input: Value, status| {
        Part::new(
            id,
            PartBody::Tool(
                ToolPart::new(id, "write", input, status)
                    .with_output("written")
                    .with_attachments(vec![image("picture")]),
            ),
        )
        .with_tag(tag)
    };
    let small = call("small", 3, json!({"path": "a"}), ToolStatus::Completed);
    let large = call(
        "large",
        4,
        json!({"content": "x".repeat(2_000)}),
        ToolStatus::Completed,
    );
    let running = call("running", 5, json!({}), ToolStatus::Running);
    let words = text("words", "long words").with_tag(2);
    let last = text("last", "the answer").with_tag(6);
    let parts = |parts: &[&Part]| parts.iter().map(|part| (*part).clone()).collect::<Vec<_>>();
    let chat = closed(
        vec![
            row(
                2,
                "new-work",
                Role::Assistant,
                parts(&[&words, &small, &large, &running]),
                vec![source(
                    2,
                    "work",
                    &[
                        ("w", &["words"]),
                        ("s", &["small"]),
                        ("l", &["large"]),
                        ("r", &["running"]),
                    ],
                )],
            ),
            row(
                3,
                "new-answer",
                Role::Assistant,
                parts(&[&last]),
                vec![source(3, "answer", &[("a", &["last"])])],
            ),
        ],
        // The view only took the picture from the small call.
        vec![replace("work", &small, "attachments", json!([]))]
            .into_iter()
            .map(|op| match op {
                EditOp::Replace {
                    mid,
                    field,
                    value,
                    expect,
                    ..
                } => EditOp::Replace {
                    mid,
                    part: "s".into(),
                    field,
                    value,
                    expect,
                },
                op => op,
            })
            .collect(),
    );
    let queued = ["w", "s", "l", "r"]
        .map(|part| ("work".to_owned(), part.to_owned()))
        .into();
    let carried = carry(&chat, 1, &queued).unwrap();
    assert_eq!(
        carried.ops,
        [
            drop("new-work", Some("large")),
            replace("new-work", &small, "attachments", json!([])),
            replace("new-work", &small, "output", json!("[dropped §3§]")),
            replace("new-work", &words, "text", json!("[dropped §2§]")),
        ]
    );
    assert_eq!(carried.queued_applied, 3);
    assert_eq!(
        carried.waiting,
        [("new-work".into(), "running".into())].into()
    );
}

#[test]
fn split_replacements_restore_once_and_a_part_without_a_counterpart_is_done() {
    let original = text("old-text", "original");
    let old_tool = tool("old-tool", "same-call", "original");
    let chat = closed(
        vec![row(
            2,
            "new",
            Role::Assistant,
            vec![
                text("a", "one"),
                text("b", "two"),
                tool("t", "same-call", "result"),
            ],
            vec![source(
                2,
                "old",
                &[
                    ("old-text", &["a", "b"]),
                    ("old-tool", &["b", "t"]),
                    ("vanished", &[]),
                ],
            )],
        )],
        vec![
            replace("old", &original, "text", json!("replacement")),
            replace("old", &old_tool, "output", json!("replacement")),
            replace("old", &old_tool, "delivered", json!([0])),
            replace("old", &text("vanished", "old"), "text", json!("unused")),
        ],
    );
    let result = carry(&chat, 1, &QueuedDrops::new()).unwrap();
    assert!(result.ops.is_empty());
    assert_eq!(result.restored, 2);
}

#[test]
fn tool_fields_follow_the_mapped_call_not_separate_result_rows_or_reused_call_ids() {
    let a = tool("a", "reused", "result one");
    let b = tool("b", "other", "result two");
    let c = tool("c", "reused", "reused call's result");
    let mut call_map = source(
        2,
        "old-call-row",
        &[("old-a", &["a", "omitted"]), ("old-b", &["b"])],
    );
    call_map.parts[0].attachments =
        Some(vec![SourceAttachment::new("old-id", vec!["new-id".into()])]);
    let mut result_map = source(2, "old-call-row", &[("old-a", &[])]);
    result_map.parts[0].attachments =
        Some(vec![SourceAttachment::new("old-id", vec!["same".into()])]);
    let mut omitted = text("omitted", "never sent");
    omitted.omitted = true;
    let chat = closed(
        vec![
            row(
                2,
                "calls",
                Role::Assistant,
                vec![a.clone(), b, omitted],
                vec![call_map],
            ),
            row(
                3,
                "second-result-first",
                Role::User,
                vec![],
                vec![source(4, "old-second-result", &[])],
            ),
            row(
                4,
                "first-result-second",
                Role::User,
                vec![],
                vec![source(3, "old-first-result", &[]), result_map],
            ),
            row(
                5,
                "later-call",
                Role::Assistant,
                vec![c],
                vec![source(5, "old-later-call", &[("old-c", &["c"])])],
            ),
            row(
                6,
                "final",
                Role::User,
                vec![text("u", "next question")],
                vec![],
            ),
        ],
        vec![
            replace(
                "old-call-row",
                &tool("old-a", "reused", "old result"),
                "output",
                json!("trimmed"),
            ),
            replace(
                "old-call-row",
                &tool("old-a", "reused", "old result"),
                "attachments",
                json!(["old-id"]),
            ),
            replace(
                "old-call-row",
                &tool("old-a", "reused", "old result"),
                "input.path",
                json!("new path"),
            ),
            replace(
                "old-call-row",
                &tool("old-a", "reused", "old result"),
                "delivered",
                json!([1]),
            ),
            drop("old-call-row", Some("old-b")),
        ],
    );
    let carried = carry(&chat, 1, &QueuedDrops::new()).unwrap();
    assert_eq!(carried.restored, 0);
    assert_eq!(
        carried.ops,
        [
            replace("calls", &a, "attachments", json!(["new-id", "same"])),
            replace("calls", &a, "delivered", json!([1])),
            replace("calls", &a, "input.path", json!("new path")),
            replace("calls", &a, "output", json!("trimmed")),
            drop("calls", Some("b")),
        ]
    );
    let rebased = view(
        [
            vec![head("new-head", "new history"), cut("border")],
            carried.ops,
        ]
        .concat(),
    );
    let compact: Vec<_> = chat
        .kept
        .iter()
        .cloned()
        .map(|mut row| {
            row.entry.parts = row.entry.parts.iter().map(Part::compact).collect();
            row
        })
        .collect();
    check_view(
        &rebased,
        &compact,
        Some((1, "border")),
        &rules(SignedParts::None),
    )
    .unwrap();
    let messages = render::apply(
        &with_cut_anchor(&chat.kept, Some((1, "border"))).unwrap(),
        &rebased,
    )
    .unwrap();
    let mut tools = messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match &part.body {
            PartBody::Tool(tool) => Some(tool),
            _ => None,
        });
    let first = tools.next().unwrap();
    assert_eq!(first.output.as_deref(), Some("trimmed"));
    assert_eq!(first.input.get("path"), Some(json!("new path")));
    assert_eq!(
        first
            .attachments()
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["new-id", "same"]
    );
    assert_eq!(
        first.delivered().unwrap()[0].text.as_deref(),
        Some("ride b")
    );
    assert_eq!(
        tools.next().unwrap().output.as_deref(),
        Some("reused call's result")
    );
    assert!(tools.next().is_none());
}

#[test]
fn attachment_selection_without_a_counterpart_restores_the_original() {
    for (selected, mapping) in [
        ("missing", vec![]),
        ("new-id", vec![SourceAttachment::new("new-id", vec![])]),
    ] {
        let target = tool("tool", "call", "result");
        let mut src = source(2, "old", &[("tool", &["tool"])]);
        src.parts[0].attachments = Some(mapping);
        let chat = closed(
            vec![row(
                2,
                "new",
                Role::Assistant,
                vec![target.clone()],
                vec![src],
            )],
            vec![replace("old", &target, "attachments", json!([selected]))],
        );
        let carried = carry(&chat, 1, &QueuedDrops::new()).unwrap();
        assert!(carried.ops.is_empty());
        assert_eq!(carried.restored, 1);
    }
}

#[test]
fn destination_preflight_names_cut_digest_target_and_provider_refusals() {
    let original = text("a", "original");
    let kept = vec![
        row(
            2,
            "answer",
            Role::Assistant,
            vec![original.clone(), thought("signature", true)],
            vec![],
        ),
        row(3, "newest", Role::User, vec![text("u", "question")], vec![]),
    ];
    let unbound = rules(SignedParts::None);
    let bound = rules(SignedParts::Bound);
    let ok = view(vec![
        head("new-head", "new history"),
        cut("border"),
        drop("answer", Some("signature")),
        replace("answer", &original, "text", json!("edited")),
    ]);
    check_view(&ok, &kept, Some((1, "border")), &bound).unwrap();

    let mut bad_checksum = ok.clone();
    bad_checksum.checksum = "wrong".into();
    let stale = replace("answer", &text("a", "different"), "text", json!("edited"));
    let child = head("new-head", "new history");
    for (view, cut_at, rules, expected) in [
        (
            bad_checksum,
            Some((1, "border")),
            &bound,
            "invalid_checksum",
        ),
        (ok.clone(), None, &unbound, "cut_mismatch"),
        (
            view(vec![cut("border"), cut("newest")]),
            Some((1, "border")),
            &unbound,
            "duplicate_cut",
        ),
        (
            view(vec![cut("border")]),
            Some((0, "border")),
            &unbound,
            "invalid_cut",
        ),
        (
            view(vec![cut("answer"), drop("answer", Some("a"))]),
            Some((2, "answer")),
            &unbound,
            "edit_before_cut",
        ),
        (
            view(vec![cut("border"), drop("missing", Some("a"))]),
            Some((1, "border")),
            &unbound,
            "missing_target",
        ),
        (
            view(vec![cut("border"), stale]),
            Some((1, "border")),
            &unbound,
            "stale_replacement",
        ),
        (
            view(vec![child, cut("border")]),
            Some((1, "border")),
            &bound,
            "provider_rule",
        ),
        (
            view(vec![cut("border"), drop("newest", Some("u"))]),
            Some((1, "border")),
            &unbound,
            "provider_rule",
        ),
    ] {
        assert_eq!(
            code(&check_view(&view, &kept, cut_at, rules).unwrap_err()),
            expected
        );
    }
}

#[test]
fn first_request_size_counts_only_rendered_parts_selected_media_rides_and_head() {
    let call =
        tool("tool", "call", "large original result").with_tokens(PartTokens::tool(100, 4_000));
    let question = text("question", "next question").with_tokens(PartTokens::count(71));
    let hidden = text("cut-part", "hidden").with_tokens(PartTokens::count(7_000));
    let dropped = text("dropped-part", "dropped").with_tokens(PartTokens::count(8_000));
    let kept = vec![
        row(2, "cut", Role::User, vec![hidden], vec![]),
        row(
            3,
            "visible",
            Role::Assistant,
            vec![dropped, call.compact()],
            vec![],
        ),
        row(4, "final", Role::User, vec![question], vec![]),
    ];
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    let first = view(vec![
        head("new-head", "new history"),
        cut("cut"),
        drop("visible", Some("dropped-part")),
        replace("visible", &call, "output", json!("tiny")),
        replace("visible", &call, "attachments", json!(["same"])),
        replace("visible", &call, "delivered", json!([1])),
        replace("visible", &call, "input.path", json!("p")),
    ]);
    let expected = 100 - counter.count("old path")
        + counter.count("p")
        + counter.count("tiny")
        + tokens::IMAGE_TOKENS
        + 2
        + 71
        + counter.count("new history");
    check_view(&first, &kept, Some((2, "cut")), &rules(SignedParts::None)).unwrap();
    assert_eq!(prompt_tokens(&first, &kept, 2, counter), expected);
}

fn rendered_parts(
    entries: &[Entry],
    view: &View,
) -> BTreeMap<(String, String), (Part, Option<String>)> {
    let mut parts = BTreeMap::new();
    for rendered in render::apply(entries, view).unwrap() {
        if let render::Source::Entry { mid, .. } = &rendered.source {
            for part in &rendered.parts {
                parts.insert(
                    (mid.clone(), part.id.clone()),
                    (part.clone(), rendered.wire_text(part)),
                );
            }
        }
    }
    parts
}

#[test]
fn generated_splits_and_merges_keep_the_source_rendered_parts() {
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            (self.0 >> 33) % n
        }

        fn chance(&mut self, pct: u64) -> bool {
            self.below(100) < pct
        }
    }

    // Generate legal source requests, not raw ops in isolation. Destination
    // row boundaries are drawn independently inside runs of the same role.
    for seed in 0..576 {
        let mut rng = Rng(seed);
        let mut old = vec![Entry::new(1, "border", Role::User, 0, vec![])];
        let mut kept = Vec::new();
        let mut old_ops = vec![head("old-head", "old history"), cut("border")];
        let mut restored = BTreeSet::new();
        let mut signatures = BTreeSet::new();
        for group in 0..(2 + rng.below(5)) {
            let role = if group % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            let mut dest_parts = Vec::new();
            let mut owners: Vec<SourceEntry> = Vec::new();
            for _ in 0..(2 + rng.below(4)) {
                let ordinal = old.len() as u64 + 1;
                let mid = format!("source-{ordinal}");
                let mut old_parts = Vec::new();
                let whole = rng.chance(12);
                if whole {
                    old_ops.push(drop(&mid, None));
                }
                for i in 0..(2 + rng.below(4)) {
                    let id = format!("p-{ordinal}-{i}");
                    let payload = format!("seed {seed} message {ordinal} part {i}");
                    let choice = if role == Role::Assistant {
                        rng.below(5)
                    } else {
                        4
                    };
                    let part = match choice {
                        0 => thought(&id, true),
                        1 => thought(&id, false),
                        2 => tool(&id, "reused", &payload),
                        _ => text(&id, &payload),
                    };
                    let mut ids = Vec::new();
                    let split = matches!(part.body, PartBody::Text { .. }) && rng.chance(35);
                    if split {
                        let at = payload.len() / 2;
                        for (n, piece) in [&payload[..at], &payload[at..]].into_iter().enumerate() {
                            let new_id = format!("{id}-{n}");
                            dest_parts.push(text(&new_id, piece));
                            ids.push(new_id);
                        }
                    } else {
                        let mut moved = part.clone();
                        moved.id = format!("new-{id}");
                        ids.push(moved.id.clone());
                        dest_parts.push(moved);
                    }
                    if owners.last().is_none_or(|owner| owner.mid != mid) {
                        owners.push(source(ordinal, &mid, &[]));
                    }
                    owners
                        .last_mut()
                        .unwrap()
                        .parts
                        .push(SourcePart::new(id.clone(), ids));
                    if !whole {
                        if rng.chance(21) {
                            old_ops.push(drop(&mid, Some(&id)));
                        } else if rng.chance(65) {
                            match &part.body {
                                PartBody::Text { .. } => {
                                    old_ops.push(replace(
                                        &mid,
                                        &part,
                                        "text",
                                        json!(format!("trimmed {i}")),
                                    ));
                                    if split {
                                        restored.insert((mid.clone(), id.clone()));
                                    }
                                }
                                PartBody::Tool(_) => {
                                    old_ops.push(replace(
                                        &mid,
                                        &part,
                                        "output",
                                        json!(format!("trimmed result {i}")),
                                    ));
                                    old_ops.push(replace(
                                        &mid,
                                        &part,
                                        "attachments",
                                        json!(["same"]),
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    if part.seal == Seal::Signed {
                        signatures.insert((mid.clone(), id));
                    }
                    old_parts.push(part);
                    if rng.chance(29) {
                        let ordinal = kept.len() as u64 + 2;
                        kept.push(row(
                            ordinal,
                            &format!("dest-{ordinal}"),
                            role.clone(),
                            std::mem::take(&mut dest_parts),
                            std::mem::take(&mut owners),
                        ));
                    }
                }
                old.push(Entry::new(ordinal, mid, role.clone(), 0, old_parts));
            }
            if !dest_parts.is_empty() {
                let ordinal = kept.len() as u64 + 2;
                kept.push(row(
                    ordinal,
                    &format!("dest-{ordinal}"),
                    role,
                    dest_parts,
                    owners,
                ));
            }
        }
        let final_part = text("final", "newest user question");
        old.push(Entry::new(
            old.len() as u64 + 1,
            "source-final",
            Role::User,
            0,
            vec![final_part.clone()],
        ));
        kept.push(row(
            kept.len() as u64 + 2,
            "dest-final",
            Role::User,
            vec![final_part],
            vec![source(
                old.len() as u64,
                "source-final",
                &[("final", &["final"])],
            )],
        ));
        // In two of three chats the applied view cuts later than the new one,
        // as when the destination joined messages from both sides of its cut.
        if seed % 3 != 0 {
            let applied = 2 + rng.below(old.len() as u64 - 2);
            let hidden = |mid: &str| {
                old.iter()
                    .any(|entry| entry.mid == mid && entry.ordinal <= applied)
            };
            old_ops.retain(|op| match op {
                EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => !hidden(mid),
                _ => true,
            });
            old_ops[1] = cut(&format!("source-{applied}"));
            restored.retain(|(mid, _)| !hidden(mid));
        }
        let chat = closed(kept, old_ops);
        let reduced = carry(&chat, 1, &QueuedDrops::new()).unwrap();
        assert_eq!(reduced.restored, restored.len() as u64, "seed {seed}");
        let first = view(
            [
                vec![head("new-head", "new history"), cut("border")],
                reduced.ops,
            ]
            .concat(),
        );
        let mut compact = chat.kept.clone();
        for row in &mut compact {
            row.entry.parts = row.entry.parts.iter().map(Part::compact).collect();
        }
        check_view(
            &first,
            &compact,
            Some((1, "border")),
            &rules(SignedParts::None),
        )
        .unwrap();
        let before = rendered_parts(&old, &chat.view);
        let after = rendered_parts(
            &with_cut_anchor(&chat.kept, Some((1, "border"))).unwrap(),
            &first,
        );
        for row in &chat.kept {
            for owner in sources(row) {
                for source in &owner.parts {
                    let key = (owner.mid.clone(), source.id.clone());
                    let moved: Vec<_> = source
                        .to
                        .iter()
                        .filter_map(|id| after.get(&(row.entry.mid.clone(), id.clone())))
                        .collect();
                    if signatures.contains(&key) || !before.contains_key(&key) {
                        assert!(moved.is_empty(), "seed {seed}, {key:?} should be absent");
                        continue;
                    }
                    assert_eq!(moved.len(), source.to.len(), "seed {seed}, {key:?}");
                    let (old_part, old_text) = &before[&key];
                    let moved_text: String = moved
                        .iter()
                        .filter_map(|(_, text)| text.as_deref())
                        .collect();
                    if restored.contains(&key) {
                        let original = &old[(owner.ordinal - 1) as usize]
                            .parts
                            .iter()
                            .find(|p| p.id == source.id)
                            .unwrap()
                            .body;
                        let PartBody::Text { text } = original else {
                            panic!("expected a split text")
                        };
                        assert_eq!(moved_text, text.as_str(), "seed {seed}, {key:?}");
                    } else {
                        assert_eq!(
                            moved_text,
                            old_text.as_deref().unwrap_or(""),
                            "seed {seed}, {key:?}"
                        );
                        if !matches!(old_part.body, PartBody::Text { .. }) {
                            assert_eq!(moved[0].0.body, old_part.body, "seed {seed}, {key:?}");
                        }
                    }
                }
            }
        }
    }
}

/// A replacement of a text that became two can't be carried over. It counts
/// as restored only where the original text really shows again.
#[test]
fn a_lost_replacement_under_a_landed_drop_is_not_counted_as_restored() {
    let pieces =
        ["a", "b", "c", "d"].map(|id| text(id, "a piece").with_tag(id.as_bytes()[0].into()));
    let chat = closed(
        vec![row(
            2,
            "new",
            Role::User,
            pieces.to_vec(),
            vec![source(
                2,
                "old",
                &[("dropped", &["a", "b"]), ("shown", &["c", "d"])],
            )],
        )],
        ["dropped", "shown"]
            .map(|id| replace("old", &text(id, "both pieces"), "text", json!("short")))
            .to_vec(),
    );
    let queued = [("old".into(), "dropped".into())].into();
    let carried = carry(&chat, 1, &queued).unwrap();
    assert_eq!(
        carried.ops,
        [&pieces[0], &pieces[1]].map(|piece| {
            let placeholder = format!("[dropped §{}§]", piece.tag.unwrap());
            replace("new", piece, "text", json!(placeholder))
        })
    );
    assert_eq!((carried.queued_applied, carried.restored), (1, 1));
}

/// The first view of the new chat can hide a message behind a summary while
/// a drop of it was still waiting. Nothing of that drop is left: it doesn't
/// land, doesn't wait and isn't counted.
#[test]
fn a_queued_drop_between_the_border_and_the_new_cut_is_over() {
    let row = |ordinal, mid: &str, from: &str| {
        row(
            ordinal,
            mid,
            Role::User,
            vec![text("t", "words").with_tag(ordinal)],
            vec![source(ordinal, from, &[("p", &["t"])])],
        )
    };
    let chat = closed(
        vec![
            row(2, "new-covered", "covered"),
            row(3, "new-shown", "shown"),
        ],
        vec![],
    );
    let queued = |mids: &[&str]| -> QueuedDrops {
        mids.iter()
            .map(|mid| ((*mid).to_owned(), "p".to_owned()))
            .collect()
    };
    let shown = carry(&chat, 2, &queued(&["shown"])).unwrap();
    assert_eq!(shown.queued_applied, 1);
    assert_eq!(
        carry(&chat, 2, &queued(&["covered", "shown"])).unwrap(),
        shown
    );
    assert_eq!(
        carry(&chat, 2, &queued(&["covered"])).unwrap(),
        CarriedEdits::default()
    );
}
