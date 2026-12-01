use super::*;
use cortexkit_role_compaction::part::Seal;
use cortexkit_role_compaction::read::StepUsage;
use cortexkit_role_compaction::tokens::ReasoningTokens;

fn reasoning(id: &str, seal: Seal, text_bytes: Option<u64>) -> Part {
    Part::new(
        id,
        PartBody::Reasoning {
            text: None,
            text_bytes,
        },
    )
    .with_seal(seal)
}

fn drop(mid: &str, part: &str) -> EditOp {
    EditOp::Drop {
        mid: mid.into(),
        part: Some(part.into()),
    }
}

fn anchor_view(model: &str, rules: SignedParts, anchor: bool) -> View {
    let (_, _, route, mut setup, _) = fixture();
    setup.model = ModelRef::new("test", model);
    setup.rules.signed_parts = rules;
    setup.view_anchor = Some(anchor);
    let mut session = Session::new(&route, &setup, Features::NONE, None);
    session.index.extend([
        text(1, "prompt"),
        reasoning_reply(2, "thinking", Seal::Encrypted),
    ]);
    session.seal(vec![drop("prompt", "p")], &[]).unwrap()
}

#[test]
fn bound_non_claude_view_authorizes_stripping_after_an_earlier_edit() {
    let view = anchor_view("gpt-6.2", SignedParts::Bound, true);
    assert_eq!(view.built_through.as_deref(), Some("thinking"));
    assert_eq!(view.new_signed.as_deref(), Some("strip"));
    assert!(view.verify());
}

#[test]
fn claude_declared_none_has_no_strip_authorization() {
    let view = anchor_view("claude-opus-5-5", SignedParts::None, true);
    assert_eq!(view.built_through.as_deref(), Some("thinking"));
    assert_eq!(view.new_signed, None);
}

