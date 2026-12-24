use super::media_identity_probe::{fill_outputs, img, tool_result};
use super::*;
use cortexkit_role_compaction::media::{
    MediaCount, MediaKind, MediaLimit, MediaLimits, MediaLongEdge, MediaOver,
};
use cortexkit_role_compaction::part::{
    Attachment, AttachmentItem, FileMedia, ToolPart, ToolStatus, Transport,
};
use cortexkit_role_compaction::ride::{RideAnswer, RideCause};
use cortexkit_role_compaction::wire;
use serde_json::json;

fn vector(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/compaction-0.5.4")
        .join(name);
    std::fs::read(path).unwrap()
}

fn image(at: u64) -> Entry {
    file(at, "image/png", Some(10_000), None)
}

fn file(at: u64, mime: &str, size: Option<u64>, width: Option<u64>) -> Entry {
    let mut media = FileMedia::inline(mime, size);
    media.width = width;
    Entry::new(
        at,
        format!("media-{at}"),
        Role::User,
        at,
        vec![
            Part::new(
                "p",
                PartBody::Text {
                    text: "please inspect".into(),
                },
            )
            .with_tag(at),
            Part::new("file", PartBody::File(media)),
        ],
    )
}

fn answer(at: u64) -> Entry {
    Entry::new(
        at,
        format!("answer-{at}"),
        Role::Assistant,
        at,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: "inspected".into(),
            },
        )
        .with_tag(at)],
    )
}

fn tool_entry(at: u64, name: &str) -> Entry {
    let tool = ToolPart::new(
        format!("call-{at}"),
        name,
        serde_json::json!({}),
        ToolStatus::Completed,
    )
    .with_output("small output")
    .with_output_bytes("small output".len() as u64);
    Entry::new(
        at,
        format!("tool-{at}"),
        Role::Assistant,
        at,
        vec![Part::new("p", PartBody::Tool(tool)).with_tag(at)],
    )
}

fn session_with(limits: Option<MediaLimits>, entries: Vec<Entry>) -> (Session, Client, Settings) {
    let (old, client, route, mut setup, settings) = fixture();
    setup.rules.media = limits;
    let mut session = Session::new(&route, &setup, old.features, None);
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries;
    (session, client, settings)
}

fn ride(session: &Session, cause: RideCause) -> RideRequest {
    let mut ride = RideRequest::new(vec![cause], 1_000, session.conditions.clone());
    ride.applied_view = session.latest.as_ref().map(View::applied);
    ride
}

fn media_ride(session: &Session, over: Vec<MediaOver>) -> RideRequest {
    ride(session, RideCause::MediaOverLimit).with_media_over(Some(over), true)
}

fn stripped(view: &View) -> Vec<(&str, &str)> {
    view.edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Replace {
                mid, field, value, ..
            } if field == "text" => value.as_str().and_then(|value| {
                matches!(value, "[image stripped]" | "[file stripped]")
                    .then_some((mid.as_str(), value))
            }),
            _ => None,
        })
        .collect()
}

#[test]
fn published_setup_and_route_change_keep_the_wire_rules() {
    let full = vector("setup-media-limits-request.json");
    let (method, params) = wire::decode(&full).unwrap();
    assert_eq!(method, "compaction.setup");
    let full: SetupRequest = wire::params(params).unwrap();
    assert!(full.detects.contains(&RideCause::MediaOverLimit));
    let full = full.rules.media.unwrap();
    assert_eq!(full.long_edge_above.unwrap().len(), 2);
    assert_eq!(full.request_bytes, Some(20_000_000));
    assert_eq!(
        full.count.unwrap().kinds,
        Some(vec![MediaKind::Document, MediaKind::Image])
    );
    let count = vector("setup-media-count-request.json");
    let (_, params) = wire::decode(&count).unwrap();
    let count: SetupRequest = wire::params(params).unwrap();
    let count = count.rules.media.unwrap().count.unwrap();
    assert_eq!((count.max, count.kinds), (30, None));
    let change = vector("ride-media-model-change-request.json");
    let (_, params) = wire::decode(&change).unwrap();
    let change: RideRequest = wire::params(params).unwrap();
    assert_eq!(change.causes, [RideCause::ModelChange]);
    assert_eq!(
        change.conditions.rules.media.unwrap().count.unwrap().max,
        10
    );
}

#[test]
fn published_setup_and_ride_errors_refuse_the_named_field() {
    for (name, setup) in [
        ("validation-media.json", true),
        ("validation-media-over.json", false),
    ] {
        let cases: Vec<Value> = serde_json::from_slice(&vector(name)).unwrap();
        for case in cases {
            let request = serde_json::to_vec(&case["request"]).unwrap();
            let (_, params) = wire::decode(&request).unwrap();
            let error = if setup {
                wire::params::<SetupRequest>(params).unwrap_err()
            } else {
                wire::params::<RideRequest>(params).unwrap_err()
            };
            assert_eq!(
                serde_json::to_value(error).unwrap(),
                case["refusal"],
                "{name}"
            );
        }
    }
}

