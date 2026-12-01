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
        Entry::new(
            2,
            "thinking",
            Role::Assistant,
            2,
            vec![reasoning("r", Seal::Encrypted, None)],
        ),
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
fn omitted_encrypted_reasoning_and_encrypted_text_do_not_disable_age_clearing() {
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
                Part::new("text", PartBody::Text { text: "ok".into() }).with_seal(Seal::Encrypted),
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
