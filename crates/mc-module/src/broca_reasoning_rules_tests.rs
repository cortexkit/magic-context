//! Wire bodies Broca recorded for the reasoning rules it declares, read by
//! the decoders the live handlers use: `wire::decode` and `wire::params` for
//! `compaction.setup` (each file is the whole request frame, as `transport.rs`
//! receives it), and `transport::decode_session_entries` for a
//! `session.entries` page. The samples are byte-for-byte what Broca sent;
//! `SHA256SUMS` is its own list.

use super::*;
use crate::module::{Module, ModuleError};
use crate::transport::{decode_session_entries, SubcRunnerClient};
use cortexkit_compaction_view::render::{apply_with_rules, apply_with_rules_at};
use cortexkit_compaction_view::rules::{
    check, check_at, invalid_signed_parts, invalid_signed_parts_at, Floor,
};
use cortexkit_role_compaction::part::{body_digest, Seal};
use cortexkit_role_compaction::read::entry_digest;
use cortexkit_role_compaction::ride::RideCause;
use cortexkit_role_compaction::setup::SetupAnswer;
use cortexkit_role_compaction::view::Edit;
use cortexkit_role_compaction::{ops, wire};
use sha2::{Digest, Sha256};

const GPT_TRUE: &[u8] =
    include_bytes!("../testdata/broca-reasoning-rules-v1/setup-gpt-6.2-sol-chatgpt-fact-true.json");
const OPUS_FALSE: &[u8] = include_bytes!(
    "../testdata/broca-reasoning-rules-v1/setup-claude-opus-5-anthropic-fact-false.json"
);
const OPUS_55_ABSENT: &[u8] = include_bytes!(
    "../testdata/broca-reasoning-rules-v1/setup-claude-opus-5-5-anthropic-fact-absent.json"
);
const OPUS_55_TRUE: &[u8] = include_bytes!(
    "../testdata/broca-reasoning-rules-v1/setup-claude-opus-5-5-anthropic-fact-true.json"
);
const PAGE: &[u8] = include_bytes!(
    "../testdata/broca-reasoning-rules-v1/entries-gpt-6.2-sol-chatgpt-fact-true.json"
);
const SUMS: &str = include_str!("../testdata/broca-reasoning-rules-v1/SHA256SUMS");

const SAMPLES: [(&str, &[u8]); 5] = [
    ("entries-gpt-6.2-sol-chatgpt-fact-true.json", PAGE),
    (
        "setup-claude-opus-5-5-anthropic-fact-absent.json",
        OPUS_55_ABSENT,
    ),
    (
        "setup-claude-opus-5-5-anthropic-fact-true.json",
        OPUS_55_TRUE,
    ),
    ("setup-claude-opus-5-anthropic-fact-false.json", OPUS_FALSE),
    ("setup-gpt-6.2-sol-chatgpt-fact-true.json", GPT_TRUE),
];

/// Each Setup sample, the model it names, and the rule it must declare.
const SETUPS: [(&[u8], &str, &str, SignedParts); 4] = [
    (GPT_TRUE, "openai", "gpt-6.2-sol", SignedParts::Bound),
    (OPUS_FALSE, "anthropic", "claude-opus-5", SignedParts::None),
    (
        OPUS_55_ABSENT,
        "anthropic",
        "claude-opus-5-5",
        SignedParts::Bound,
    ),
    (
        OPUS_55_TRUE,
        "anthropic",
        "claude-opus-5-5",
        SignedParts::Bound,
    ),
];

const USER_MID: &str = "g43a7ae0ef1762121.5";
const REPLY_MID: &str = "g43a7ae0ef1762121.6";

#[test]
fn samples_match_the_sums_broca_published() {
    // The list itself is pinned, so editing a sample and its line together
    // still fails here.
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS)),
        "029c2b0dab66ed1585703d4f96c1ded43d5e13a8c21ec0198080e3a03cf879d4"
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
    }
}