#[test]
fn published_media_ride_answers_nothing_when_every_item_is_unanswered() {
    let request = vector("ride-media-over-limit-request.json");
    let (method, params) = wire::decode(&request).unwrap();
    assert_eq!(method, "compaction.ride");
    let request: RideRequest = wire::params(params).unwrap();
    let measurements = request.media_over.as_ref().unwrap();
    assert_eq!(
        (measurements[0].value, measurements[0].actual),
        (Some(10), Some(12))
    );
    assert_eq!(
        (measurements[1].value, measurements[1].actual),
        (None, Some(22_000_000))
    );
    let (mut session, _, settings) = session_with(None, (1..=12).map(image).collect());
    let answer = match session.ride(&settings, &request) {
        Some(view) => RideAnswer::View { view },
        None => RideAnswer::Nothing,
    };
    let expected: Value =
        serde_json::from_slice(&vector("ride-media-over-limit-answer.json")).unwrap();
    assert_eq!(serde_json::to_value(answer).unwrap(), expected);
}

#[test]
fn count_trigger_waits_then_a_single_rebuild_reaches_the_target_and_replays() {
    let limits = MediaLimits::new().with_count(MediaCount::new(8, None));
    let entries = (1..=6).map(image).chain([answer(7)]).collect();
    let (mut session, _, settings) = session_with(Some(limits), entries);
    let cache_only = ride(&session, RideCause::CacheExpired);
    assert!(session.ride(&settings, &cache_only).is_none());
    let rebuild = ride(&session, RideCause::SurfaceChange);
    let view = session.ride(&settings, &rebuild).unwrap();
    assert_eq!(
        stripped(&view),
        [
            ("media-1", "[image stripped]"),
            ("media-2", "[image stripped]")
        ]
    );
    let replay = serde_json::to_vec(&view).unwrap();
    let next_rebuild = ride(&session, RideCause::SurfaceChange);
    assert!(session.ride(&settings, &next_rebuild).is_none());
    assert_eq!(serde_json::to_vec(&session.latest).unwrap(), replay);
    session.index.extend([image(8), answer(9)]);
    let next_rebuild = ride(&session, RideCause::SurfaceChange);
    assert!(
        session.ride(&settings, &next_rebuild).is_none(),
        "one new image is below the trigger"
    );
    assert_eq!(serde_json::to_vec(&session.latest).unwrap(), replay);
}

#[test]
fn absent_limits_do_not_plan_an_oldest_batch() {
    let entries = (1..=12).map(image).chain([answer(13)]).collect();
    let (mut session, _, settings) = session_with(None, entries);
    let rebuild = ride(&session, RideCause::SurfaceChange);
    assert!(session.ride(&settings, &rebuild).is_none());
    assert!(session.latest.is_none());
}

#[test]
fn ask_uses_measured_count_or_local_count_and_only_the_ask_yields_the_tail() {
    for actual in [Some(9), None] {
        let entries = [tool_entry(1, "probe")]
            .into_iter()
            .chain((2..=7).map(image))
            .chain([answer(8), image(9)])
            .collect();
        let limits = MediaLimits::new().with_count(MediaCount::new(8, None));
        let (mut session, _, mut settings) = session_with(Some(limits), entries);
        settings.protected_tokens = Some(99_000);
        let rebuild = ride(&session, RideCause::SurfaceChange);
        assert!(session.ride(&settings, &rebuild).is_none());
        let ask = media_ride(
            &session,
            vec![MediaOver::new(MediaLimit::Count, None, actual)],
        );
        let view = session.ride(&settings, &ask).unwrap();
        let expected = if actual.is_some() { 5 } else { 3 };
        assert_eq!(stripped(&view).len(), expected);
        assert!(!stripped(&view).iter().any(|(mid, _)| *mid == "media-9"));
    }
}

#[test]
fn byte_estimate_uses_base64_size_and_leaves_the_old_unsized_images() {
    let entries = [
        file(1, "image/png", None, None),
        file(2, "application/pdf", Some(151), None),
        file(3, "application/pdf", Some(151), None),
        file(4, "application/pdf", Some(151), None),
        file(5, "application/pdf", Some(151), None),
        answer(6),
    ];
    // 4 * ceil(151 / 3) * 4 = 816; two removals would leave 408, over target 400.
    let limits = MediaLimits::new().with_request_bytes(800);
    let (mut session, _, settings) = session_with(Some(limits), entries.into());
    let rebuild = ride(&session, RideCause::SurfaceChange);
    let view = session.ride(&settings, &rebuild).unwrap();
    assert_eq!(
        stripped(&view),
        [
            ("media-2", "[file stripped]"),
            ("media-3", "[file stripped]"),
            ("media-4", "[file stripped]"),
        ]
    );
}

