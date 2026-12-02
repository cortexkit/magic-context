use super::*;
use cortexkit_role_compaction::media::{
    MediaCount, MediaKind, MediaLimit, MediaLimits, MediaLongEdge, MediaOver,
};
use cortexkit_role_compaction::part::{
    Attachment, AttachmentItem, FileMedia, ToolPart, ToolStatus,
};
use cortexkit_role_compaction::ride::{RideAnswer, RideCause};
use cortexkit_role_compaction::wire;

fn vector(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/compaction-0.5.3")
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
fn known_long_edge_triggers_the_strictest_applicable_all_media_count() {
    for (width, removed) in [(None, 0), (Some(1500), 2), (Some(2100), 4)] {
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
        assert_eq!(
            view.as_ref().map(stripped).unwrap_or_default().len(),
            removed
        );
        if let Some(view) = &view {
            assert_eq!(stripped(view)[0], ("media-1", "[file stripped]"));
        }
    }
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
