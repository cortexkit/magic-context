use super::{Package, Profile, Result};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

#[derive(serde::Serialize)]
pub struct BundledPack {
    pub name: &'static str,
    pub version: &'static str,
    pub role: &'static str,
    pub manifest_sha256: String,
    pub file_count: usize,
    pub total_bytes: usize,
}

/// Describe the built-in publish inputs. Both counts include `ck.json`.
pub fn bundled_pack_inventory() -> Vec<BundledPack> {
    packages()
        .iter()
        .map(|package| BundledPack {
            name: super::text(&package.env, "name"),
            version: super::text(&package.env, "version"),
            role: super::text(&package.env["body"], "role"),
            manifest_sha256: pin_manifest_digest(package),
            file_count: 1 + package.files.len(),
            total_bytes: package.ck_bytes.len()
                + package.files.values().map(Vec::len).sum::<usize>(),
        })
        .collect()
}

/// The bundled packages, decoded and checked once and then shared: each holds
/// every prompt file's bytes, so copying them per call cost a full copy of
/// the profile's files. A caller that needs to change one copies it first.
pub fn packages() -> &'static [Package] {
    static PACKAGES: OnceLock<Vec<Package>> = OnceLock::new();
    PACKAGES.get_or_init(build_packages)
}

fn build_packages() -> Vec<Package> {
    super::history_settings();
    embedded_packages(|_, ck, files| Package::decode(ck, files).expect("validated bundled package"))
}

