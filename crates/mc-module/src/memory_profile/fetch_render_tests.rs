//! What a pack's check builds from a loaded pack, each defended by a pack
//! only that step refuses: every nightly task's documents rendered as its
//! run renders them, with the frame and the markers its run fills, and
//! every prompt document rendered once. Every wait runs on tokio's paused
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
    with_line(&bundled::packages()[1], file, line)
}

fn with_line(swe: &Package, file: &str, line: &str) -> Built {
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

const KEEPER_SYSTEM: &str = "prompts/dreamer/keeper/system.md";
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
    let keeper = unrendered("swe:keeper", "dreamer/swe:keeper/system");
    let review = unrendered(
        "base:review-user-memories",
        "dreamer/base:review-user-memories/user",
    );
    for (file, line, reason) in [
        // A name no task kind fills.
        (
            KEEPER_SYSTEM,
            "Reviewer note: \u{27e6}reviewer-note\u{27e7}",
            &keeper,
        ),
        // An opening bracket that starts no marker.
        (KEEPER_SYSTEM, "A bracket \u{27e6} alone", &keeper),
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
    // Both markers the keeper fills are allowed in its document.
    assert_eq!(
        checked(&swe_with_line(
            KEEPER_SYSTEM,
            "Project: \u{27e6}projectIdentity\u{27e7}. Tools: \u{27e6}keeper.tools\u{27e7}"
        ))
        .await,
        Vec::<String>::new()
    );
}

/// The software pack republished at 9.9.9 after `edit` changed its
/// manifest.
fn swe_edited(swe: &Package, edit: impl FnOnce(&mut Value)) -> Built {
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
    let pack = swe_edited(&bundled::packages()[1], |env| {
        for role in ["system", "user"] {
            let old = format!("dreamer/swe:keeper/{role}");
            let new = format!("{old}.renamed");
            let prompts = env["body"]["prompts"].as_object_mut().unwrap();
            let document = prompts.remove(&old).unwrap();
            prompts.insert(new.clone(), document);
            task(env, "swe:keeper")["prompts"][role] = json!(new);
        }
    });
    assert_eq!(
        checked(&pack).await,
        ["@cortexkit/memory-swe 9.9.9: its nightly task swe:keeper reads the prompt document dreamer/swe:keeper/system, which the pack does not have"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_verify_task_is_checked_on_every_document_its_declaration_names_for_its_run() {
    // The verify kinds read the documents their declaration names, the
    // optional one for memories without a diff included: `verify` reads it
    // for every memory that has no diff.
    let pack = swe_edited(&crate::memory_profile::legacy_swe_packages()[1], |env| {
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

/// The software pack republished at 9.9.9 with `line` added to the last
/// file of the document task `task_id`'s run reads for prompt role `role`.
fn swe_with_task_line(task_id: &str, role: &str, line: &str) -> Built {
    let swe = if task_id == "swe:verify" {
        &crate::memory_profile::legacy_swe_packages()[1]
    } else {
        &bundled::packages()[1]
    };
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
        .next_back()
        .unwrap()
        .to_owned();
    with_line(swe, &file, line)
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
            "swe:keeper",
            "system",
            "verify.input",
            refused("swe:keeper", "dreamer/verify.input"),
        ),
        (
            "swe:keeper",
            "user",
            "classify-memories.input",
            refused("swe:keeper", "dreamer/classify-memories.input"),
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
        ("swe:keeper", "system", "keeper.output-contract", vec![]),
    ] {
        let line = format!("\u{27e6}mc:{frame}\u{27e7}");
        assert_eq!(
            checked(&swe_with_task_line(task, role, &line)).await,
            expected,
            "{task} {role}: {frame}"
        );
    }
}

/// The legal fixture with `line` added to its summarizer persona, which its
/// `historian/system` document places.
fn legal_with_persona_line(line: &str) -> Built {
    let (env, mut files) = legal_parts();
    let persona = files.get_mut("prompts/historian/persona.md").unwrap();
    persona.extend_from_slice(line.as_bytes());
    persona.push(b'\n');
    build(env, files)
}

/// The legal fixture with a main agent's guidance document of its own whose
/// text is `text`.
fn legal_with_guidance(text: &str) -> Built {
    let (mut env, mut files) = legal_parts();
    env["body"]["prompts"]["main-agent/system.memory-guidance.light"] = json!({
        "sections": [{"id": "body", "override": true, "file": "prompts/main-agent/light.md"}]
    });
    files.insert(
        "prompts/main-agent/light.md".to_owned(),
        text.as_bytes().to_vec(),
    );
    build(env, files)
}

/// A summarizer or main-agent document that places a nightly task's input
/// frame is refused at check: no task's run renders it, so the frame's
/// sample text, with its runtime markers unfilled, would reach the model.
#[tokio::test(start_paused = true)]
async fn a_summarizer_or_main_agent_document_placing_a_task_input_is_refused_at_check() {
    let refused = |pack: &Built, document: &str, frame: &str| {
        vec![format!(
            "{} {}: its prompt document {document} places the frame {frame}, which only a nightly task's run fills",
            pack.id().name,
            pack.id().version
        )]
    };
    let cases = [
        (
            legal_with_persona_line("\u{27e6}mc:dreamer/curate.input\u{27e7}"),
            "historian/system",
            "dreamer/curate.input",
        ),
        // A frame named without its `dreamer/` prefix is the same frame.
        (
            legal_with_persona_line("\u{27e6}mc:verify.input.with-diff\u{27e7}"),
            "historian/system",
            "dreamer/verify.input.with-diff",
        ),
        (
            swe_with_line(
                "prompts/historian/system/persona.md",
                "\u{27e6}mc:classify-memories.input\u{27e7}",
            ),
            "historian/system",
            "dreamer/classify-memories.input",
        ),
        (
            legal_with_guidance("Keep what matters.\n\u{27e6}mc:map-memories.input\u{27e7}\n"),
            "main-agent/system.memory-guidance.light",
            "dreamer/map-memories.input",
        ),
    ];
    for (pack, document, frame) in &cases {
        assert_eq!(
            checked(pack).await,
            refused(pack, document, frame),
            "{document}: {frame}"
        );
    }
    // Controls: the same documents with a frame that is no task's input.
    assert_eq!(
        checked(&legal_with_persona_line("Keep the decisions.")).await,
        Vec::<String>::new()
    );
    assert_eq!(
        checked(&legal_with_guidance("Keep what matters.\n")).await,
        Vec::<String>::new()
    );
}

/// The summarizer itself renders without the tasks' input frames: a profile
/// whose summarizer document places one, however it got there, is refused
/// when the summarizer builds its prompts, not sent with the sample text.
#[test]
fn the_summarizer_refuses_a_document_placing_a_task_input() {
    let mut profile = load_chain(&bundled::packages()[..=1]).unwrap();
    assert!(crate::summary::prompts::SummaryPrompts::from_profile(&profile).is_ok());
    profile.body["prompts"]["historian/system"]["sections"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "probe", "mc": "dreamer/curate.input"}));
    let Err(error) = crate::summary::prompts::SummaryPrompts::from_profile(&profile) else {
        panic!("the summarizer rendered a document placing a task's input frame");
    };
    assert!(
        error.contains("MC frame dreamer/curate.input not found"),
        "{error}"
    );
}

/// A task document that places another kind's output contract, or the
/// summarizer's, is refused at check: it would ask the task's model for a
/// reply its run's parser does not read.
#[tokio::test(start_paused = true)]
async fn a_task_document_placing_another_kinds_output_contract_is_refused_at_check() {
    let refused = |task: &str, frame: &str| {
        vec![format!(
            "@cortexkit/memory-swe 9.9.9: its nightly task {task} places the output contract {frame}, which is not its own"
        )]
    };
    for (task, role, placed, expected) in [
        (
            "swe:curate",
            "user",
            "classify-memories.output-contract",
            refused("swe:curate", "dreamer/classify-memories.output-contract"),
        ),
        (
            "swe:keeper",
            "system",
            "verify.output-contract",
            refused("swe:keeper", "dreamer/verify.output-contract"),
        ),
        (
            "swe:keeper",
            "system",
            "historian/output-contract",
            refused("swe:keeper", "historian/output-contract"),
        ),
        // Its own contract placed once more is the module's own text, and
        // what its parser reads.
        ("swe:curate", "user", "curate.output-contract", vec![]),
    ] {
        let line = format!("\u{27e6}mc:{placed}\u{27e7}");
        assert_eq!(
            checked(&swe_with_task_line(task, role, &line)).await,
            expected,
            "{task} {role}: {placed}"
        );
    }
}

/// No built-in pack is refused by the check: each compiled chain that is a
/// profile passes every step the check runs, and each pack republished at
/// another version is accepted (the abstract base pack as a parent).
#[tokio::test(start_paused = true)]
async fn every_built_in_pack_passes_the_check() {
    let packages = bundled::packages();
    for at in 0..packages.len() {
        let name = text(&packages[at].env, "name").to_owned();
        let id = PackId {
            name: name.clone(),
            version: text(&packages[at].env, "version").to_owned(),
            manifest_sha256: "a".repeat(64),
        };
        if let Ok(profile) = load_chain(&packages[..=at]) {
            assert_eq!(consumers(&id, &profile), Ok(()), "{name}");
        }
        let copy = crate::memory_profile::pack_fixtures::compiled_at(at, "9.9.9");
        if at == 0 {
            // The base pack is abstract: only ever a parent.
            let child = stacked_on(&copy);
            let fake = Fake::serving(&[&copy, &child]);
            let held = Arc::<Loader>::default()
                .get(fake, &child.pack, std::slice::from_ref(&copy.pack), far())
                .await;
            assert!(
                held.as_ref().err().is_none(),
                "{name}: {:?}",
                held.as_ref().err()
            );
        } else {
            assert_eq!(checked(&copy).await, Vec::<String>::new(), "{name}");
        }
    }
}

/// The legal fixture built on `parent`, a republished base pack.
fn stacked_on(parent: &Built) -> Built {
    let version = parent.id().version.clone();
    crate::memory_profile::pack_fixtures::legal(|env| {
        env["requires"]["packages"]["@cortexkit/memory-base"] = json!(format!("={version}"));
    })
}