#[test]
fn byte_ask_uses_unsized_media_only_if_sized_reclaim_does_not_suffice() {
    for (actual, expected) in [
        (1500, vec!["media-2"]),
        (2400, vec!["media-1", "media-2", "media-3", "media-4"]),
    ] {
        let entries = vec![
            file(1, "image/png", None, None),
            file(2, "image/png", Some(300), None),
            file(3, "image/png", None, None),
            file(4, "application/pdf", Some(300), None),
            answer(5),
            file(6, "image/png", None, None),
            Entry::new(7, "unfilled-step", Role::Assistant, 7, vec![]),
        ];
        let limits = MediaLimits::new().with_request_bytes(2400);
        let (mut session, _, settings) = session_with(Some(limits), entries);
        let rebuild = ride(&session, RideCause::SurfaceChange);
        assert!(
            session.ride(&settings, &rebuild).is_none(),
            "only 800 encoded bytes are known"
        );
        let logs = crate::test_log::capture();
        let ask = media_ride(
            &session,
            vec![MediaOver::new(MediaLimit::RequestBytes, None, Some(actual))],
        );
        let view = session.ride(&settings, &ask).unwrap();
        assert_eq!(
            stripped(&view)
                .into_iter()
                .map(|(mid, _)| mid)
                .collect::<Vec<_>>(),
            expected
        );
        let missing = if actual == 1500 { 0 } else { 2 };
        assert!(
            logs.text().contains(&format!("unsized_removed={missing}")),
            "{}",
            logs.text()
        );
    }
}

#[test]
fn byte_fallback_and_count_kinds_share_one_oldest_first_batch() {
    let entries = vec![
        file(1, "application/pdf", None, None),
        file(2, "image/png", None, None),
        file(3, "image/png", Some(750), None),
        file(4, "image/png", Some(750), None),
        answer(5),
    ];
    let limits = MediaLimits::new()
        .with_request_bytes(3000)
        .with_count(MediaCount::new(4, Some(vec![MediaKind::Image])));
    let (mut session, _, settings) = session_with(Some(limits), entries);
    let ask = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::RequestBytes, None, Some(2300))],
    );
    let view = session.ride(&settings, &ask).unwrap();
    assert_eq!(
        stripped(&view),
        [
            ("media-2", "[image stripped]"),
            ("media-3", "[image stripped]")
        ]
    );
}

#[test]
fn one_image_with_a_known_long_edge_goes_when_the_strictest_rule_is_near() {
    for (width, removed) in [(None, false), (Some(1500), true), (Some(2100), true)] {
        let entries = vec![
            file(1, "application/pdf", None, None),
            image(2),
            image(3),
            image(4),
            image(5),
            file(6, "image/png", Some(50_000), width),
            answer(7),
        ];
        let limits = MediaLimits::new()
            .with_count(MediaCount::new(100, Some(vec![MediaKind::Image])))
            .with_long_edge_above(vec![
                MediaLongEdge::new(4, 2000),
                MediaLongEdge::new(8, 1000),
            ]);
        let (mut session, _, settings) = session_with(Some(limits), entries);
        let rebuild = ride(&session, RideCause::SurfaceChange);
        let view = session.ride(&settings, &rebuild);
        let expected: &[_] = if removed {
            &[("media-6", "[image stripped]")]
        } else {
            &[]
        };
        assert_eq!(view.as_ref().map(stripped).unwrap_or_default(), expected);
    }
}

/// An image as Model Runner serves it: it keeps the bytes and sends them with
/// every request.
fn stored(width: u64) -> FileMedia {
    let mut file = FileMedia::inline("image/jpeg", Some(150_000));
    file.transport = Transport::Reference;
    file.width = Some(width);
    file.height = Some(900);
    file
}

fn persons_picture(at: u64, width: u64) -> Entry {
    let mut entry = file(at, "image/jpeg", None, None);
    entry.parts[1] = Part::new("file", PartBody::File(stored(width)));
    entry
}

/// Twenty items at most once an image is wider than 3,000 pixels, as Model
/// Runner states it for Claude.
fn claude_edges() -> MediaLimits {
    MediaLimits::new()
        .with_count(MediaCount::new(600, None))
        .with_long_edge_above(vec![MediaLongEdge::new(20, 3_000)])
}

fn too_wide(session: &Session) -> RideRequest {
    media_ride(
        session,
        vec![MediaOver::new(
            MediaLimit::LongEdgeAbove,
            Some(3_000),
            Some(4_096),
        )],
    )
}

/// A real chat: a person's wide picture, then twenty that the model read.
/// Only the wide one goes, so the chat can take pictures until the next limit.
#[tokio::test]
async fn one_wide_picture_among_many_is_the_only_one_removed() {
    let mut entries = vec![persons_picture(1, 4_096)];
    entries.extend((2..=21).map(|at| tool_result(at, "read", "picture", vec![stored(1_024)])));
    entries.push(answer(22));
    let (mut session, _, settings) = session_with(Some(claude_edges()), entries.clone());
    fill_outputs(&mut session, &entries);
    let ask = too_wide(&session);
    let view = session.ride(&settings, &ask).expect("an answer");
    assert_eq!(stripped(&view), [("media-1", "[image stripped]")]);
    assert_eq!(emptied(&view), 0);

    // With a rebuild that happens anyway it goes earlier, at fifteen items.
    for (reads, removed) in [(13, 0), (14, 1)] {
        let mut entries = vec![persons_picture(1, 4_096)];
        entries.extend(
            (2..=reads + 1).map(|at| tool_result(at, "read", "picture", vec![stored(1_024)])),
        );
        entries.push(answer(reads + 2));
        let (mut session, _, settings) = session_with(Some(claude_edges()), entries.clone());
        fill_outputs(&mut session, &entries);
        let rebuild = ride(&session, RideCause::SurfaceChange);
        let view = session.ride(&settings, &rebuild);
        assert_eq!(
            view.as_ref().map(stripped).unwrap_or_default().len(),
            removed,
            "{reads} read"
        );
    }
}