// Share the raw bytes with the line-ending test before decoding checks their digests.
pub fn embedded_packages<T>(
    mut package: impl FnMut(&str, &[u8], BTreeMap<String, Vec<u8>>) -> T,
) -> Vec<T> {
    vec![
        package("memory-base", include_bytes!("../../../mc-module/profiles/memory-base/ck.json"), BTreeMap::from([
            ("prompts/categories/boundaries.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/categories/boundaries.historian.md").to_vec()),
            ("prompts/categories/communication.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/categories/communication.historian.md").to_vec()),
            ("prompts/categories/identity.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/categories/identity.historian.md").to_vec()),
            ("prompts/categories/preferences.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/categories/preferences.historian.md").to_vec()),
            ("prompts/categories/working-style.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/categories/working-style.historian.md").to_vec()),
            ("prompts/dreamer/review-user-memories/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/dreamer/review-user-memories/system.md").to_vec()),
            ("prompts/dreamer/review-user-memories/user.category-rules.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/dreamer/review-user-memories/user.category-rules.md").to_vec()),
            ("prompts/dreamer/review-user-memories/user.intro.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/dreamer/review-user-memories/user.intro.md").to_vec()),
            ("prompts/dreamer/review-user-memories/user.safety-heading.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/dreamer/review-user-memories/user.safety-heading.md").to_vec()),
            ("prompts/historian/system/anchor-decay.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/anchor-decay.md").to_vec()),
            ("prompts/historian/system/boundary-other-rules.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/boundary-other-rules.md").to_vec()),
            ("prompts/historian/system/categories-intro.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/categories-intro.md").to_vec()),
            ("prompts/historian/system/compartment-boundaries.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/compartment-boundaries.md").to_vec()),
            ("prompts/historian/system/construction-order.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/construction-order.md").to_vec()),
            ("prompts/historian/system/episode-type.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/episode-type.md").to_vec()),
            ("prompts/historian/system/fact-category-definitions.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/fact-category-definitions.md").to_vec()),
            ("prompts/historian/system/fact-routing-test.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/fact-routing-test.md").to_vec()),
            ("prompts/historian/system/facts-general-rules.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/facts-general-rules.md").to_vec()),
            ("prompts/historian/system/how-magic-context-works.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/how-magic-context-works.md").to_vec()),
            ("prompts/historian/system/importance-bands.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/importance-bands.md").to_vec()),
            ("prompts/historian/system/importance-cross-check.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/importance-cross-check.md").to_vec()),
            ("prompts/historian/system/importance-trap.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/importance-trap.md").to_vec()),
            ("prompts/historian/system/inputs.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/inputs.md").to_vec()),
            ("prompts/historian/system/p4-shapes.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/p4-shapes.md").to_vec()),
            ("prompts/historian/system/persona.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/persona.md").to_vec()),
            ("prompts/historian/system/tiers-p1-to-p4.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/tiers-p1-to-p4.md").to_vec()),
            ("prompts/historian/system/tiers-voice-and-cross-tier.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/tiers-voice-and-cross-tier.md").to_vec()),
            ("prompts/historian/system/time-and-certainty.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/time-and-certainty.md").to_vec()),
            ("prompts/historian/system/u-lines.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/u-lines.md").to_vec()),
            ("prompts/historian/system/user-observations-end.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/user-observations-end.md").to_vec()),
            ("prompts/historian/system/user-observations.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/user-observations.md").to_vec()),
            ("prompts/historian/system/what-you-produce.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/what-you-produce.md").to_vec()),
            ("prompts/historian/system/world-experience-split.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/system/world-experience-split.md").to_vec()),
            ("prompts/historian/turn-one/scope.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/turn-one/scope.md").to_vec()),
            ("prompts/historian/turn-two/task.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/historian/turn-two/task.md").to_vec()),
            ("prompts/main-agent/system.memory-guidance.full.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/main-agent/system.memory-guidance.full.md").to_vec()),
            ("prompts/main-agent/system.memory-guidance.light.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/main-agent/system.memory-guidance.light.md").to_vec()),
            ("prompts/main-agent/system.memory-mural-guidance.md".into(), include_bytes!("../../../mc-module/profiles/memory-base/prompts/main-agent/system.memory-mural-guidance.md").to_vec()),
        ])),
        package("memory-swe", include_bytes!("../../../mc-module/profiles/memory-swe/ck.json"), BTreeMap::from([
            ("prompts/categories/architecture.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/architecture.historian.md").to_vec()),
            ("prompts/categories/config-values.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/config-values.historian.md").to_vec()),
            ("prompts/categories/constraints.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/constraints.historian.md").to_vec()),
            ("prompts/categories/dev-environment.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/dev-environment.historian.md").to_vec()),
            ("prompts/categories/engineering-practice.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/engineering-practice.historian.md").to_vec()),
            ("prompts/categories/naming.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/naming.historian.md").to_vec()),
            ("prompts/categories/project-rules.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/categories/project-rules.historian.md").to_vec()),
            ("prompts/dreamer/classify-memories/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/classify-memories/system.md").to_vec()),
            ("prompts/dreamer/classify-memories/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/classify-memories/user.md").to_vec()),
            ("prompts/dreamer/compress-cues/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/compress-cues/system.md").to_vec()),
            ("prompts/dreamer/compress-cues/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/compress-cues/user.md").to_vec()),
            ("prompts/dreamer/curate-workspace/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/curate-workspace/system.md").to_vec()),
            ("prompts/dreamer/curate-workspace/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/curate-workspace/user.md").to_vec()),
            ("prompts/dreamer/curate/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/curate/system.md").to_vec()),
            ("prompts/dreamer/curate/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/curate/user.md").to_vec()),
            ("prompts/dreamer/keeper/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/keeper/system.md").to_vec()),
            ("prompts/dreamer/keeper/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/keeper/user.md").to_vec()),
            ("prompts/dreamer/lift-workspace/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/lift-workspace/system.md").to_vec()),
            ("prompts/dreamer/lift-workspace/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/lift-workspace/user.md").to_vec()),
            ("prompts/dreamer/maintain-docs/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/maintain-docs/system.md").to_vec()),
            ("prompts/dreamer/maintain-docs/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/maintain-docs/user.md").to_vec()),
            ("prompts/dreamer/reflect-patterns/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/reflect-patterns/system.md").to_vec()),
            ("prompts/dreamer/reflect-patterns/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/reflect-patterns/user.md").to_vec()),
            ("prompts/dreamer/refresh-primers/system.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/refresh-primers/system.md").to_vec()),
            ("prompts/dreamer/refresh-primers/user.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/refresh-primers/user.md").to_vec()),
            ("prompts/dreamer/review-user-memories/user.swe-categories.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/dreamer/review-user-memories/user.swe-categories.md").to_vec()),
            ("prompts/events/causal_incident.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/events/causal_incident.historian.md").to_vec()),
            ("prompts/events/trajectory_correction.historian.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/events/trajectory_correction.historian.md").to_vec()),
            ("prompts/historian/reference-seeds.json".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/reference-seeds.json").to_vec()),
            ("prompts/historian/system/anchor-decay.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/anchor-decay.md").to_vec()),
            ("prompts/historian/system/boundary-other-rules.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/boundary-other-rules.md").to_vec()),
            ("prompts/historian/system/compartment-boundaries.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/compartment-boundaries.md").to_vec()),
            ("prompts/historian/system/episode-type.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/episode-type.md").to_vec()),
            ("prompts/historian/system/event-definitions.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/event-definitions.md").to_vec()),
            ("prompts/historian/system/event-extraction-gates.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/event-extraction-gates.md").to_vec()),
            ("prompts/historian/system/events-intro.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/events-intro.md").to_vec()),
            ("prompts/historian/system/facts-general-rules.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/facts-general-rules.md").to_vec()),
            ("prompts/historian/system/how-magic-context-works.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/how-magic-context-works.md").to_vec()),
            ("prompts/historian/system/importance-bands.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/importance-bands.md").to_vec()),
            ("prompts/historian/system/importance-cross-check.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/importance-cross-check.md").to_vec()),
            ("prompts/historian/system/p4-shapes.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/p4-shapes.md").to_vec()),
            ("prompts/historian/system/persona.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/persona.md").to_vec()),
            ("prompts/historian/system/primer-candidates.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/primer-candidates.md").to_vec()),
            ("prompts/historian/system/tiers-p1-to-p4.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/tiers-p1-to-p4.md").to_vec()),
            ("prompts/historian/system/tiers-voice-and-cross-tier.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/tiers-voice-and-cross-tier.md").to_vec()),
            ("prompts/historian/system/user-observations-swe.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/user-observations-swe.md").to_vec()),
            ("prompts/historian/system/what-you-produce.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/what-you-produce.md").to_vec()),
            ("prompts/historian/system/world-experience-split.md".into(), include_bytes!("../../../mc-module/profiles/memory-swe/prompts/historian/system/world-experience-split.md").to_vec()),
        ])),
    ]
}

