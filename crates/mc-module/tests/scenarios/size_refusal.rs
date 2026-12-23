use super::*;
use cortexkit_compaction_view::{render, render::RenderedMessage, rules::Floor};
use cortexkit_role_compaction::view::{EditOp, View};
use cortexkit_role_compaction::{notice::Conditions, read::Entry, tokens::SurfaceTokens};
use mc_module::{count::Counter, pass::usable_window, tokens};
use sha2::{Digest, Sha256};

#[tokio::test]
async fn count_less_size_refusal_reclaims_enough_after_unmeasured_tool_growth() {
    let (_, unknown) = size_refusal(false, false).await;
    let (_, known) = size_refusal(false, true).await;
    for (module_after, mock_after, usable) in [unknown, known] {
        assert!(
            module_after <= usable,
            "module counted {module_after} tokens after the ride, over the {usable}-token window"
        );
        assert!(mock_after <= usable, "mock counted {mock_after} > {usable}");
    }
}

#[tokio::test]
async fn counted_size_refusal_keeps_the_same_view_bytes() {
    let (view, _) = size_refusal(true, false).await;
    let digest = Sha256::digest(serde_json::to_vec(&view).unwrap());
    // Hash of the complete serialized view from the same fixture before the
    // module used its own count for a refusal without a runner count.
    assert_eq!(
        format!("{digest:x}"),
        "2d0aa4aa311782999f76a9fab596a1f506ed6c8a33e2f0586887190994db3f91"
    );
}

async fn size_refusal(with_count: bool, with_surface: bool) -> (View, (u64, u64, u64)) {
    let mut config = config("head", Kind::OpenAi, free());
    config.context_window = 11_000;
    let mut conditions = Conditions::new(
        config.model.clone(),
        config.context_window,
        config.output_reserve,
        config.rules.clone(),
    );
    let usable = usable_window(&conditions);
    let system = config.system_tokens;
    let rules = config.rules.clone();
    let mut runner = start(config).await;
    runner.play(&[user(&"w".repeat(10_000))]).await;

    let setup_ride = RideRequest::new(vec![RideCause::SurfaceChange], 10_000, conditions.clone());
    if let RideAnswer::View { view } = runner.provider().ride(setup_ride).await.unwrap() {
        assert_eq!(
            runner.host().apply_view(ApplyViewRequest::new(view)),
            ApplyViewAnswer::Accepted
        );
    }
    runner
        .play(&[step(
            "Running independent commands.",
            (0..16)
                .map(|n| {
                    ToolCall::ok(
                        "bash",
                        json!({"command": format!("make target-{n}")}),
                        "y".repeat(5_000),
                    )
                })
                .collect(),
        )])
        .await;
    // Close the tool tail without taking another reading.
    runner.play(&[user("Please continue.")]).await;
    assert_clean(&runner);
    assert_eq!(runner.report.requests.len(), 1);
    assert!(runner.report.rides.is_empty());
    let host = runner.host();
    let original = host.applied_view().view.expect("head has a served view");
    let previous = &runner.report.requests[0];
    let last = previous.usage.prompt_tokens.unwrap();
    assert_eq!(last, 3_034);
    conditions.last_prompt_tokens = Some(last);
    conditions.last_prompt_view = Some(previous.view.unwrap_or(0));
    if with_surface {
        let mut measured = conditions.clone();
        // Divide the mock's fixed allowance between the two reported surfaces.
        measured.system_tokens = Some(SurfaceTokens::new(300, true));
        measured.tools_tokens = Some(SurfaceTokens::new(system - 300, true));
        let mut notice = NoticeRequest::new(100, measured);
        notice.applied_view = Some(original.applied());
        assert_eq!(
            runner.provider().notice(notice).await.unwrap(),
            NoticeAnswer::Received
        );
    }
    let mock_before = system + mc_mock_runner::tokens::messages_tokens(&host.rendered(), |_| 0);
    assert_eq!(mock_before, 23_209);

    // Inject the provider refusal. The mock's pre-send ride always supplies a count.
    let mut request = RideRequest::new(vec![RideCause::OverLimit], 10_000, conditions);
    request.applied_view = Some(original.applied());
    request.request_tokens = with_count.then_some(mock_before);
    let RideAnswer::View { view } = runner
        .provider()
        .ride(through_wire(&request))
        .await
        .unwrap()
    else {
        panic!("ride with_count={with_count}, with_surface={with_surface} returned no view");
    };
    let entries = host.entries();
    let rendered = render::apply_with_rules(&entries, &view, &rules, Floor::none()).unwrap();
    let rendered_before =
        render::apply_with_rules(&entries, &original, &rules, Floor::none()).unwrap();
    let unchanged_tools = rendered
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| matches!(&part.body, PartBody::Tool(tool) if tool.output_bytes.unwrap_or(0) >= 5_000))
        .count();
    let mock_after = system + mc_mock_runner::tokens::messages_tokens(&rendered, |_| 0);
    let known_surface = if with_surface { system } else { 0 };
    let module_before = known_surface + module_count(&entries, &original, &rendered_before);
    let module_after = known_surface + module_count(&entries, &view, &rendered);
    println!(
        "request_tokens={:?} surface={known_surface} last={last} usable={usable} module_before={module_before} mock_before={mock_before} dropped={} module_after={module_after} mock_after={mock_after} edits={}",
        request.request_tokens,
        16 - unchanged_tools,
        view.edits.len()
    );
    (view, (module_after, mock_after, usable))
}