/// Up to a quarter of the allowed number, the wide ones go. Of more, or when
/// one of them has to stay, the oldest items go until the rule doesn't count.
#[tokio::test]
async fn many_wide_pictures_or_one_that_stays_cost_the_oldest_items() {
    // (wide pictures after sixteen narrow ones, is the last one answered)
    for (wide, answered, removed) in [
        (5, true, (17..=21).collect::<Vec<u64>>()),
        (6, true, (1..=12).collect()),
        (5, false, (1..=11).collect()),
    ] {
        let mut entries: Vec<Entry> = (1..=16)
            .map(|at| persons_picture(at, 1_024))
            .chain((17..17 + wide).map(|at| persons_picture(at, 3_200)))
            .collect();
        let last = entries.len() as u64;
        entries.insert(last as usize - 1, answer(last + 10));
        if answered {
            entries.push(answer(last + 20));
        }
        for (at, entry) in entries.iter_mut().enumerate() {
            entry.ordinal = at as u64 + 1;
        }
        let (mut session, _, settings) = session_with(Some(claude_edges()), entries);
        let ask = too_wide(&session);
        let view = session.ride(&settings, &ask).expect("an answer");
        let expected: Vec<String> = removed.iter().map(|at| format!("media-{at}")).collect();
        let gone: Vec<_> = stripped(&view).into_iter().map(|(mid, _)| mid).collect();
        assert_eq!(gone, expected, "{wide} wide, answered {answered}");
    }
}

/// A provider can refuse a side that the runner never stated.
#[test]
fn a_side_only_the_provider_named_removes_the_wide_ones() {
    let entries = vec![
        persons_picture(1, 1_024),
        persons_picture(2, 4_096),
        answer(3),
    ];
    let (mut session, _, settings) = session_with(None, entries);
    let ask = too_wide(&session);
    let view = session.ride(&settings, &ask).expect("an answer");
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
}

/// Fewer pictures don't help when the provider refuses a side although the
/// chat is far from the number from which the stated rule counts.
#[test]
fn many_wide_pictures_all_go_when_the_provider_refuses_them_early() {
    let mut entries: Vec<_> = (1..=8).map(|at| persons_picture(at, 4_096)).collect();
    entries.extend([persons_picture(9, 1_024), answer(10)]);
    let (mut session, _, settings) = session_with(Some(claude_edges()), entries);
    let ask = too_wide(&session);
    let view = session.ride(&settings, &ask).expect("an answer");
    let wide: Vec<_> = (1..=8).map(|at| format!("media-{at}")).collect();
    assert_eq!(
        stripped(&view)
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        wide
    );
}

/// A runner that gets no view for too many pictures removes some by itself,
/// again and again. The log then says why none could go.
#[test]
fn a_media_ride_without_an_answer_says_why_the_pictures_stay() {
    let mut sealed = tool_result(3, "read", "picture", vec![stored(1_024)]);
    sealed.parts[0].seal = cortexkit_role_compaction::part::Seal::Encrypted;
    let mut linked = tool_result(4, "read", "picture", vec![stored(1_024)]);
    if let PartBody::Tool(tool) = &mut linked.parts[0].body {
        let mut file = stored(1_024);
        file.transport = Transport::Url;
        tool.set_attachments(vec![Attachment::new("1", AttachmentItem::File(file))]);
    }
    let entries = vec![
        tool_result(1, "read", "picture", vec![stored(4_096), stored(1_024)]),
        tool_result(2, "keep_probe", "picture", vec![stored(1_024)]),
        sealed,
        linked,
        answer(5),
        persons_picture(6, 1_024),
    ];
    let (mut session, _, mut settings) = session_with(Some(claude_edges()), entries);
    settings.protected_tools.insert("keep_probe".into(), 1);
    let ask = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::Count, Some(2), Some(6))],
    );
    let logs = crate::test_log::capture();
    assert!(session.ride(&settings, &ask).is_none());
    let text = logs.text();
    let line = text
        .lines()
        .find(|line| line.contains("found no media to remove"))
        .expect("a warning");
    assert!(
        line.contains(
            "longest_edge=4096 not_sent=1 output_not_read=2 protected_part=1 sealed=1 unanswered=1"
        ),
        "{line}"
    );
}

