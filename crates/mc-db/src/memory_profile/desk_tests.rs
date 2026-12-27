//! The test profile `@test/memory-desk`: a profile for a personal desk that
//! extends the bundled base with three fact categories of its own (people,
//! commitments, places) and serves the domain `@test/domain-desk`. Tests of
//! every place that takes its categories from the session's profile run a
//! session of that domain, to show none of them assumes the coding profile.

use std::path::Path;
use std::sync::OnceLock;

use serde_json::Value;

use super::*;
use crate::memory_profile::{ContextAnswer, ProjectContext};

/// The domain the desk profile serves and is the default for.
pub const DOMAIN: &str = "@test/domain-desk";
/// How long a commitment lives, as the profile says.
pub const COMMITMENT_TTL_MS: i64 = 14 * 86_400_000;

/// The desk profile, read from `testdata/memory_profile/test-memory-desk`
/// and loaded by the real loader on the bundled base package, and installed
/// for this test process.
pub fn desk() -> Profile {
    static DESK: OnceLock<Profile> = OnceLock::new();
    let profile = DESK
        .get_or_init(|| {
            let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../mc-module"))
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

/// The desk profile with a keeper task over its places, but not its people
/// or commitments: what the nightly keeper gets as a project's pack.
pub fn desk_with_keeper() -> Profile {
    let mut profile = desk();
    profile.body["tasks"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "test.desk:keeper", "kind": "keeper", "enabled": true,
            "categories": ["test.desk:places"],
        }));
    profile
}

/// Entorhinal's recorded answer for a project, with its domain set to
/// `domain`: the reply a project of that domain gets.
pub fn project_reply(domain: &str) -> Value {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../../mc-module/testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut reply = records[0]["reply"].clone();
    reply["result"]["domain"] = domain.into();
    reply
}

/// The memory context of a project of the desk domain, chosen among the
/// installed profiles as the module's own read chooses.
pub fn context() -> MemoryContext {
    desk();
    let project: ProjectContext =
        serde_json::from_value(project_reply(DOMAIN)["result"].clone()).unwrap();
    resolve(
        &ContextAnswer::Answer(project),
        &ContextAnswer::NotAnswering,
        &installed(),
    )
}

#[cfg(test)]
#[test]
fn the_desk_profile_passes_the_loader_and_is_chosen_for_its_domain() {
    let desk = desk();
    assert_eq!(desk.name, "@test/memory-desk");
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

/// Desk contexts that chose the desk pack but can't be written with here, by
/// what is wrong with each: its stored tag-to-id lookup lacks a category, it
/// has no lookup at all, or it names a version of the pack this computer
/// doesn't have. Each must write nothing, and never fall back to the bundled
/// coding pack.
pub fn unwritable_contexts() -> [(&'static str, MemoryContext); 3] {
    let mut partial = context();
    partial
        .category_ids
        .as_mut()
        .expect("a chosen context has its lookup")
        .remove("PEOPLE");
    let mut no_lookup = context();
    no_lookup.category_ids = None;
    let mut gone = context();
    gone.profile.version = Some("0.9.0".into());
    gone.profile.digest = Some("0".repeat(64));
    [
        ("partial lookup", partial),
        ("no lookup", no_lookup),
        ("pack gone", gone),
    ]
}

#[cfg(test)]
#[test]
fn a_desk_context_that_cant_be_written_with_is_refused_as_not_on_this_computer() {
    for (shape, context) in unwritable_contexts() {
        assert_eq!(context.profile.state, "resolved", "{shape}");
        assert_eq!(
            crate::memory_categories::refusal(&context),
            Some("This session's memory pack is not on this computer"),
            "{shape}"
        );
        let authority = crate::memory_levels::Authority::from_context(&context)
            .expect("a refused context still gives an authority");
        assert!(authority.categories.refused().is_some(), "{shape}");
        assert_eq!(
            crate::memory_levels::new_row_id("PEOPLE", Some(&authority)),
            None,
            "{shape}"
        );
    }
    // With the pack exactly as it was chosen, writes are allowed.
    assert_eq!(crate::memory_categories::refusal(&context()), None);
}
