//! Wire bodies Thalamus recorded for the reasoning rules it declares, read by
//! the decoders the live handlers use: `wire::decode` and `wire::params` for
//! `compaction.setup` (as `transport.rs` does), and
//! `transport::decode_session_entries` for a `session.entries` page. The
//! samples are byte-for-byte what Thalamus sent; `SHA256SUMS` is its own list.

use super::*;
use crate::transport::decode_session_entries;
use cortexkit_role_compaction::part::{body_digest, Seal};
use cortexkit_role_compaction::read::entry_digest;
use cortexkit_role_compaction::ride::RideCause;
use cortexkit_role_compaction::view::Edit;
use cortexkit_role_compaction::{ops, wire};
use serde_json::json;
use sha2::{Digest, Sha256};

const GPT_BOUND: &[u8] = include_bytes!(
    "../testdata/thalamus/reasoning-rules-v1/opencode2-setup-gpt-6.2-sol-bound.json"
);
const OPUS_NONE: &[u8] =
    include_bytes!("../testdata/thalamus/reasoning-rules-v1/opencode2-setup-opus-5-none.json");
const OPUS_FALLBACK: &[u8] = include_bytes!(
    "../testdata/thalamus/reasoning-rules-v1/opencode2-setup-opus-5.5-fallback.json"
);
const PI_PAGE: &[u8] =
    include_bytes!("../testdata/thalamus/reasoning-rules-v1/pi-session-entries-seal-boundary.json");
const SUMS: &str = include_str!("../testdata/thalamus/reasoning-rules-v1/SHA256SUMS");
/// A Setup recorded before these samples. It declares `signed_parts: none`.
const EARLIER_SETUP: &str = include_str!("../testdata/thalamus/omitted-parts-v1/setup.json");

const SAMPLES: [(&str, &[u8]); 4] = [
    ("opencode2-setup-gpt-6.2-sol-bound.json", GPT_BOUND),
    ("opencode2-setup-opus-5-none.json", OPUS_NONE),
    ("opencode2-setup-opus-5.5-fallback.json", OPUS_FALLBACK),
    ("pi-session-entries-seal-boundary.json", PI_PAGE),
];

/// Each Setup sample, the model it names, and the rule it must declare.
const SETUPS: [(&[u8], &str, &str, SignedParts); 3] = [
    (GPT_BOUND, "openai", "gpt-6.2-sol", SignedParts::Bound),
    (OPUS_NONE, "anthropic", "claude-opus-5", SignedParts::None),
    (
        OPUS_FALLBACK,
        "anthropic",
        "claude-opus-5-5",
        SignedParts::Bound,
    ),
];

#[test]
fn samples_match_the_sums_thalamus_published() {
    // The list itself is pinned, so editing a sample and its line together
    // still fails here.
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "19fbd4b3061d4d5a6c2e0869fecbe002babcf6b60a2d2eb9e20072dd62671145"
    );
    let listed: Vec<(&str, &str)> = SUMS
        .lines()
        .map(|line| {
            let (sum, name) = line.split_once("  ").expect("`sum  name` line");
            (name, sum)
        })
        .collect();
    assert_eq!(listed.len(), SAMPLES.len());
    for (name, bytes) in SAMPLES {
        let sum = listed
            .iter()
            .find(|(listed, _)| *listed == name)
            .unwrap_or_else(|| panic!("{name} is not in SHA256SUMS"))
            .1;
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), sum, "{name}");
        assert_ne!(
            bytes.last(),
            Some(&b'\n'),
            "{name} was recorded without a newline"
        );
    }
}

/// The method and parameters exactly as the live handler splits the body.
fn params(body: &[u8]) -> Value {
    let (method, params) = wire::decode(body).expect("compaction envelope");
    assert_eq!(method, ops::COMPACTION_SETUP);
    params
}

fn setup(body: &[u8]) -> SetupRequest {
    wire::params(params(body)).expect("compaction.setup sample")
}

#[test]
fn setups_decode_to_the_declared_rules() {
    for (body, provider, model, signed_parts) in SETUPS {
        let setup = setup(body);
        assert_eq!(setup.model, ModelRef::new(provider, model), "{model}");
        assert_eq!(
            setup.rules,
            ProviderRules::new(signed_parts.clone(), EditCost::Suffix),
            "{model}"
        );
        assert_eq!(setup.preset, "head");
        assert_eq!(setup.view_anchor, Some(true));
        assert_eq!(
            setup.detects,
            [
                RideCause::ModelChange,
                RideCause::EffortChange,
                RideCause::SurfaceChange,
                RideCause::OverLimit,
            ]
        );
        assert_eq!(
            (setup.context_window, setup.output_reserve),
            (200_000, 32_000)
        );
        assert_eq!(setup.newest.as_ref().map(|newest| newest.ordinal), Some(2));
        // Encoding the decoded request gives back every member of the body,
        // so the decoder dropped nothing it did not understand.
        assert_eq!(
            serde_json::to_value(&setup).unwrap(),
            params(body),
            "{model}"
        );
    }
}