#[test]
fn changed_and_withdrawn_rules_take_effect_at_the_next_rebuild() {
    let entries = (1..=6).map(image).chain([answer(7)]).collect();
    let old = MediaLimits::new().with_count(MediaCount::new(100, None));
    let (mut session, _, settings) = session_with(Some(old), entries);
    let mut inform = ride(&session, RideCause::CacheExpired);
    inform.conditions.model = ModelRef::new("example", "new-model");
    inform.conditions.rules.media = Some(MediaLimits::new().with_count(MediaCount::new(8, None)));
    assert!(session.ride(&settings, &inform).is_none());
    let rebuild = ride(&session, RideCause::ModelChange);
    assert_eq!(
        stripped(&session.ride(&settings, &rebuild).unwrap()).len(),
        2
    );
    let mut withdraw = ride(&session, RideCause::CacheExpired);
    withdraw.conditions.rules.media = None;
    assert!(session.ride(&settings, &withdraw).is_none());
    session
        .index
        .extend([image(8), image(9), image(10), answer(11)]);
    let rebuild = ride(&session, RideCause::SurfaceChange);
    assert!(session.ride(&settings, &rebuild).is_none());
}

#[tokio::test]
async fn media_edit_does_not_change_raw_history_returned_by_expand() {
    let limits = MediaLimits::new().with_count(MediaCount::new(4, None));
    let entries = vec![
        file(1, "application/pdf", Some(1024), None),
        image(2),
        image(3),
        answer(4),
    ];
    let (mut session, client, settings) = session_with(Some(limits), entries);
    let request = serde_json::json!({"message": 1});
    let before = session
        .tool(&client, &settings, "ctx_expand", &request)
        .await
        .unwrap();
    assert!(before.contains("application/pdf"));
    let rebuild = ride(&session, RideCause::SurfaceChange);
    let view = session.ride(&settings, &rebuild).unwrap();
    assert_eq!(stripped(&view), [("media-1", "[file stripped]")]);
    let after = session
        .tool(&client, &settings, "ctx_expand", &request)
        .await
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn tool_result_waits_for_a_notice_to_read_output_then_keeps_text_and_the_other_attachments() {
    let tool = ToolPart::new(
        "call",
        "download",
        serde_json::json!({}),
        ToolStatus::Completed,
    )
    .with_output("original output")
    .with_output_bytes("original output".len() as u64)
    .with_attachments(vec![
        Attachment::new(
            "first",
            AttachmentItem::File(FileMedia::inline("application/pdf", None)),
        ),
        Attachment::new(
            "second",
            AttachmentItem::File(FileMedia::inline("application/pdf", Some(2000))),
        ),
        Attachment::new(
            "last",
            AttachmentItem::File(FileMedia::inline("image/png", Some(3000))),
        ),
    ]);
    let result = Entry::new(
        2,
        "result",
        Role::Assistant,
        2,
        vec![Part::new("p", PartBody::Tool(tool)).with_tag(2)],
    );
    let limits = MediaLimits::new().with_count(MediaCount::new(4, None));
    let (mut session, client, settings) = session_with(
        Some(limits),
        vec![
            text(1, "task"),
            result,
            answer(3),
            tool_entry(4, "hash"),
            tool_entry(5, "stat"),
            tool_entry(6, "schema"),
        ],
    );
    let ask = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::Count, None, Some(3))],
    );
    assert!(session.ride(&settings, &ask).is_none());
    assert!(client.reads.lock().unwrap().is_empty());
    let logs = crate::test_log::capture();
    let mut refresh = notice(&session, 1, session.index.cursor());
    refresh.conditions.last_prompt_tokens = Some(75_000);
    refresh.entries = vec![tool_entry(6, "schema")];
    session.notice(&client, &settings, refresh).await;
    assert!(
        session
            .image_outputs
            .contains_key(&("result".into(), "p".into())),
        "the permitted notice did not read the tool output: {:?}\n{}",
        client.reads.lock().unwrap(),
        logs.text()
    );
    let offered = client.offered.lock().unwrap();
    let view = offered
        .first()
        .unwrap_or_else(|| panic!("the permitted notice did not offer a view\n{}", logs.text()));
    let edits: Vec<_> = view
        .edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Replace {
                mid, field, value, ..
            } if mid == "result" => Some((field.as_str(), value.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        edits,
        [
            (
                "output",
                serde_json::json!("§2§ original output\n[file stripped]")
            ),
            ("attachments", serde_json::json!(["second", "last"])),
        ]
    );

    let ask = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::Count, None, Some(3))],
    );
    let next = session.ride(&settings, &ask).unwrap();
    assert!(next.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, field, value, .. } if mid == "result" && field == "attachments"
            && value == &serde_json::json!(["last"]))));
    assert!(next.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, field, value, .. } if mid == "result" && field == "output"
            && value == "§2§ original output\n[file stripped]\n[file stripped]")));
}