#[test]
fn unknown_signed_parts_authorizes_stripping_like_bound() {
    let rules = serde_json::from_str::<SignedParts>(r#""future-bound""#).unwrap();
    assert_eq!(rules.as_str(), "future-bound");
    let view = anchor_view("gpt-6.2", rules, true);
    assert_eq!(view.new_signed.as_deref(), Some("strip"));
}

#[test]
fn bound_without_anchor_does_not_authorize_stripping() {
    let view = anchor_view("gpt-6.2", SignedParts::Bound, false);
    assert_eq!(view.built_through, None);
    assert_eq!(view.new_signed, None);
}

fn age_fixture(
    provider: &str,
    model: &str,
    rules: SignedParts,
    seals: &[Seal],
) -> (Session, Settings) {
    let (mut session, _, _, _, mut settings) = fixture();
    session.conditions.model = ModelRef::new(provider, model);
    session.conditions.rules.signed_parts = rules;
    settings.keep_reasoning_tokens = 0;
    session.index.extend(
        std::iter::once(text(1, "prompt"))
            .chain(seals.iter().enumerate().map(|(i, seal)| {
                let at = i as u64 + 2;
                Entry::new(
                    at,
                    format!("think-{at}"),
                    Role::Assistant,
                    at,
                    vec![reasoning("r", seal.clone(), Some(8_000))],
                )
            }))
            .chain(std::iter::once(text(seals.len() as u64 + 2, "next"))),
    );
    (session, settings)
}

#[test]
fn bound_encrypted_reasoning_disables_age_clearing_in_views() {
    for (rules, oldest) in [
        (SignedParts::Bound, Seal::Encrypted),
        (SignedParts::Bound, Seal::Signed),
        (SignedParts::parse("future-bound"), Seal::Signed),
    ] {
        let (mut session, settings) =
            age_fixture("openai", "gpt-6.2", rules, &[oldest, Seal::Encrypted]);
        assert!(session.build(&settings, None, false, None).0.is_none());
    }
}

#[test]
fn bound_encrypted_reasoning_contributes_no_age_drop_to_usage_projection() {
    for oldest in [Seal::Encrypted, Seal::Signed] {
        let (session, settings) = age_fixture(
            "openai",
            "gpt-6.2",
            SignedParts::Bound,
            &[oldest, Seal::Encrypted],
        );
        assert_eq!(session.usage_after_drops(&settings, 90.0), None);
    }
}

#[test]
fn signed_only_bound_and_unbound_encrypted_keep_the_legacy_age_lane() {
    for (provider, model, rules, seal) in [
        (
            "anthropic",
            "claude-opus-5-5",
            SignedParts::Bound,
            Seal::Signed,
        ),
        ("openai", "gpt-6.2", SignedParts::None, Seal::Encrypted),
    ] {
        let (mut session, settings) = age_fixture(provider, model, rules, &[seal.clone(), seal]);
        let expected = 90.0 * (1.0 - 2_000.0 / 4_003.0);
        assert_eq!(session.usage_after_drops(&settings, 90.0), Some(expected));
        let view = session.build(&settings, None, false, None).0.unwrap();
        assert_eq!(view.edits.len(), 1);
        assert_eq!(view.edits[0].op, drop("think-2", "r"));
    }
}

#[test]
fn only_applied_view_drops_release_the_encrypted_age_guard() {
    for rules in [SignedParts::Bound, SignedParts::parse("future-bound")] {
        let (mut session, settings) = age_fixture(
            "openai",
            "gpt-6.2",
            rules,
            &[Seal::Signed, Seal::Signed, Seal::Encrypted],
        );
        let view = session.seal(vec![drop("think-4", "r")], &[]).unwrap();
        session.accept(view.clone());
        session.runner_holds(view.version);
        assert_eq!(session.usage_after_drops(&settings, 90.0), None);
        assert!(session.build(&settings, None, false, None).0.is_none());

        session.settle_unconfirmed(Some(&view.applied()), &[]);
        assert!(session.usage_after_drops(&settings, 90.0).unwrap() < 90.0);
        let next = session.build(&settings, None, false, None).0.unwrap();
        assert!(next
            .edits
            .iter()
            .any(|edit| edit.op == drop("think-2", "r")));
    }
}

#[test]
fn host_omitted_encrypted_reasoning_does_not_disable_age_clearing() {
    let (mut session, settings) = age_fixture(
        "openai",
        "gpt-6.2",
        SignedParts::Bound,
        &[Seal::Signed, Seal::Signed],
    );
    let mut omitted = reasoning("hidden", Seal::Encrypted, None);
    omitted.omitted = true;
    session.index.extend([
        Entry::new(
            5,
            "encrypted-parts",
            Role::Assistant,
            5,
            vec![
                omitted,
                Part::new("text", PartBody::Text { text: "ok".into() }),
            ],
        ),
        text(6, "latest"),
    ]);
    assert!(session.usage_after_drops(&settings, 90.0).is_some());
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(view.edits.len(), 1);
    assert_eq!(view.edits[0].op, drop("think-2", "r"));
}

#[test]
fn kept_bound_encrypted_text_disables_age_clearing() {
    let (mut session, settings) = age_fixture(
        "openai",
        "gpt-6.2",
        SignedParts::Bound,
        &[Seal::Signed, Seal::Signed],
    );
    session.index.extend([
        Entry::new(
            5,
            "encrypted-text",
            Role::Assistant,
            5,
            vec![Part::new("text", PartBody::Text { text: "ok".into() })
                .with_seal(Seal::Encrypted)],
        ),
        text(6, "latest"),
    ]);
    assert_eq!(session.usage_after_drops(&settings, 90.0), None);
    assert!(session.build(&settings, None, false, None).0.is_none());
}

#[test]
fn accepted_cut_only_admits_age_drops_when_no_encrypted_reasoning_survives_it() {
    use cortexkit_compaction_view::{render, rules};

    for (newest_seal, age_clears) in [(Seal::Signed, true), (Seal::Encrypted, false)] {
        let (mut session, settings) = age_fixture(
            "openai",
            "gpt-6.2",
            SignedParts::Bound,
            &[Seal::Encrypted, Seal::Encrypted],
        );
        session
            .summaries
            .push(crate::context_db::StoredCompartment {
                sequence: 1,
                start_message: 1,
                end_message: 3,
                start_message_id: "prompt".into(),
                end_message_id: "think-3".into(),
                ..Default::default()
            });
        let cut = EditOp::Cut {
            through: "think-3".into(),
        };
        let pending = session.seal(vec![cut.clone()], &[]).unwrap();
        let mut full = session.index.entries().to_vec();
        session.accept(pending.clone());
        session.runner_holds(pending.version);
        assert_eq!(session.newest_applied, 0);
        assert_eq!(session.index.base(), 3);

        let tail = [
            Entry::new(
                5,
                "signed-after-cut",
                Role::Assistant,
                5,
                vec![reasoning("r", Seal::Signed, Some(8_000))],
            )
            .with_generated_under(pending.applied()),
            Entry::new(
                6,
                "newest-reasoning",
                Role::Assistant,
                6,
                vec![reasoning("r", newest_seal, Some(8_000))],
            )
            .with_generated_under(pending.applied()),
            text(7, "latest"),
        ];
        session.index.extend(tail.clone());
        full.extend(tail);
        assert_eq!(
            session.usage_after_drops(&settings, 90.0).is_some(),
            age_clears
        );
        let next = session.build(&settings, None, false, None).0;
        if age_clears {
            let next = next.expect("signed-only reasoning after the cut can be cleared by age");
            assert_eq!(next.edits.len(), 2);
            assert_eq!(next.edits[0].op, cut);
            assert_eq!(next.edits[1].op, drop("signed-after-cut", "r"));
            render::plan(&full, &next.edits).unwrap();
            rules::check(
                &full,
                &next.edits,
                &session.conditions.rules,
                rules::Floor::none(),
            )
            .unwrap();
        } else {
            assert!(next.is_none(), "encrypted reasoning survives the cut");
        }
    }
}

#[test]
fn opaque_encrypted_step_uses_step_counts_and_the_existing_opaque_fallback() {
    let mut entry = Entry::new(
        2,
        "think",
        Role::Assistant,
        2,
        vec![reasoning("r", Seal::Encrypted, None)],
    );
    assert_eq!(lanes::step_reasoning_tokens(&entry), 1_000);

    entry.reasoning_tokens = Some(ReasoningTokens::new(1_800, false));
    assert_eq!(lanes::step_reasoning_tokens(&entry), 1_800);

    entry.reasoning_tokens = Some(ReasoningTokens::new(0, true));
    assert_eq!(lanes::step_reasoning_tokens(&entry), 0);
    entry.usage = Some(StepUsage::default().with_reasoning_tokens(2_000));
    assert_eq!(lanes::step_reasoning_tokens(&entry), 2_000);
}

#[test]
fn bound_encrypted_reasoning_uses_the_same_hold_bounds() {
    for (reasoning_tokens, execute, used, held) in [
        (1_500, 65.0, 70_000, false),
        (1_501, 65.0, 70_000, true),
        (1_501, 65.0, 74_999, true),
        (1_501, 65.0, 75_000, false),
        (1_501, 65.0, 76_000, false),
        (1_501, 80.0, 84_999, true),
        (1_501, 80.0, 85_000, false),
    ] {
        let (mut session, _, _, _, mut settings) = fixture();
        session.conditions.model = ModelRef::new("openai", "gpt-6.2");
        session.conditions.rules.signed_parts = SignedParts::Bound;
        session.conditions.output_reserve = 0;
        session.conditions.last_prompt_tokens = Some(used);
        settings.execute_threshold_percentage = execute;
        let mut step = Entry::new(
            2,
            "think",
            Role::Assistant,
            2,
            vec![reasoning("r", Seal::Encrypted, None)],
        );
        step.usage = Some(StepUsage::default().with_reasoning_tokens(reasoning_tokens));
        session.index.extend([text(1, "task"), step]);
        assert_eq!(
            session.signed_thinking_held(&session.conditions, &settings),
            held,
            "reasoning {reasoning_tokens}, execute {execute}, used {used}"
        );
    }
}

#[test]
fn floor_matches_the_encrypted_view_library_vectors() {
    use cortexkit_compaction_view::vectors::{call, Vector};

    // Both floor cases from the view library's published vectors. The plan
    // deliberately keeps floor-covered parts; the runner strips them itself.
    let vectors: Vec<Vector> =
        serde_json::from_str(include_str!("../testdata/encrypted-floor-vectors.json")).unwrap();
    for vector in vectors {
        assert_eq!(call(&vector.function, vector.input.clone()), vector.output);
        let entries: Vec<Entry> = serde_json::from_value(vector.input["entries"].clone()).unwrap();
        let through = vector.input["signed_floor"].as_str().unwrap();
        let floor = entries
            .iter()
            .find(|entry| entry.mid == through)
            .map(|entry| entry.ordinal);
        let stripped: Vec<_> = entries
            .iter()
            .flat_map(|entry| entry.parts.iter().map(move |part| (entry, part)))
            .filter(|(entry, part)| lanes::stripped_by_floor(floor, entry, part))
            .map(|(entry, part)| (entry.mid.as_str(), part.id.as_str()))
            .collect();
        assert_eq!(stripped, [("a1", "r1")], "{}", vector.name);
    }
}

#[test]
fn floor_is_not_credited_for_omitted_parts_or_unknown_seals() {
    let mut omitted = reasoning("omitted", Seal::Encrypted, None);
    omitted.omitted = true;
    let entry = Entry::new(
        2,
        "reply",
        Role::Assistant,
        2,
        vec![
            omitted,
            reasoning("unknown", Seal::parse("future-seal"), None),
        ],
    );
    for part in &entry.parts {
        assert!(!lanes::stripped_by_floor(Some(2), &entry, part));
    }
}

#[test]
fn encrypted_reasoning_through_the_floor_neither_blocks_nor_funds_age_drops() {
    let (mut session, settings) = age_fixture(
        "openai",
        "gpt-6.2",
        SignedParts::Bound,
        &[Seal::Encrypted, Seal::Signed, Seal::Signed],
    );
    session.signed_floor = Some("think-2".into());
    let expected = 90.0 * (1.0 - 2_000.0 / 4_003.0);
    assert_eq!(session.usage_after_drops(&settings, 90.0), Some(expected));
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(view.edits.len(), 1);
    assert_eq!(view.edits[0].op, drop("think-3", "r"));
}

#[test]
fn projected_savings_exclude_queued_drops_the_floor_already_strips() {
    let (mut session, _, _, _, mut settings) = fixture();
    session.conditions.rules.signed_parts = SignedParts::Bound;
    settings.protected_tokens = Some(0);
    let mut sealed = Part::new(
        "sealed",
        PartBody::Text {
            text: "sealed content".into(),
        },
    )
    .with_seal(Seal::Encrypted);
    sealed.tag = Some(2);
    session.index.extend([
        text(1, "task"),
        Entry::new(2, "reply", Role::Assistant, 2, vec![sealed]),
        text(3, "tail"),
    ]);
    session.queued.insert(("reply".into(), "sealed".into()));
    assert!(session.usage_after_drops(&settings, 90.0).is_some());
    session.signed_floor = Some("reply".into());
    assert_eq!(session.usage_after_drops(&settings, 90.0), None);
}

#[test]
fn hold_keeps_a_step_until_its_last_bound_reasoning_is_no_longer_sent() {
    for seals in [vec![Seal::Encrypted], vec![Seal::Signed, Seal::Encrypted]] {
        let (mut session, _, _, _, mut settings) = fixture();
        session.conditions.model = ModelRef::new("openai", "gpt-6.2");
        session.conditions.rules.signed_parts = SignedParts::Bound;
        session.conditions.output_reserve = 0;
        session.conditions.last_prompt_tokens = Some(70_000);
        settings.execute_threshold_percentage = 65.0;
        let mut parts = vec![Part::new("reply", PartBody::Text { text: "ok".into() })];
        let mut ops = Vec::new();
        for seal in seals {
            let id = seal.as_str();
            ops.push(drop("think", id));
            parts.push(reasoning(id, seal.clone(), None));
        }
        let mut step = Entry::new(2, "think", Role::Assistant, 2, parts);
        step.usage = Some(StepUsage::default().with_reasoning_tokens(1_501));
        session.index.extend([text(1, "task"), step]);
        let held = |session: &Session| session.signed_thinking_held(&session.conditions, &settings);
        assert!(held(&session));
        session.signed_floor = Some("think".into());
        assert!(!held(&session));
        session.signed_floor = None;

        if ops.len() == 2 {
            let partial = session.seal_unchecked(vec![ops.remove(0)]);
            session.accept(partial.clone());
            session.settle_unconfirmed(Some(&partial.applied()), &[]);
            assert!(held(&session), "the encrypted part still survives");
        }
        let cleared = session.seal_unchecked(ops);
        session.accept(cleared.clone());
        assert!(held(&session), "the runner has not applied the drop yet");
        session.settle_unconfirmed(Some(&cleared.applied()), &[]);
        assert!(
            !held(&session),
            "no bound reasoning survives the applied drop"
        );
    }
}

fn reasoning_reply(ordinal: u64, mid: &str, seal: Seal) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::Assistant,
        ordinal,
        vec![
            reasoning("r", seal, None),
            Part::new("reply", PartBody::Text { text: "ok".into() }),
        ],
    )
}

