use super::*;
use crate::memory_profile::prompt_profile;

const INPUT: &str = "dreamer/classify-memories.input";

#[test]
fn a_task_fills_its_input_frame_and_the_profiles_markers() {
    let profile = prompt_profile(None).unwrap();
    let (system, user) = task_prompts(
        &profile,
        "classify-memories",
        "swe:classify-memories",
        "user",
        &[(INPUT, "### Memory pool to classify\n[7] PROJECT_RULES (current: importance=50 scope=project shareable=false)\nRun the gate before pushing.")],
        &[("projectIdentity", "pj-test")],
    )
    .unwrap();
    // The system prompt is the profile's own document.
    assert!(
        system.starts_with("You are a memory classifier"),
        "{system}"
    );
    assert!(!system.contains('⟦'));
    // The message keeps the profile's wording around the filled slot.
    assert!(
        user.starts_with("## Task: Classify Project Memories\n\n**Project:** pj-test\n"),
        "{user}"
    );
    assert!(user.contains("[7] PROJECT_RULES (current: importance=50 scope=project shareable=false)\nRun the gate before pushing."));
    // The frame's sample shape is gone.
    assert!(!user.contains("anchor.content"));
    assert!(!user.contains('⟦'));
}

#[test]
fn an_unfilled_marker_or_an_unlisted_frame_is_refused() {
    // A marker no run fills, added to the last file of the classify
    // message: the run fills every name its kind lists, and the marker
    // stays, so it is refused.
    let mut profile = Profile::clone(&prompt_profile(None).unwrap());
    let section = profile.body["prompts"]["dreamer/swe:classify-memories/user"]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|section| section["file"].is_string())
        .unwrap()
        .clone();
    let package = profile
        .packages
        .iter_mut()
        .find(|package| package.env["name"] == section["_from"])
        .unwrap();
    package
        .files
        .get_mut(section["file"].as_str().unwrap())
        .unwrap()
        .extend_from_slice("⟦reviewer-note⟧\n".as_bytes());
    let error = task_prompts(
        &profile,
        "classify-memories",
        "swe:classify-memories",
        "user",
        &[(INPUT, "pool")],
        &[("projectIdentity", "p")],
    )
    .unwrap_err();
    assert!(error.contains("⟦reviewer-note⟧ is not filled"), "{error}");
    let profile = prompt_profile(None).unwrap();
    // A run fills exactly the frame its kind lists for the role: none, two,
    // or another one is refused before anything is rendered.
    for (inputs, named) in [
        (vec![], "[]"),
        (
            vec![(INPUT, "x"), ("dreamer/verify.input", "y")],
            r#"["dreamer/classify-memories.input", "dreamer/verify.input"]"#,
        ),
        (vec![("dreamer/nope", "x")], r#"["dreamer/nope"]"#),
    ] {
        let error = task_prompts(
            &profile,
            "classify-memories",
            "swe:classify-memories",
            "user",
            &inputs,
            &[("projectIdentity", "p")],
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("a classify-memories run fills the frames {named} for its user document, but its kind lists [\"dreamer/classify-memories.input\"]")
        );
    }
}

/// A run fills exactly the runtime markers its task kind lists, the same
/// names a memory pack's check renders the kind's documents with: a run
/// that fills another name, or leaves a listed one out, is refused before
/// anything is rendered, so a document the check passed can't fail at run
/// time over a marker the check did not fill.
#[test]
fn a_run_fills_exactly_the_markers_its_task_kind_lists() {
    let profile = prompt_profile(None).unwrap();
    let render = |kind: &str, values: &[(&str, &str)]| {
        task_prompts(
            &profile,
            kind,
            "swe:classify-memories",
            "user",
            &[(INPUT, "pool")],
            values,
        )
    };
    assert!(render("classify-memories", &[("projectIdentity", "p")]).is_ok());
    let error = render(
        "classify-memories",
        &[("projectIdentity", "p"), ("reviewer-note", "x")],
    )
    .unwrap_err();
    assert_eq!(
        error,
        r#"a classify-memories run fills the markers ["projectIdentity", "reviewer-note"], but its kind lists ["projectIdentity"]"#
    );
    let error = render("lift-workspace", &[("projectIdentity", "p")]).unwrap_err();
    assert!(error.starts_with("a lift-workspace run fills"), "{error}");
    let error = render("no-such-kind", &[]).unwrap_err();
    assert_eq!(
        error,
        "no-such-kind is not a task kind a memory pack may declare"
    );
}

/// Every task kind the module runs lists the markers its run fills, and
/// the input frame it fills for each prompt role it renders besides the
/// system document.
#[test]
fn every_task_kind_the_module_runs_lists_its_markers_and_frames() {
    for task in crate::dreamer::tasks() {
        let kind = task.kind();
        assert!(
            crate::memory_profile::TASK_KINDS.contains(&kind),
            "{kind} is missing from the kinds whose input frames a pack's check refuses elsewhere"
        );
        assert!(crate::memory_profile::task_fills(kind).is_some(), "{kind}");
        for role in crate::memory_profile::task_prompt_roles(kind).unwrap() {
            if role != "system" {
                let frame = crate::memory_profile::task_input(kind, role);
                assert!(
                    frame.is_some_and(|frame| crate::memory_profile::FRAMES
                        .iter()
                        .any(|(name, _)| *name == frame)),
                    "{kind} {role}"
                );
            }
        }
    }
}