/// Thalamus's recorded entries of an Antigravity chat: a person's picture is a
/// part of the message, a tool's are attachments of the call's part, named by
/// their place in the result.
#[test]
fn pictures_of_an_antigravity_chat_are_counted_and_named_as_recorded() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus/antigravity-pictures-v1/session-entries.reply.json");
    let recorded = std::fs::read_to_string(path).unwrap();
    let entries = |text: &str| {
        crate::transport::decode_session_entries("sample", text.as_bytes())
            .unwrap()
            .entries
    };
    for entry in entries(&recorded) {
        let digest = cortexkit_role_compaction::read::entry_digest(
            entry.role.clone(),
            entry.notice.as_ref(),
            &entry.parts,
        );
        assert_eq!(entry.digest, digest, "{}", entry.mid);
    }
    // Two of the recorded pictures are so small that they never count.
    let entries = entries(&recorded.replace(r#""size": 73"#, r#""size": 7300"#));
    let (mut session, _, settings) = session_with(Some(two_item_limit()), entries.clone());
    fill_outputs(&mut session, &entries);

    // Three pictures against a limit of two: the two oldest go.
    let view = reclaim_one_item(&mut session, &settings);
    let edits: Vec<_> = view
        .edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Replace {
                mid,
                part,
                field,
                value,
                ..
            } => Some((mid.as_str(), part.as_str(), field.as_str(), value.clone())),
            _ => None,
        })
        .collect();
    let call = entries[3].parts[1].id.as_str();
    assert_eq!(
        edits,
        [
            ("step-2", "1", "text", json!("[image stripped]")),
            (
                "step-3",
                call,
                "output",
                json!("§5§ SEEN\n[image stripped]")
            ),
            ("step-3", call, "attachments", json!(["1"])),
        ]
    );
}

/// Two pictures sent without a word, on Antigravity: each is the only part of
/// its message. Against a limit of one, the older goes and its message stays.
#[test]
fn a_picture_without_words_goes_and_leaves_its_message() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus/antigravity-photo-alone-v1/session-entries.reply.json");
    // The recorded pictures are so small that they never count.
    let recorded = std::fs::read_to_string(path)
        .unwrap()
        .replace(r#""size": 73"#, r#""size": 7300"#);
    let entries = crate::transport::decode_session_entries("sample", recorded.as_bytes())
        .unwrap()
        .entries;
    let limit = MediaLimits::new().with_count(MediaCount::new(1, None));
    let (mut session, _, settings) = session_with(Some(limit), entries.clone());
    fill_outputs(&mut session, &entries);
    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("step-2", "[image stripped]")]);
}

/// Screenshots a tool returned, each larger than the limit's long edge, with
/// a reply after the last one.
fn screenshots(count: u64) -> Vec<Entry> {
    (1..=count)
        .map(|at| {
            let mut file = img(Some(10_000));
            file.width = Some(3_200);
            tool_result(at, "screenshot", "page text", vec![file])
        })
        .chain([answer(count + 1)])
        .collect()
}

/// At most eight files once one has a long edge above 3,000 pixels.
fn eight_large() -> MediaLimits {
    MediaLimits::new().with_long_edge_above(vec![MediaLongEdge::new(8, 3_000)])
}

/// How many attachments the view leaves on each screenshot it edits.
fn emptied(view: &View) -> usize {
    view.edits
        .iter()
        .filter(|edit| {
            matches!(&edit.op, EditOp::Replace { field, value, .. }
                if field == "attachments" && value == &serde_json::json!([]))
        })
        .count()
}

/// A chat whose usage permits no rebuild gets its images' tool results read
/// anyway, so the first request with too many images is answered with one
/// batch instead of leaving the runner to drop one image per request.
#[tokio::test]
async fn a_chat_that_never_rebuilt_answers_its_first_media_ride_with_a_batch() {
    let all = screenshots(9);
    let (mut session, client, settings) = session_with(Some(eight_large()), all[..4].to_vec());
    let mut seq = 0;
    let text_reads = |client: &Client| {
        let reads = client.reads.lock().unwrap();
        reads
            .iter()
            .filter(|read| matches!(read.select, Select::Mids { .. }))
            .count()
    };
    // A notice can leave out entries that are too large (`omitted`).
    for (new, omitted, reads) in [
        (4, false, 0),
        (5, false, 1),
        (6, false, 2),
        (7, true, 3),
        (8, false, 4),
    ] {
        seq += 1;
        *client.entries.lock().unwrap() = all[..=new].to_vec();
        let entry = all[new].clone();
        let mut report = notice(&session, seq, None);
        report.newest = Some(cursor(&entry));
        report.entries = if omitted { vec![] } else { vec![entry] };
        session.notice(&client, &settings, report).await;
        assert_eq!(text_reads(&client), reads, "result {new}");
    }
    assert!(client.offered.lock().unwrap().is_empty(), "nothing rebuilt");

    // A quiet notice and one without media read nothing more.
    *client.entries.lock().unwrap() = all;
    for entries in [vec![], vec![answer(10)]] {
        seq += 1;
        let mut report = notice(&session, seq, session.index.cursor());
        if let Some(entry) = entries.first() {
            report.newest = Some(cursor(entry));
        }
        report.entries = entries;
        session.notice(&client, &settings, report).await;
    }
    assert_eq!(text_reads(&client), 4);

    let ask = media_ride(
        &session,
        vec![MediaOver::new(
            MediaLimit::LongEdgeAbove,
            Some(3_000),
            Some(3_200),
        )],
    );
    let view = session.ride(&settings, &ask).expect("a batch");
    assert_eq!(emptied(&view), 5, "down to half of the limit");
}