#[test]
fn bound_view_strips_encrypted_reasoning_only_after_a_changed_prefix() {
    use cortexkit_compaction_view::{render, rules};

    for (binding, change_before, strips) in [
        (SignedParts::Bound, true, true),
        (SignedParts::Bound, false, false),
        (SignedParts::None, true, false),
    ] {
        let (_, _, route, mut setup, _) = fixture();
        setup.model = ModelRef::new("openai", "gpt-6.2");
        setup.rules.signed_parts = binding.clone();
        setup.view_anchor = Some(true);
        let mut session = Session::new(&route, &setup, Features::NONE, None);
        session.index.extend([
            text(1, "prompt"),
            reasoning_reply(2, "kept", Seal::Encrypted),
            text(3, "anchor"),
        ]);
        let drop_target = if change_before { "prompt" } else { "kept" };
        let part = if change_before { "p" } else { "reply" };
        let view = session.seal(vec![drop(drop_target, part)], &[]).unwrap();
        assert_eq!(view.built_through.as_deref(), Some("anchor"));
        assert_eq!(
            view.new_signed.as_deref(),
            (binding == SignedParts::Bound).then_some("strip")
        );
        assert_eq!(
            view.edits.iter().any(|edit| edit.op == drop("kept", "r")),
            strips
        );

        // This step raced with the earlier edit. In the unchanged-prefix
        // case it instead saw the view already in force when it reasoned.
        let mut newer = reasoning_reply(4, "newer", Seal::Encrypted);
        if !change_before {
            newer = newer.with_generated_under(view.applied());
        }
        session.index.extend([newer]);
        let rendered = render::apply_with_rules(
            session.index.entries(),
            &view,
            &setup.rules,
            rules::Floor::none(),
        )
        .unwrap();
        assert_eq!(
            rendered
                .iter()
                .flat_map(|message| &message.parts)
                .filter(|part| part.seal == Seal::Encrypted)
                .count(),
            if strips { 0 } else { 2 }
        );
    }
}

#[test]
fn view_companion_drops_follow_the_kept_parts_seals() {
    for (seals, dropped, expected) in [
        (
            [Seal::Signed, Seal::Encrypted, Seal::Signed],
            0,
            &[0_usize, 1, 2][..],
        ),
        (
            [Seal::Encrypted, Seal::Signed, Seal::Signed],
            0,
            &[0_usize, 1, 2][..],
        ),
        (
            [Seal::Encrypted, Seal::Signed, Seal::Signed],
            1,
            &[1_usize][..],
        ),
    ] {
        let (mut session, _, _, _, _) = fixture();
        session.conditions.rules.signed_parts = SignedParts::Bound;
        let ids = ["first", "second", "third"];
        session.index.extend(
            std::iter::once(text(1, "prompt")).chain(
                seals
                    .into_iter()
                    .zip(ids)
                    .enumerate()
                    .map(|(i, (seal, mid))| reasoning_reply(i as u64 + 2, mid, seal)),
            ),
        );
        let view = session.seal(vec![drop(ids[dropped], "r")], &[]).unwrap();
        assert_eq!(
            view.edits
                .into_iter()
                .map(|edit| edit.op)
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|&i| drop(ids[i], "r"))
                .collect::<Vec<_>>()
        );
    }
}
