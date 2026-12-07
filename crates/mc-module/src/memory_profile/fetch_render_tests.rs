//! What a pack's check builds from a loaded pack, each defended by a pack
//! only that step refuses: every nightly task's documents rendered as its
//! run renders them, every prompt document rendered once, and the category
//! list with each category's decay class. Every wait runs on tokio's paused
//! clock.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};

use super::*;
use crate::memory_profile::consumer;
use crate::memory_profile::pack_fixtures::{build, far, legal_parts, Built, Fake};

/// The software pack republished at 9.9.9, with `line` added as the last
/// line of its member `file`.
fn swe_with_line(file: &str, line: &str) -> Built {
    let swe = &bundled::packages()[1];
    let mut env = swe.env.clone();
    env["version"] = json!("9.9.9");
    let mut files = swe.files.clone();
    let text = files.get_mut(file).expect("a member of the software pack");
    text.extend_from_slice(line.as_bytes());
    text.push(b'\n');
    build(env, files)
}

/// A check of `pack` alone: its refusal reasons, empty when accepted.
async fn checked(pack: &Built) -> Vec<String> {
    let loader: Arc<Loader> = Arc::default();
    let answer = consumer::answer(
        &loader,
        Fake::serving(&[pack]),
        consumer::CHECK,
        json!({"plan_id": "p", "packages": [{
            "name": pack.id().name,
            "version": pack.id().version,
            "kind": consumer::KIND,
            "manifest_sha256": pack.id().manifest_sha256,
            "archive_sha256": pack.pack.archive_sha256,
            "root": true,
        }]}),
    )
    .await
    .unwrap();
    if answer["ok"] == true {
        assert!(answer["card_section"].is_string(), "{answer}");
        return Vec::new();
    }
    answer["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|refusal| refusal["reason"].as_str().unwrap().to_owned())
        .collect()
}

const MAP_SYSTEM: &str = "prompts/dreamer/map-memories/system.md";
const REVIEW_USER: &str = "prompts/dreamer/review-user-memories/user.swe-categories.md";
const TASK_REFUSED: &str =
    "@cortexkit/memory-swe 9.9.9: the prompt documents of one of its nightly tasks do not render";

#[tokio::test(start_paused = true)]
async fn a_nightly_task_document_holding_a_marker_its_run_does_not_fill_is_refused_at_check() {
    for (file, line) in [
        // A name no task kind fills.
        (MAP_SYSTEM, "Reviewer note: \u{27e6}reviewer-note\u{27e7}"),
        // An opening bracket that starts no marker.
        (MAP_SYSTEM, "A bracket \u{27e6} alone"),
        // A name another kind fills, in a document of a kind that fills
        // nothing.
        (REVIEW_USER, "Project: \u{27e6}projectIdentity\u{27e7}"),
    ] {
        assert_eq!(
            checked(&swe_with_line(file, line)).await,
            [TASK_REFUSED],
            "{file}: {line}"
        );
    }
    // The marker its run fills, in the document of a kind that fills it.
    assert_eq!(
        checked(&swe_with_line(
            MAP_SYSTEM,
            "Project: \u{27e6}projectIdentity\u{27e7}"
        ))
        .await,
        Vec::<String>::new()
    );
}

#[tokio::test(start_paused = true)]
async fn a_prompt_document_no_other_step_renders_is_rendered_at_load() {
    // A main agent's guidance document: no nightly task and no summarizer
    // prompt renders it, so only the render of every document refuses a
    // member of it that does not end with a newline.
    let (mut env, mut files): (Value, BTreeMap<String, Vec<u8>>) = legal_parts();
    env["body"]["prompts"]["main-agent/system.memory-guidance.light"] = json!({
        "sections": [{"id": "body", "override": true, "file": "prompts/main-agent/light.md"}]
    });
    files.insert(
        "prompts/main-agent/light.md".to_owned(),
        b"Keep what matters.".to_vec(),
    );
    let pack = build(env, files);
    let fake = Fake::serving(&[&pack]);
    let outcome = Arc::<Loader>::default()
        .get(fake, &pack.pack, &[], far())
        .await;
    let failure = match outcome {
        Ok(_) => panic!("the pack loaded"),
        Err(failure) => failure,
    };
    assert_eq!(failure.code, "prompt_invalid");
    assert_eq!(
        failure.reason,
        format!(
            "{} {}: one of its prompt texts does not render (prompt_invalid)",
            pack.id().name,
            pack.id().version
        )
    );
}

#[test]
fn a_category_without_a_decay_class_is_refused_by_the_category_step() {
    // The schema and the chain's checks give every category a decay class,
    // so no pack that loads reaches this step without one; the step is
    // checked on a loaded profile changed afterwards.
    let mut profile = load_chain(bundled::packages()).unwrap();
    let id = PackId {
        name: "@acme/memory-x".to_owned(),
        version: "1.0.0".to_owned(),
        manifest_sha256: "a".repeat(64),
    };
    assert_eq!(consumers(&id, &profile), Ok(()));
    profile.body["categories"][0]
        .as_object_mut()
        .unwrap()
        .remove("decay_class");
    let failure = consumers(&id, &profile).unwrap_err();
    assert_eq!(failure.code, "category_invalid");
    assert_eq!(
        failure.reason,
        "@acme/memory-x 1.0.0: its memory categories do not build"
    );
}
