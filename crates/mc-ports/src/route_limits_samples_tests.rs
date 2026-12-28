use std::path::Path;

use cortexkit_role_routing::account::AccountForAnswer;
#[cfg(test)]
use cortexkit_role_routing::account_continue::ContinueAnswer;
use cortexkit_role_routing::limits::ResolvedLimits;
#[cfg(test)]
use cortexkit_role_routing::select::SelectAnswer;
use serde::de::DeserializeOwned;
#[cfg(test)]
use sha2::{Digest, Sha256};

use super::read_answer;

const ROOT: &str = concat!(env!("MC_MODULE_MANIFEST_DIR"), "/testdata/route-limits-v1");

fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(ROOT).join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn reply<T: DeserializeOwned>(sample: &str, method: &str) -> T {
    read_answer(method, &bytes(&format!("{sample}.reply.json")))
        .unwrap_or_else(|error| panic!("{sample}: {error}"))
}

fn admission(sample: &str) -> ResolvedLimits {
    reply::<AccountForAnswer>(sample, "route.account_for")
        .limits
        .expect("resolved admission limits")
}

pub fn chatgpt_limits() -> ResolvedLimits {
    admission("chatgpt-placeholder")
}

#[test]
fn route_limit_recordings_match_the_published_sums() {
    let sums = bytes("SHA256SUMS");
    assert_eq!(
        format!("{:x}", Sha256::digest(&sums)),
        "e5e503d3382388dba995c0ff2e01868e68c7b9c2720968f679467b947b839f80"
    );
    for line in std::str::from_utf8(&sums).unwrap().lines() {
        let (expected, name) = line.split_once("  ").unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes(name))),
            expected,
            "{name}"
        );
    }
}

#[test]
fn route_limit_admissions_decode_with_their_numbers_and_sources() {
    for (sample, context, output, context_from, output_from, level, consumer) in [
        (
            "api-key-catalog",
            1_050_000,
            128_000,
            "catalog",
            "catalog",
            None,
            None,
        ),
        (
            "chatgpt-placeholder",
            500_000,
            32_000,
            "catalog",
            "fallback",
            None,
            None,
        ),
        (
            "project-rule",
            250_000,
            32_000,
            "rule",
            "fallback",
            Some("project"),
            Some("mason"),
        ),
        (
            "alfonso-rule",
            300_000,
            16_000,
            "rule",
            "rule",
            Some("alfonso"),
            None,
        ),
    ] {
        let limits = admission(sample);
        assert!(limits.well_formed(), "{sample}");
        assert_eq!(
            (limits.context_tokens, limits.output_tokens),
            (Some(context), Some(output)),
            "{sample}"
        );
        let context_source = limits.source.context_tokens.unwrap();
        assert_eq!(context_source.from.as_str(), context_from, "{sample}");
        assert_eq!(
            context_source.level.as_ref().map(|level| level.as_str()),
            level,
            "{sample}"
        );
        assert_eq!(context_source.workload.as_deref(), consumer, "{sample}");
        assert_eq!(
            limits.source.output_tokens.unwrap().from.as_str(),
            output_from,
            "{sample}"
        );
    }
}

#[test]
fn route_limit_oauth_continuation_decodes_with_unchanged_limits() {
    let ContinueAnswer::Offer(offer) = reply("continue-oauth", "route.account_for") else {
        panic!("expected a continuation offer");
    };
    assert_eq!(offer.credential_id, "credential-2");
    let limits = offer.limits.unwrap();
    assert!(limits.well_formed());
    assert_eq!(
        (limits.context_tokens, limits.output_tokens),
        (Some(200_000), Some(64_000))
    );
    assert_eq!(
        limits.source.context_tokens.unwrap().from.as_str(),
        "catalog"
    );
    assert_eq!(
        limits.source.output_tokens.unwrap().from.as_str(),
        "catalog"
    );
}

#[test]
fn route_limit_select_decodes_both_generations_of_the_fields() {
    let answer: SelectAnswer = reply("select", "route.select");
    assert_eq!(
        (answer.context_window, answer.max_output_tokens),
        (420_000, 16_000)
    );
    let limits = answer.limits.unwrap();
    assert!(limits.well_formed());
    assert_eq!(limits.context_tokens, Some(420_000));
    assert_eq!(limits.output_tokens, Some(16_000));
    for source in [limits.source.context_tokens, limits.source.output_tokens] {
        let source = source.unwrap();
        assert_eq!(source.from.as_str(), "rule");
        assert_eq!(source.level.unwrap().as_str(), "computer");
        assert_eq!(source.key.as_deref(), Some("openai/gpt-6.2-sol"));
    }
}
