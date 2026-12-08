//! Independent probe: a live pack change must not change any byte of the
//! views a head serves until a fold. Two identical heads run the same steps;
//! only one of them takes another pack's outcome between the first view and
//! the next ones.

use super::*;
use crate::memory_context::ContextAnswer;
use cortexkit_role_compaction::view::View;

const FOLD_CLOCK: i64 = 1_700_000_000_000;

fn coding_context() -> crate::memory_profile::MemoryContext {
    let mut answer = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    crate::memory_profile::resolve(
        &ContextAnswer::Answer(serde_json::from_value(answer["result"].take()).unwrap()),
        &ContextAnswer::NotAnswering,
        &[],
    )
}

fn step(session: &mut Session, settings: &Settings) -> Option<String> {
    let (view, _) =
        Session::at_fold_time(FOLD_CLOCK, || session.build(settings, None, false, None));
    if let Some(view) = &view {
        session.accept(view.clone());
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
    }
    view.map(|view: View| serde_json::to_string(&view).unwrap())
}

fn insert(session: &Session, id: i64, category: &str, tag: &str, text: &str) {
    super::head_bytes_tests::execute(
        session,
        &format!(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES ({id},'project','own','{category}','{tag}','{text}','hp{id}',75,2,2,2,2);"
        ),
    );
}

#[test]
fn probe_pack_change_serves_identical_view_bytes_until_a_fold() {
    let control_dir = tempfile::tempdir().unwrap();
    let changed_dir = tempfile::tempdir().unwrap();
    let (mut control, settings) = super::head_bytes_tests::head(control_dir.path());
    let (mut changed, _) = super::head_bytes_tests::head(changed_dir.path());
    let coding = coding_context();
    control.set_memory_context(coding.clone());
    changed.set_memory_context(coding.clone());
    let first = (step(&mut control, &settings), step(&mut changed, &settings));
    assert!(first.0.is_some());
    // Paths differ between the two temp dirs; compare with the folder masked.
    let mask = |text: Option<String>, dir: &std::path::Path| {
        text.map(|text| text.replace(&*dir.to_string_lossy(), "<dir>"))
    };
    assert_eq!(
        mask(first.0, control_dir.path()),
        mask(first.1, changed_dir.path())
    );

    let mut desk = crate::memory_profile::desk_tests::context();
    desk.project_id = coding.project_id.clone();
    desk.workspace_id = coding.workspace_id.clone();
    assert_ne!(desk.profile.name, coding.profile.name);
    assert!(
        changed.apply_project_context(1, desk),
        "the pack change is taken"
    );

    let mut steps = Vec::new();
    steps.push((
        "nothing new",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    insert(
        &control,
        4,
        "swe:project-rules",
        "PROJECT_RULES",
        "Ship small commits.",
    );
    insert(
        &changed,
        4,
        "swe:project-rules",
        "PROJECT_RULES",
        "Ship small commits.",
    );
    steps.push((
        "memory added",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    super::head_bytes_tests::add_summary(&control, 4, "Later work on the parser.");
    super::head_bytes_tests::add_summary(&changed, 4, "Later work on the parser.");
    for session in [&mut control, &mut changed] {
        session.load_summaries();
        session.summary_unshown = true;
    }
    steps.push((
        "newer summary",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    control.head_stale = true;
    changed.head_stale = true;
    steps.push((
        "head rebuilt",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    for (name, a, b) in &steps {
        println!(
            "probe step {name}: control view {} bytes, changed view {} bytes",
            a.as_ref().map_or(0, String::len),
            b.as_ref().map_or(0, String::len)
        );
        assert_eq!(
            mask(a.clone(), control_dir.path()),
            mask(b.clone(), changed_dir.path()),
            "{name}: a pack change altered the served view before a fold"
        );
    }
    assert!(
        steps.iter().any(|(_, a, _)| a.is_some()),
        "at least one step served a view"
    );
    // Sanity: the categories do reach the head at a fold, so the comparison
    // above could have failed.
    control.fold_due = true;
    changed.fold_due = true;
    let fold = (step(&mut control, &settings), step(&mut changed, &settings));
    println!(
        "probe fold: control {} bytes, changed {} bytes",
        fold.0.as_ref().map_or(0, String::len),
        fold.1.as_ref().map_or(0, String::len)
    );
    assert_ne!(
        mask(fold.0, control_dir.path()),
        mask(fold.1, changed_dir.path()),
        "a fold renders the new pack's groups"
    );
}
