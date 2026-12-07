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
/// The reason a check of the software pack at 9.9.9 gives when the
/// document `document` of its nightly task `task` does not render.
fn unrendered(task: &str, document: &str) -> String {
    format!(
        "@cortexkit/memory-swe 9.9.9: its nightly task {task}: the prompt document {document} does not render"
    )
}

#[tokio::test(start_paused = true)]
async fn a_nightly_task_document_holding_a_marker_its_run_does_not_fill_is_refused_at_check() {
    let map = unrendered("swe:map-memories", "dreamer/swe:map-memories/system");
    let review = unrendered(
        "base:review-user-memories",
        "dreamer/base:review-user-memories/user",
    );
    for (file, line, reason) in [
        // A name no task kind fills.
        (
            MAP_SYSTEM,
            "Reviewer note: \u{27e6}reviewer-note\u{27e7}",
            &map,
        ),
        // An opening bracket that starts no marker.
        (MAP_SYSTEM, "A bracket \u{27e6} alone", &map),
        // A name another kind fills, in a document of a kind that fills
        // nothing.
        (
            REVIEW_USER,
            "Project: \u{27e6}projectIdentity\u{27e7}",
            &review,
        ),
    ] {
        assert_eq!(
            checked(&swe_with_line(file, line)).await,
            std::slice::from_ref(reason),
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

/// The software pack republished at 9.9.9 after `edit` changed its
/// manifest.
fn swe_edited(edit: impl FnOnce(&mut Value)) -> Built {
    let swe = &bundled::packages()[1];
    let mut env = swe.env.clone();
    env["version"] = json!("9.9.9");
    edit(&mut env);
    build(env, swe.files.clone())
}

/// The task of `env` whose id is `id`.
fn task<'a>(env: &'a mut Value, id: &str) -> &'a mut Value {
    env["body"]["tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|task| task["id"] == id)
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_task_kind_that_reads_documents_named_after_its_id_is_checked_on_those() {
    // Every kind but the verify kinds reads `dreamer/<task id>/system` and
    // `/user`, whatever its declaration names. Renamed, with the declaration
    // following the new names, every document still exists and renders, but
    // not the ones the task's run reads.
    let pack = swe_edited(|env| {
        for role in ["system", "user"] {
            let old = format!("dreamer/swe:map-memories/{role}");
            let new = format!("{old}.renamed");
            let prompts = env["body"]["prompts"].as_object_mut().unwrap();
            let document = prompts.remove(&old).unwrap();
            prompts.insert(new.clone(), document);
            task(env, "swe:map-memories")["prompts"][role] = json!(new);
        }
    });
    assert_eq!(
        checked(&pack).await,
        ["@cortexkit/memory-swe 9.9.9: its nightly task swe:map-memories reads the prompt document dreamer/swe:map-memories/system, which the pack does not have"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_verify_task_is_checked_on_every_document_its_declaration_names_for_its_run() {
    // The verify kinds read the documents their declaration names, the
    // optional one for memories without a diff included: `verify` reads it
    // for every memory that has no diff.
    let pack = swe_edited(|env| {
        task(env, "swe:verify")["prompts"]
            .as_object_mut()
            .unwrap()
            .remove("user_without_diff");
    });
    assert_eq!(
        checked(&pack).await,
        ["@cortexkit/memory-swe 9.9.9: its nightly task swe:verify reads a prompt document for the role user_without_diff, which the task does not declare"]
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

/// The software pack republished at 9.9.9 with `line` added to the last
/// file of the document task `task_id`'s run reads for prompt role `role`.
fn swe_with_task_line(task_id: &str, role: &str, line: &str) -> Built {
    let swe = &bundled::packages()[1];
    let task = super::super::list(&swe.env["body"], "tasks")
        .iter()
        .find(|task| task["id"] == task_id)
        .unwrap();
    let document =
        crate::dreamer::task::run_document(text(task, "kind"), task_id, &task["prompts"], role)
            .unwrap();
    let file = super::super::list(&swe.env["body"]["prompts"][&document], "sections")
        .iter()
        .filter_map(|section| section["file"].as_str())
        .last()
        .unwrap()
        .to_owned();
    swe_with_line(&file, line)
}

/// A task document that places another run's input frame passes every
/// other check and would fail every run of its task, which fills only its
/// own input frame: the check renders each document with exactly the frame
/// the run fills, and refuses it naming the task and the frame.
#[tokio::test(start_paused = true)]
async fn a_task_document_placing_a_frame_its_run_does_not_fill_is_refused_at_check() {
    let refused = |task: &str, frame: &str| {
        vec![format!(
            "@cortexkit/memory-swe 9.9.9: its nightly task {task} places the frame {frame}, which its run does not fill"
        )]
    };
    for (task, role, frame, expected) in [
        (
            "swe:map-memories",
            "system",
            "verify.input",
            refused("swe:map-memories", "dreamer/verify.input"),
        ),
        (
            "swe:map-memories",
            "user",
            "classify-memories.input",
            refused("swe:map-memories", "dreamer/classify-memories.input"),
        ),
        // A memory with a diff: its message must not place the frame of a
        // memory without one.
        (
            "swe:verify",
            "user",
            "verify.input",
            refused("swe:verify", "dreamer/verify.input"),
        ),
        (
            "swe:verify",
            "user_without_diff",
            "verify.input.with-diff",
            refused("swe:verify", "dreamer/verify.input.with-diff"),
        ),
        // Its own output contract is static text: no run fills it, and none
        // needs to.
        (
            "swe:map-memories",
            "system",
            "map-memories.output-contract",
            vec![],
        ),
    ] {
        let line = format!("\u{27e6}mc:{frame}\u{27e7}");
        assert_eq!(
            checked(&swe_with_task_line(task, role, &line)).await,
            expected,
            "{task} {role}: {frame}"
        );
    }
}
