use super::*;
use crate::memory_profile::prompt_profile;

const INPUT: &str = "dreamer/classify-memories.input";

#[test]
fn a_task_fills_its_input_frame_and_the_profiles_markers() {
    let profile = prompt_profile(None).unwrap();
    let (system, user) = task_prompts(
        &profile,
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
fn an_unfilled_marker_or_an_unknown_frame_is_refused() {
    let profile = prompt_profile(None).unwrap();
    let error = task_prompts(
        &profile,
        "swe:classify-memories",
        "user",
        &[(INPUT, "pool")],
        &[],
    )
    .unwrap_err();
    assert!(error.contains("⟦projectIdentity⟧ is not filled"), "{error}");
    // Without its input the frame's sample shape stays, and its markers are
    // refused too.
    let error = task_prompts(
        &profile,
        "swe:classify-memories",
        "user",
        &[],
        &[("projectIdentity", "p")],
    )
    .unwrap_err();
    assert!(error.contains("is not filled"), "{error}");
    let error = task_prompts(
        &profile,
        "swe:classify-memories",
        "user",
        &[("dreamer/nope", "x")],
        &[],
    )
    .unwrap_err();
    assert_eq!(error, "no frame dreamer/nope");
}

/// A memory's own text may contain the marker brackets; it is input, not a
/// slot, so it goes to the model as written instead of failing every run.
#[test]
fn input_text_with_marker_brackets_is_sent_as_written() {
    let profile = prompt_profile(None).unwrap();
    let memory = "[9] NAMING (current: importance=50 scope=project shareable=false)\nFrames use ⟦mc:…⟧ markers; ⟦projectIdentity⟧ is filled at render.";
    let (_, user) = task_prompts(
        &profile,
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