#[test]
fn setups_give_the_session_the_declared_rules() {
    for (body, _, model, signed_parts) in SETUPS {
        let setup = setup(body);
        assert_eq!(
            conditions_of(&setup).rules.signed_parts,
            signed_parts,
            "{model}"
        );
        let (_, _, route, _, _) = fixture();
        let session = Session::new(&route, &setup, Features::NONE, None);
        assert_eq!(session.conditions.rules, setup.rules, "{model}");
    }
}

#[tokio::test]
async fn a_later_setup_replaces_the_rules_a_session_held() {
    for (body, _, model, signed_parts) in SETUPS {
        let (_, client, route, mut earlier, settings) = fixture();
        // Start from the other rule, so the sample's own rule is visible.
        earlier.rules.signed_parts = if signed_parts == SignedParts::None {
            SignedParts::Bound
        } else {
            SignedParts::None
        };
        let mut session = Session::new(&route, &earlier, Features::NONE, None);
        let features = session.features;
        session
            .setup(&client, &settings, &route, &setup(body), features)
            .await;
        assert_eq!(
            session.conditions.rules.signed_parts, signed_parts,
            "{model}"
        );
    }
}

/// A reply with encrypted reasoning followed by its text.
fn encrypted_reply(ordinal: u64, mid: &str) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::Assistant,
        ordinal,
        vec![
            Part::new(
                "r",
                PartBody::Reasoning {
                    text: None,
                    text_bytes: None,
                },
            )
            .with_seal(Seal::Encrypted),
            Part::new("reply", PartBody::Text { text: "ok".into() }),
        ],
    )
}

#[test]
fn views_authorize_stripping_only_under_the_bound_samples() {
    // An edit before the newest reasoning: a session whose rules are bound
    // tells the runner to strip reasoning that edit invalidates.
    for (body, _, model, signed_parts) in SETUPS {
        let (_, _, route, _, _) = fixture();
        let mut session = Session::new(&route, &setup(body), Features::NONE, None);
        session
            .index
            .extend([text(1, "prompt"), encrypted_reply(2, "thinking")]);
        let view = session
            .seal(
                vec![EditOp::Drop {
                    mid: "prompt".into(),
                    part: Some("p".into()),
                }],
                &[],
            )
            .unwrap();
        assert_eq!(view.built_through.as_deref(), Some("thinking"), "{model}");
        assert_eq!(
            view.new_signed.as_deref(),
            (signed_parts == SignedParts::Bound).then_some("strip"),
            "{model}"
        );
    }
}

#[test]
fn a_setup_without_declared_rules_is_refused_before_a_session_exists() {
    let (_, earlier) = wire::decode(EARLIER_SETUP.as_bytes()).unwrap();
    let declared: SetupRequest = wire::params(earlier.clone()).expect("earlier Setup sample");
    assert_eq!(
        conditions_of(&declared).rules.signed_parts,
        SignedParts::None
    );

    let mut undeclared = earlier;
    assert!(undeclared
        .as_object_mut()
        .unwrap()
        .remove("rules")
        .is_some());
    let body = wire::encode(ops::COMPACTION_SETUP, &undeclared);
    let refusal = wire::params::<SetupRequest>(params(&body)).unwrap_err();
    // A missing member is refused at the request itself: the field path is
    // empty and the message names the member.
    assert_eq!(refusal.code, wire::codes::INVALID_PARAMS);
    assert_eq!(refusal.message, "missing field `rules`");
    assert_eq!(refusal.detail, Some(json!({"field": ""})));
}

fn pi_page() -> ReadPage {
    decode_session_entries("ses_reasoning_rules", PI_PAGE).expect("session.entries sample")
}

