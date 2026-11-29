//! The test profile `@test/memory-desk`: a profile for a personal desk that
//! extends the bundled base with three fact categories of its own (people,
//! commitments, places) and serves the domain `@test/domain-desk`. Tests of
//! every place that takes its categories from the session's profile run a
//! session of that domain, to show none of them assumes the coding profile.

use std::path::Path;
use std::sync::OnceLock;

use serde_json::Value;

use super::*;
use crate::memory_context::{ContextAnswer, ProjectContext};

/// The domain the desk profile serves and is the default for.
pub(crate) const DOMAIN: &str = "@test/domain-desk";
/// How long a commitment lives, as the profile says.
pub(crate) const COMMITMENT_TTL_MS: i64 = 14 * 86_400_000;

/// The desk profile, read from `testdata/memory_profile/test-memory-desk`
/// and loaded by the real loader on the bundled base package, and installed
/// for this test process.
pub(crate) fn desk() -> Profile {
    static DESK: OnceLock<Profile> = OnceLock::new();
    let profile = DESK
        .get_or_init(|| {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("testdata/memory_profile/test-memory-desk");
            let ck = std::fs::read(root.join("ck.json")).unwrap();
            let env: Value = serde_json::from_slice(&ck).unwrap();
            let files = list(&env, "files")
                .iter()
                .map(|file| {
                    let name = text(file, "path");
                    (name.into(), std::fs::read(root.join(name)).unwrap())
                })
                .collect();
            let package = Package::decode(&ck, files).expect("the desk package decodes");
            load_chain(&[bundled::packages()[0].clone(), package]).expect("the desk profile loads")
        })
        .clone();
    install(profile.clone());
    profile
}

/// Entorhinal's recorded answer for a project, with its domain set to
/// `domain`: the reply a project of that domain gets.
pub(crate) fn project_reply(domain: &str) -> Value {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut reply = records[0]["reply"].clone();
    reply["result"]["domain"] = domain.into();
    reply
}

/// The memory context of a project of the desk domain, chosen among the
/// installed profiles as the module's own read chooses.
pub(crate) fn context() -> MemoryContext {
    desk();
    let project: ProjectContext =
        serde_json::from_value(project_reply(DOMAIN)["result"].clone()).unwrap();
    resolve(
        &ContextAnswer::Answer(project),
        &ContextAnswer::NotAnswering,
        &installed(),
    )
}

#[test]
fn the_desk_profile_passes_the_loader_and_is_chosen_for_its_domain() {
    let desk = desk();
    assert_eq!(desk.name, "@test/memory-desk");
    // Not a CortexKit package, so the loader warns, as for any third party.
    assert_eq!(desk.warnings, ["third-party memory profile"]);
    let context = context();
    assert_eq!(context.profile.state, "resolved");
    assert_eq!(
        context.profile.resolution.as_deref(),
        Some("domain_default")
    );
    assert_eq!(context.profile.digest.as_ref(), Some(&desk.digest));
    assert_eq!(prompt_profile(Some(&context)).unwrap().digest, desk.digest);

    let categories = crate::memory_categories::Categories::of_context(&context);
    let facts: Vec<(&str, &str, Option<i64>)> = categories
        .facts()
        .map(|category| (category.tag.as_str(), category.id.as_str(), category.ttl_ms))
        .collect();
    assert_eq!(
        facts,
        [
            ("PEOPLE", "test.desk:people", None),
            (
                "COMMITMENTS",
                "test.desk:commitments",
                Some(COMMITMENT_TTL_MS)
            ),
            ("PLACES", "test.desk:places", None),
        ]
    );
    assert_eq!(categories.colour("PEOPLE"), Some([150, 40, 90]));
    assert_eq!(categories.refused(), None);
}