/// Setup reads them too: after a restart the request that follows can be the
/// one with too many images.
#[tokio::test]
async fn setup_reads_the_texts_a_media_ride_may_need() {
    for (count, reads) in [(5, false), (6, true)] {
        let entries = screenshots(count);
        let (mut session, client, settings) = session_with(None, entries.clone());
        let (_, _, route, mut setup, _) = fixture();
        setup.rules.media = Some(eight_large());
        setup.newest = entries.last().map(cursor);
        let features = session.features;
        session
            .setup(&client, &settings, &route, &setup, features)
            .await;
        assert_eq!(!session.image_outputs.is_empty(), reads, "{count} images");
    }
}

/// Documents count toward the same limit, so their results are read ahead,
/// too. A rebuild without a limit removes only images.
#[tokio::test]
async fn documents_a_tool_returned_are_read_ahead_and_leave_with_the_batch() {
    let mut entries: Vec<_> = (1..=4)
        .map(|at| {
            let file = FileMedia::inline("application/pdf", Some(10_000));
            tool_result(at, "fetch", "page text", vec![file])
        })
        .collect();
    entries.push(answer(5));
    let limits = MediaLimits::new().with_count(MediaCount::new(4, None));
    let (mut session, client, settings) = session_with(Some(limits), entries);
    let mut report = notice(&session, 1, session.index.cursor());
    report.entries = session.index.entries()[3..].to_vec();
    session.notice(&client, &settings, report).await;
    let ask = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::Count, Some(4), Some(5))],
    );
    let view = session.ride(&settings, &ask).expect("a batch");
    assert_eq!(emptied(&view), 3);
}

/// A ride that names a limit the runner never stated finds no text the first
/// time. The next notice reads it, whatever it carries.
#[tokio::test]
async fn an_unanswered_media_ride_has_the_next_notice_read_the_texts() {
    let entries = screenshots(3);
    let (mut session, client, settings) = session_with(None, entries);
    let over = || vec![MediaOver::new(MediaLimit::Count, Some(2), Some(3))];
    let ask = media_ride(&session, over());
    assert!(session.ride(&settings, &ask).is_none());
    let report = notice(&session, 1, session.index.cursor());
    session.notice(&client, &settings, report).await;
    let ask = media_ride(&session, over());
    let view = session.ride(&settings, &ask).expect("a batch");
    assert_eq!(emptied(&view), 2);
}

#[test]
fn media_batch_keeps_a_protected_tool_result() {
    let entries = vec![
        tool_result(1, "protected_probe", "result", vec![img(Some(10_000))]),
        image(2),
        answer(3),
    ];
    let (mut session, _, mut settings) = session_with(Some(two_item_limit()), entries.clone());
    fill_outputs(&mut session, &entries);
    settings.protected_tools.insert("protected_probe".into(), 1);

    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
    assert!(!view.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, .. } if mid == "tool-1")));
}

fn two_item_limit() -> MediaLimits {
    MediaLimits::new().with_count(MediaCount::new(2, None))
}

fn reclaim_one_item(session: &mut Session, settings: &Settings) -> View {
    let ask = media_ride(session, vec![MediaOver::new(MediaLimit::Count, None, None)]);
    session
        .ride(settings, &ask)
        .expect("an eligible image can go")
}

#[test]
fn media_batch_keeps_the_first_message_when_configured() {
    let (mut session, _, settings) =
        session_with(Some(two_item_limit()), vec![image(1), image(2), answer(3)]);
    session.features.keep_first_message = true;

    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
}

#[test]
fn media_batch_chooses_a_fallback_after_a_render_failure() {
    let (mut session, _, settings) =
        session_with(Some(two_item_limit()), vec![image(1), image(2), answer(3)]);
    let (_, part) = session.index.find("media-1", "file").unwrap();
    let prior = session.seal_unchecked(vec![EditOp::Replace {
        mid: "media-1".into(),
        part: "file".into(),
        field: "text".into(),
        value: serde_json::json!("[image stripped]"),
        expect: part.digest.clone(),
    }]);
    session.accept(prior.clone());
    session.take_render_failures(&[Event::ViewRefused {
        version: prior.version,
        refusal: ViewRefusal::RenderFailed {
            mid: Some("media-1".into()),
            part: Some("file".into()),
            field: Some("text".into()),
        },
    }]);

    // Filtering the failed replacement at seal time is too late: the
    // planner must count the original and choose the next eligible image.
    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
}