/// The method and parameters exactly as the live handler splits the frame.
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
        assert_eq!(
            setup.model,
            ModelRef::new(provider, model).with_service_tier("standard"),
            "{model}"
        );
        assert_eq!(
            setup.rules,
            ProviderRules::new(signed_parts.clone(), EditCost::Suffix),
            "{model}"
        );
        assert_eq!(setup.preset, "default");
        assert_eq!(setup.view_anchor, Some(true));
        // Broca's recording provider declared no optional Setup members.
        assert_eq!(setup.signed_floor, None);
        assert_eq!(setup.statement_seq, None);
        assert_eq!(setup.statement_epoch, None);
        assert_eq!(setup.applied_view, None);
        assert_eq!(
            setup.detects,
            [
                RideCause::ChainReset,
                RideCause::ModelChange,
                RideCause::EffortChange,
                RideCause::TierChange,
                RideCause::AccountChange,
                RideCause::SurfaceChange,
                RideCause::OverLimit,
            ]
        );
        assert_eq!(setup.context_window, 200_000);
        assert_eq!(setup.newest.as_ref().map(|newest| newest.ordinal), Some(1));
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
fn opus_5_5_with_the_fact_true_equals_the_fallback_apart_from_mid_and_now() {
    let without_run_values = |body: &[u8]| {
        let mut params = params(body);
        let object = params.as_object_mut().unwrap();
        assert!(object.remove("now").is_some());
        let newest = object["newest"].as_object_mut().unwrap();
        assert!(newest.remove("mid").is_some());
        params
    };
    assert_ne!(params(OPUS_55_TRUE), params(OPUS_55_ABSENT));
    assert_eq!(
        without_run_values(OPUS_55_TRUE),
        without_run_values(OPUS_55_ABSENT)
    );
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
        // Without a declared floor, Setup names none.
        assert_eq!(session.signed_floor(), None, "{model}");
    }
}

fn route() -> Route {
    Route {
        session: SessionRef::new("broca", "fixture", "s1"),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    }
}