/// A run renders with its own input frame and output contract only: a
/// document placing another run's input frame, another kind's output
/// contract or the summarizer's is refused when the run renders it, so
/// neither unfilled sample text nor a reply shape its parser does not read
/// reaches the model.
#[test]
fn a_run_refuses_a_document_placing_another_runs_frame() {
    let base = prompt_profile(None).unwrap();
    let run = |profile: &Profile| {
        task_prompts(
            profile,
            "curate",
            "swe:curate",
            "user",
            &[("dreamer/curate.input", "THE INPUT")],
            &[("projectIdentity", "P"), ("curate.category", "C")],
        )
    };
    let (_, user) = run(&base).unwrap();
    assert!(user.contains("THE INPUT"));
    for frame in [
        "dreamer/classify-memories.input",
        "dreamer/classify-memories.output-contract",
        "historian/output-contract",
    ] {
        let mut profile = Profile::clone(&base);
        profile.body["prompts"]["dreamer/swe:curate/user"]["sections"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id": "other", "mc": frame}));
        let error = run(&profile).unwrap_err();
        assert!(
            error.contains(&format!("MC frame {frame} not found")),
            "{error}"
        );
    }
    // Its own contract placed once more is accepted.
    let mut profile = Profile::clone(&base);
    profile.body["prompts"]["dreamer/swe:curate/user"]["sections"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"id": "own", "mc": "dreamer/curate.output-contract"}));
    assert!(run(&profile).is_ok());
}

/// The output contracts are each kind's own and the summarizer's: every
/// Magic Context frame that is an output contract, and nothing else. Every
/// task kind the module runs names its contract, and every built-in task's
/// documents place it.
#[test]
fn the_output_contracts_are_the_kinds_and_the_summarizers() {
    let contracts = crate::memory_profile::output_contracts();
    let frames: std::collections::BTreeSet<&str> = crate::memory_profile::FRAMES
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| name.ends_with("output-contract"))
        .collect();
    assert_eq!(contracts, frames);
    for task in crate::dreamer::tasks() {
        let contract = crate::memory_profile::task_contract(task.kind());
        assert!(
            contract.is_some_and(|contract| contracts.contains(contract)),
            "{}",
            task.kind()
        );
    }
    let profile = prompt_profile(None).unwrap();
    for task in profile.body["tasks"].as_array().unwrap() {
        let kind = task["kind"].as_str().unwrap();
        let id = task["id"].as_str().unwrap();
        let contract = crate::memory_profile::task_contract(kind).unwrap();
        let placed: std::collections::BTreeSet<String> = ["system", "user"]
            .into_iter()
            .filter_map(|role| run_document(kind, id, &task["prompts"], role))
            .flat_map(|document| {
                crate::memory_profile::document_frames(&profile, &document).unwrap()
            })
            .collect();
        assert!(
            placed.contains(contract.trim_start_matches("dreamer/")),
            "{id} places {placed:?}"
        );
    }
}

/// A memory's own text may contain the marker brackets; it is input, not a
/// slot, so it goes to the model as written instead of failing every run.
#[test]
fn input_text_with_marker_brackets_is_sent_as_written() {
    let profile = prompt_profile(None).unwrap();
    let memory = "[9] NAMING (current: importance=50 scope=project shareable=false)\nFrames use ⟦mc:…⟧ markers; ⟦projectIdentity⟧ is filled at render.";
    let (_, user) = task_prompts(
        &profile,
        "classify-memories",
        "swe:classify-memories",
        "user",
        &[(INPUT, memory)],
        &[("projectIdentity", "pj-test")],
    )
    .unwrap();
    assert!(user.contains(memory), "{user}");
    assert!(!user.contains('\u{E000}'));
}

/// Planning reads the store through [`ReadStore`]: a read works, a write
/// fails with SQLite's read-only refusal and changes nothing, and the
/// shared connection writes again afterwards, even when the read panicked.
/// This is what keeps a planner from writing around the engine's write
/// gate: every planner's store access is a [`ReadStore`] read.
#[test]
fn planning_can_read_the_store_but_never_write_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let store = ReadStore::new(&db);
    let count: i64 = store
        .with_connection(|conn| {
            conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(count, 0);

    let wrote = store.with_connection(|conn| {
        conn.execute("UPDATE dream_schedules SET watermark_json = '{}'", [])?;
        conn.execute("CREATE TABLE planned(x INTEGER)", [])
    });
    assert!(
        matches!(
            &wrote,
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ReadOnly
        ),
        "{wrote:?}"
    );
    let planned: bool = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'planned')",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert!(!planned);

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.with_connection(|_| -> rusqlite::Result<()> { panic!("a planner failed") })
    }));
    assert!(panicked.is_err());
    db.with_connection(|conn| conn.execute("CREATE TABLE written(x INTEGER)", []))
        .unwrap();
}