#[test]
fn media_batch_skips_a_part_already_covered_by_this_pass() {
    let entries = vec![
        tool_result(1, "probe", "original", vec![img(Some(10_000))]),
        image(2),
        answer(3),
    ];
    let (mut session, _, settings) = session_with(Some(two_item_limit()), entries.clone());
    fill_outputs(&mut session, &entries);
    let edited = lanes::Edited::default();
    let (context, _, _) = Session::lane_context(
        &session.index,
        &edited,
        &settings,
        &session.conditions,
        false,
        None,
    );
    let already_covered = [("tool-1".into(), "p".into())];
    let images = lanes::Images {
        outputs: &session.image_outputs,
        watermark: 0,
        cutoff: None,
        over_limit: false,
        skip: &already_covered,
    };
    // Exercise the planner's admission check separately from its accounting:
    // the earlier edit covers the part but leaves its attachment visible.
    let earlier_edit = EditOp::Replace {
        mid: "tool-1".into(),
        part: "p".into(),
        field: "output".into(),
        value: serde_json::json!("§1§ shortened"),
        expect: entries[0].parts[0].digest.clone(),
    };
    let plan = lanes::media::plan(
        &context,
        &images,
        session.conditions.rules.media.as_ref(),
        None,
        std::iter::empty(),
        [&earlier_edit],
        |_, _| false,
    );
    assert_eq!(plan.parts, [("media-2".to_owned(), "file".to_owned())]);
}

#[test]
fn media_batch_skips_a_ctx_keep_part() {
    let (mut session, _, settings) =
        session_with(Some(two_item_limit()), vec![image(1), image(2), answer(3)]);
    session.pending_keep = Some([("media-1".into(), "file".into())].into());

    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
}

#[test]
fn media_batch_skips_a_part_that_failed_view_validation() {
    let (mut session, _, settings) =
        session_with(Some(two_item_limit()), vec![image(1), image(2), answer(3)]);
    session
        .failed_parts
        .insert(("media-1".into(), "file".into()));

    let view = reclaim_one_item(&mut session, &settings);
    assert_eq!(stripped(&view), [("media-2", "[image stripped]")]);
}

#[test]
fn legacy_image_strip_in_an_empty_tool_output_has_no_leading_newline() {
    let entries = vec![
        text(1, "task"),
        tool_result(2, "screenshot", "", vec![img(Some(10_000))]),
        answer(3),
        text(4, "drop-to-advance-watermark"),
        tool_entry(5, "hash"),
        tool_entry(6, "stat"),
        tool_entry(7, "schema"),
        text(8, "next"),
    ];
    let (mut session, _, settings) = session_with(None, entries.clone());
    fill_outputs(&mut session, &entries);
    session
        .queued
        .insert(("drop-to-advance-watermark".into(), "p".into()));
    let rebuild = ride(&session, RideCause::SurfaceChange);
    let view = session.ride(&settings, &rebuild).unwrap();
    let output = view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Replace {
            mid, field, value, ..
        } if mid == "tool-2" && field == "output" => value.as_str(),
        _ => None,
    });
    assert_eq!(output, Some("§2§ [image stripped]"));
}

#[test]
fn byte_ride_needs_a_measurement_when_all_images_are_unsized() {
    let entries = (1..=6)
        .map(|ordinal| file(ordinal, "image/png", None, None))
        .chain([answer(7)])
        .collect();
    let (mut session, _, settings) = session_with(
        Some(MediaLimits::new().with_request_bytes(20_000_000)),
        entries,
    );
    let unmeasured = media_ride(
        &session,
        vec![MediaOver::new(MediaLimit::RequestBytes, None, None)],
    );
    assert!(session.ride(&settings, &unmeasured).is_none());

    let measured = media_ride(
        &session,
        vec![MediaOver::new(
            MediaLimit::RequestBytes,
            None,
            Some(25_000_000),
        )],
    );
    let view = session.ride(&settings, &measured).unwrap();
    assert_eq!(
        stripped(&view),
        [
            ("media-1", "[image stripped]"),
            ("media-2", "[image stripped]"),
            ("media-3", "[image stripped]"),
            ("media-4", "[image stripped]"),
            ("media-5", "[image stripped]"),
            ("media-6", "[image stripped]"),
        ]
    );
}

#[test]
fn media_count_cost_stays_on_the_held_window() {
    let entries = (1..=400)
        .map(|ordinal| {
            if ordinal % 20 == 0 {
                image(ordinal)
            } else {
                text(ordinal, &format!("message-{ordinal}"))
            }
        })
        .chain([answer(401)])
        .collect();
    let limits = MediaLimits::new()
        .with_count(MediaCount::new(100, None))
        .with_request_bytes(20_000_000);
    let (session, _, settings) = session_with(Some(limits), entries);
    let edited = lanes::Edited::default();
    let (context, _, cutoff) = Session::lane_context(
        &session.index,
        &edited,
        &settings,
        &session.conditions,
        false,
        None,
    );
    let images = lanes::Images {
        outputs: &session.image_outputs,
        watermark: 0,
        cutoff,
        over_limit: false,
        skip: &[],
    };
    let limits = session.conditions.rules.media.as_ref();
    let start = std::time::Instant::now();
    for _ in 0..256 {
        let plan = lanes::media::plan(
            &context,
            &images,
            limits,
            None,
            std::iter::empty(),
            std::iter::empty(),
            |_, _| false,
        );
        assert!(std::hint::black_box(plan).ops.is_empty());
    }
    eprintln!(
        "media count: mean {:?} per walk, 401 held entries / 421 parts / 20 inline images",
        start.elapsed() / 256
    );
}