#[test]
fn pi_page_keeps_the_seal_on_each_side_of_the_boundary() {
    let page = pi_page();
    let seals: Vec<_> = page
        .entries
        .iter()
        .map(|entry| {
            let [reasoning, answer] = entry.parts.as_slice() else {
                panic!("{}: expected a reasoning and a text part", entry.mid);
            };
            assert!(
                matches!(reasoning.body, PartBody::Reasoning { .. }),
                "{}",
                entry.mid
            );
            assert!(
                matches!(answer.body, PartBody::Text { .. }),
                "{}",
                entry.mid
            );
            assert_eq!(answer.seal, Seal::None, "{}", entry.mid);
            (entry.mid.as_str(), entry.ordinal, reasoning.seal.clone())
        })
        .collect();
    assert_eq!(
        seals,
        [
            ("msg_00000000", 1, Seal::Signed),
            ("msg_00000002", 3, Seal::Encrypted),
        ]
    );
    assert_eq!(page.token_family.as_deref(), Some("claude-v5/1"));
    assert_eq!(page.token_family_exact, Some(true));
    assert_eq!(
        page.head.newest.as_ref(),
        page.entries.last().map(cursor).as_ref()
    );
    // Encoding the decoded page gives back every member of the body.
    assert_eq!(
        serde_json::to_value(&page).unwrap(),
        serde_json::from_slice::<Value>(PI_PAGE).unwrap()
    );
}

#[test]
fn pi_page_digests_are_the_contract_digests_of_its_contents() {
    for entry in pi_page().entries {
        for part in &entry.parts {
            assert_eq!(
                part.digest,
                body_digest(part.seal.clone(), &part.body),
                "{} part {}",
                entry.mid,
                part.id
            );
        }
        assert_eq!(
            entry.digest,
            entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts),
            "{}",
            entry.mid
        );
    }
}

/// The two sampled replies with a prompt between them, since the page is a
/// read by message id and leaves out ordinal 2.
fn pi_session(signed_parts: SignedParts) -> (Session, Settings) {
    let (_, _, route, _, mut settings) = fixture();
    let mut setup = setup(GPT_BOUND);
    setup.rules.signed_parts = signed_parts;
    let mut session = Session::new(&route, &setup, Features::NONE, None);
    let page = pi_page();
    let mut entries = page.entries.into_iter();
    let first = entries.next().unwrap();
    assert_eq!(
        session.index.extend_counted(
            [first, text(2, "between")].into_iter().chain(entries),
            page.token_family.as_deref(),
        ),
        Extend::Continued
    );
    settings.keep_reasoning_tokens = 0;
    (session, settings)
}

#[test]
fn kept_encrypted_pi_reasoning_is_bound_and_vetoes_clearing_by_age() {
    let encrypted = &pi_page().entries[1].parts[0];
    assert!(crate::neutral::seal_binds_prefix(&encrypted.seal));

    // Under the GPT sample's bound rules, the encrypted reasoning the session
    // keeps stops age clearing of the older signed reasoning.
    let (mut session, settings) = pi_session(setup(GPT_BOUND).rules.signed_parts);
    assert_eq!(session.conditions.rules.signed_parts, SignedParts::Bound);
    assert_eq!(session.usage_after_drops(&settings, 90.0), None);
    assert!(session.build(&settings, None, false, None).0.is_none());

    // The same transcript with rules of none clears that reasoning by age.
    let (mut session, settings) = pi_session(SignedParts::None);
    assert!(session.usage_after_drops(&settings, 90.0).is_some());
    let view = session.build(&settings, None, false, None).0.unwrap();
    assert_eq!(
        view.edits.iter().map(|edit| &edit.op).collect::<Vec<_>>(),
        [&EditOp::Drop {
            mid: "msg_00000000".into(),
            part: Some("0".into()),
        }]
    );
}

#[test]
fn view_library_binds_the_encrypted_pi_reasoning_under_bound_rules() {
    use cortexkit_compaction_view::rules::{invalid_signed_parts, Floor};

    // Dropping the first reply's text changes what the later encrypted
    // reasoning was generated after; the earlier signed part stays valid.
    let entries = pi_page().entries;
    let edits = [Edit::new(
        1,
        EditOp::Drop {
            mid: "msg_00000000".into(),
            part: Some("1".into()),
        },
    )];
    for (body, invalid) in [
        (GPT_BOUND, &[("msg_00000002", "0")][..]),
        (OPUS_FALLBACK, &[("msg_00000002", "0")][..]),
        (OPUS_NONE, &[][..]),
    ] {
        let rules = setup(body).rules;
        let found = invalid_signed_parts(&entries, &edits, &rules, Floor::none());
        assert_eq!(
            found
                .iter()
                .map(|(mid, part)| (mid.as_str(), part.as_str()))
                .collect::<Vec<_>>(),
            invalid,
            "{:?}",
            rules.signed_parts
        );
    }
}