pub(crate) fn swe() -> Result<Profile> {
    kept_chain(packages())
}

/// What `load_chain` returns for `chain`, loaded once and kept. Prompts and
/// memory-context resolution ask for a pinned profile on every Setup, and
/// loading a chain checks and merges all of it again. The result is kept
/// under the digests of the chain's ck.json bytes, which also pin every
/// archive member, so a package whose bytes differ never gets another
/// package's result. Only for packages exactly as decoded: one whose `env` was
/// edited afterwards still carries its old digest. Outside tests the chains
/// are prefixes of the bundled packages, so this holds one entry per bundled
/// package at most.
pub(super) fn kept_chain(chain: &[Package]) -> Result<Profile> {
    static KEPT: Mutex<BTreeMap<Vec<String>, Result<Profile>>> = Mutex::new(BTreeMap::new());
    let key: Vec<String> = chain.iter().map(pin_manifest_digest).collect();
    // Entries are only inserted whole, so a panic elsewhere while the lock was
    // held can't leave the map half-changed.
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(profile) = kept.get(&key) {
        return profile.clone();
    }
    let profile = super::load_chain(chain);
    kept.insert(key, profile.clone());
    profile
}

/// Entorhinal hashes raw ck.json bytes, not a decoded or canonicalized body.
/// Its catalog publish.rs:21-24,61-62 hashes those bytes; record.rs:151-173
/// verifies the hash and byte identity of the archive member before pinning.
pub(crate) fn pin_manifest_digest(package: &Package) -> String {
    super::sha256(&package.ck_bytes)
}