#[tokio::test]
async fn the_live_handler_refuses_broca_setups_for_their_preset() {
    let client = SubcRunnerClient::new(
        "unused-connection-file".into(),
        std::sync::Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
    );
    let module = Module::new(
        client,
        crate::config::Config::from(Settings::default()),
        None,
        None,
    );
    for (body, _, model, _) in SETUPS {
        let refused = module.setup(route(), setup(body));
        assert!(
            matches!(&refused, Err(ModuleError::UnknownPreset(preset)) if preset == "default"),
            "{model}: {refused:?}"
        );
    }
    // The same request under a preset the handler knows is taken, so the
    // preset alone decides the refusal.
    let mut known = setup(GPT_TRUE);
    known.preset = "head".into();
    assert!(matches!(
        module.setup(route(), known),
        Ok(SetupAnswer::Ready)
    ));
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

fn page() -> ReadPage {
    decode_session_entries("s1", PAGE).expect("session.entries sample")
}

#[test]
fn page_carries_the_encrypted_reasoning_as_a_digest_only() {
    let page = page();
    let [prompt, reply] = page.entries.as_slice() else {
        panic!("expected two entries");
    };
    assert_eq!(
        (prompt.ordinal, prompt.mid.as_str(), &prompt.role),
        (1, USER_MID, &Role::User)
    );
    assert_eq!(
        (reply.ordinal, reply.mid.as_str(), &reply.role),
        (2, REPLY_MID, &Role::Assistant)
    );
    let [reasoning, answer] = reply.parts.as_slice() else {
        panic!("expected a reasoning and a text part");
    };
    assert_eq!(reasoning.id, "0");
    assert_eq!(reasoning.seal, Seal::Encrypted);
    assert_eq!(
        reasoning.body,
        PartBody::Reasoning {
            text: None,
            text_bytes: None,
        }
    );
    assert_eq!((reasoning.tag, reasoning.tokens), (None, None));
    assert!(!reasoning.omitted);
    assert!(matches!(answer.body, PartBody::Text { .. }));
    assert_eq!(answer.seal, Seal::None);
    assert_eq!(
        page.token_family.as_deref(),
        Some("o200k/1+img:openai-1.2-512-none-2048-2500-65535-none-true")
    );
    assert_eq!(page.token_family_exact, Some(true));
    assert_eq!(
        page.head.newest.as_ref(),
        page.entries.last().map(cursor).as_ref()
    );
    // The GPT Setup named the page's first entry as the newest one.
    assert_eq!(setup(GPT_TRUE).newest, page.entries.first().map(cursor));
    // Encoding the decoded page gives back every member of the body.
    assert_eq!(
        serde_json::to_value(&page).unwrap(),
        serde_json::from_slice::<Value>(PAGE).unwrap()
    );
}

#[test]
fn page_digests_are_the_contract_digests_and_the_page_indexes() {
    let page = page();
    for entry in &page.entries {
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
    let mut index = Index::default();
    assert_eq!(
        index.extend_counted(page.entries.clone(), page.token_family.as_deref()),
        Extend::Continued
    );
    assert!(index.ends_at(page.head.newest.as_ref()));
    // Reading the same page again matches every held digest.
    assert_eq!(
        index.extend_counted(page.entries, page.token_family.as_deref()),
        Extend::Continued
    );
    assert!(index.find(REPLY_MID, "0").is_some());
}

/// The page, then a newer prompt and a newer reply with signed reasoning, so
/// the encrypted reasoning is no longer the newest and clearing by age could
/// reach it.
fn page_session(signed_parts: SignedParts) -> (Session, Settings) {
    let (_, _, route, _, mut settings) = fixture();
    let mut setup = setup(GPT_TRUE);
    setup.rules.signed_parts = signed_parts;
    let mut session = Session::new(&route, &setup, Features::NONE, None);
    let page = page();
    let signed = Entry::new(
        4,
        "newer-reply",
        Role::Assistant,
        4,
        vec![Part::new(
            "r",
            PartBody::Reasoning {
                text: None,
                text_bytes: Some(8_000),
            },
        )
        .with_seal(Seal::Signed)],
    );
    assert_eq!(
        session.index.extend_counted(
            page.entries
                .into_iter()
                .chain([text(3, "newer-prompt"), signed]),
            page.token_family.as_deref(),
        ),
        Extend::Continued
    );
    settings.keep_reasoning_tokens = 0;
    (session, settings)
}

#[test]
fn kept_encrypted_reasoning_is_bound_and_vetoes_clearing_by_age() {
    let reasoning = &page().entries[1].parts[0];
    assert!(crate::neutral::seal_binds_prefix(&reasoning.seal));

    // Even under rules of none, building a view does not clear this page's
    // 8-token reasoning, so the age lane the views use is asked directly.
    let age_drops = |session: &Session| {
        let context = lanes::Context {
            index: &session.index,
            edited: &lanes::Edited::default(),
            protected_tools: &Default::default(),
            keep_first_message: false,
            signed_floor: None,
        };
        session.age_reasoning_drops(&context, 0)
    };

    // Under the GPT sample's bound rules, the kept encrypted reasoning stops
    // clearing by age.
    let (session, _) = page_session(setup(GPT_TRUE).rules.signed_parts);
    assert_eq!(session.conditions.rules.signed_parts, SignedParts::Bound);
    assert_eq!(age_drops(&session), []);

    // The same transcript with rules of none clears that reasoning by age.
    let (session, _) = page_session(SignedParts::None);
    assert_eq!(
        age_drops(&session),
        [(
            (REPLY_MID.to_owned(), "0".to_owned()),
            lanes::Shape::Default
        )]
    );
}

fn drop_prompt() -> EditOp {
    EditOp::Drop {
        mid: USER_MID.into(),
        part: Some("0".into()),
    }
}

#[test]
fn plan_version_4_does_not_bind_the_encrypted_reasoning() {
    // Dropping the prompt changes what the encrypted reasoning was generated
    // after. Version 5 binds it; version 4 binds signed parts only.
    let entries = page().entries;
    let rules = setup(GPT_TRUE).rules;
    let edits = [Edit::new(1, drop_prompt())];
    let invalid = vec![(REPLY_MID.to_owned(), "0".to_owned())];
    assert_eq!(
        invalid_signed_parts(&entries, &edits, &rules, Floor::none()),
        invalid
    );
    assert_eq!(
        invalid_signed_parts_at(5, &entries, &edits, &rules, Floor::none()),
        Some(invalid)
    );
    assert_eq!(
        invalid_signed_parts_at(4, &entries, &edits, &rules, Floor::none()),
        Some(Vec::new())
    );
    assert!(check(&entries, &edits, &rules, Floor::none()).is_err());
    assert_eq!(
        check_at(4, &entries, &edits, &rules, Floor::none()),
        Some(Ok(()))
    );

    // The module plans with the current rules, so its view also drops the
    // encrypted reasoning. Checked at version 4, that view is accepted and
    // renders as it does at version 5.
    let (_, _, route, _, _) = fixture();
    let mut session = Session::new(&route, &setup(GPT_TRUE), Features::NONE, None);
    session.index.extend(entries.clone());
    let view = session.seal(vec![drop_prompt()], &[]).unwrap();
    assert!(view.edits.iter().any(|edit| edit.op
        == EditOp::Drop {
            mid: REPLY_MID.into(),
            part: Some("0".into()),
        }));
    assert_eq!(
        check_at(4, &entries, &view.edits, &rules, Floor::none()),
        Some(Ok(()))
    );
    let current = apply_with_rules(&entries, &view, &rules, Floor::none()).unwrap();
    assert_eq!(
        apply_with_rules_at(4, &entries, &view, &rules, Floor::none())
            .unwrap()
            .unwrap(),
        current
    );

    // A newer encrypted reply that raced with the view: version 5 strips it
    // under the view's authorization, version 4 keeps it.
    let mut raced = entries;
    raced.extend([text(3, "newer"), encrypted_reply(4, "raced")]);
    let encrypted = |rendered: Vec<cortexkit_compaction_view::render::RenderedMessage>| {
        rendered
            .iter()
            .flat_map(|message| &message.parts)
            .filter(|part| part.seal == Seal::Encrypted)
            .count()
    };
    assert_eq!(
        encrypted(apply_with_rules(&raced, &view, &rules, Floor::none()).unwrap()),
        0
    );
    assert_eq!(
        encrypted(
            apply_with_rules_at(4, &raced, &view, &rules, Floor::none())
                .unwrap()
                .unwrap()
        ),
        1
    );
}