fn module_count(entries: &[Entry], view: &View, rendered: &[RenderedMessage]) -> u64 {
    let counter = Counter::for_model(Some("test/test-model"));
    let mut total = 0;
    for edit in &view.edits {
        if let EditOp::Insert { message, .. } = &edit.op {
            assert!(message.images.is_empty());
            total += message
                .texts
                .iter()
                .map(|text| counter.count(text))
                .sum::<u64>();
        }
    }
    // Let the renderer decide which indexed parts survive. The mock fixture
    // contains no signed parts or media; the only edits to individual parts
    // are text replacements and tool-output placeholders.
    for message in rendered {
        let render::Source::Entry { mid, .. } = &message.source else {
            continue;
        };
        let raw = entries.iter().find(|entry| &entry.mid == mid).unwrap();
        for part in &message.parts {
            let original = raw.parts.iter().find(|p| p.id == part.id).unwrap();
            let cost = match (&original.body, &part.body) {
                (PartBody::Text { text: old }, PartBody::Text { text }) if old != text => {
                    counter.count(text)
                }
                (PartBody::Tool(tool), PartBody::Tool(rendered_tool))
                    if tool.output != rendered_tool.output =>
                {
                    tokens::part(original).saturating_sub(tokens::tool_result(original, tool))
                        + counter.count(rendered_tool.output.as_deref().unwrap_or_default())
                }
                _ => tokens::part(original),
            };
            total += cost;
        }
    }
    total
}

/// About 40k tokens of conversation, then a message of about 90k: the runner
/// asks for a view, dropping every tool result is not enough, and it ends the
/// turn. The refusal starts a summary, whose view is handed over although no
/// reading ever came near the threshold, and the person's next message goes
/// through without another ride.
#[tokio::test]
async fn a_refused_chat_far_below_the_threshold_gets_a_summary_and_goes_on() {
    let mut runner = start(config("head", Kind::OpenAi, free())).await;
    let words = |tokens: usize| "word ".repeat(tokens * 4 / 5);
    let mut steps = Vec::new();
    for n in 0..4 {
        steps.push(user(&format!("Question {n}. {}", words(3_000))));
        steps.push(shell(7_000));
        steps.push(answer());
    }
    runner.play(&steps).await;
    assert_clean(&runner);
    assert!(runner.host().child_runs().is_empty());
    let sent = runner.report.requests.len();
    let reading = runner.report.requests[sent - 1].usage.prompt_tokens;
    assert!((35_000..45_000).contains(&reading.unwrap()), "{reading:?}");

    let long = format!("Read this. {}", words(90_000));
    // A stand-in summary ends at once; a real one takes far longer than the
    // runner needs to take the ride's answer.
    runner
        .play(&[Step::HoldChildRuns, user(&long), answer()])
        .await;
    assert_eq!(runner.report.refusals, ["context_ceiling"]);
    assert_eq!(runner.report.requests.len(), sent, "the request was sent");
    assert_eq!(runner.report.rides.len(), 1);
    assert!(runner.report.rides[0].got_view, "the drop is still tried");

    let started = Step::Await {
        condition: mc_mock_runner::script::AwaitCondition::ChildRuns { count: 1 },
        timeout_ms: 20_000,
    };
    runner.play(&[started, Step::ReleaseChildRuns]).await;
    // The ride's view is applied; the summary's view is the next one.
    let ridden = runner.host().applied_version().unwrap();
    let offered = runner.provider().client.offered.clone();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while offered.lock().unwrap().last() <= Some(&ridden) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the finished summary is handed over");

    runner
        .play(&[
            Step::Await {
                condition: mc_mock_runner::script::AwaitCondition::NoticesProcessed,
                timeout_ms: 20_000,
            },
            user("And now?"),
            answer(),
        ])
        .await;
    assert_eq!(runner.report.refusals, ["context_ceiling"]);
    assert_eq!(runner.report.requests.len(), sent + 1);
    assert_eq!(runner.report.rides.len(), 1, "no ride was needed");
    assert!(runner
        .host()
        .applied_view()
        .view
        .unwrap()
        .edits
        .iter()
        .any(|edit| matches!(edit.op, EditOp::Cut { .. })));
}
