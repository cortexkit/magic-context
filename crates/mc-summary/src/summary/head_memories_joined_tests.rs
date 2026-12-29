use std::collections::{HashMap, HashSet};

use crate::context_db::StoredMemory;
use crate::count::Counter;
use crate::head_memories::{test_support::row, Row};
use crate::memory_categories::Categories;

// What the head should do once one selection picks the memories of every
// level (global, workspace, project) for `m[0]` and profile lines become
// global memories in `m[1]`'s update lines. Each test below states one such
// expectation that the selection's first version did not meet.

static NO_CLASSES: std::sync::LazyLock<HashMap<String, String>> =
    std::sync::LazyLock::new(Default::default);

/// The head's inputs for `rows` alone: no summaries, no docs, and the
/// default memory and profile budgets.
fn head_inputs(rows: &[Row]) -> crate::summary::head::Inputs<'_> {
    crate::summary::head::Inputs {
        counter: Counter::for_model(None),
        summaries: &[],
        docs: "",
        rows,
        classes: &NO_CLASSES,
        categories: crate::memory_categories::Categories::bundled(),
        guide_at: None,
        now_ms: 0,
        gone: &[],
        history_budget_tokens: 60_000,
        history_local_budget_tokens: 60_000,
        memory_budget_tokens: 4_000,
        profile_budget_tokens: 4_000,
    }
}

/// `m[0]` lists the user profile as bare bullets, with no memory ids. When
/// the person archives a profile line after the fold, `m[0]` keeps showing
/// that bullet until the next fold, so `m[1]` must tell the model which
/// bullet no longer holds. A line that names only the memory id leaves the
/// model with no way to match it to a bullet.
#[test]
fn review_an_archived_profile_line_is_identifiable_in_m1() {
    use crate::summary::head::{delta, fold};
    let at_fold = [
        row(1, "global", "USER", "prefers tea"),
        row(2, "global", "USER", "works late"),
    ];
    let baseline = fold(&head_inputs(&at_fold), None);
    assert!(
        baseline
            .m0
            .contains("<user-profile>\n#1: prefers tea\n#2: works late\n</user-profile>"),
        "{}",
        baseline.m0
    );
    let mut archived = at_fold[0].clone();
    archived.status = "archived".into();
    let gone = [archived];
    let still = [at_fold[1].clone()];
    let mut later = head_inputs(&still);
    later.gone = &gone;
    let (m1, _, _) = delta(&baseline, &later);
    assert!(
        baseline.m0.contains("#1") || m1.contains("prefers tea"),
        "m[1] retracts profile line 1 by id only, and m[0]'s bullets carry no ids:\nm0:\n{}\nm1:\n{m1}",
        baseline.m0
    );
}

/// A profile line deleted for good (the person's delete in the apps removes
/// the row) leaves no row to read back. Its removal line must still name the
/// level `m[0]` showed it at, the user profile, not the project block.
#[test]
fn review_a_deleted_profile_line_is_removed_at_the_global_level() {
    use crate::summary::head::{delta, fold};
    let baseline = fold(
        &head_inputs(&[row(1, "global", "USER", "prefers tea")]),
        None,
    );
    let (m1, _, _) = delta(&baseline, &head_inputs(&[]));
    assert!(
        m1.contains(r#"<removed id="1" level="global"/>"#),
        "a deleted profile line is reported at the wrong level:\n{m1}"
    );
}

/// With memory off, `m[0]` holds no memory blocks in either format, so the
/// new memory format gives it nothing to re-render: a head rendered with
/// memory off before memory levels must not fold for the format alone.
#[test]
fn review_the_memory_format_alone_does_not_fold_a_head_with_memory_off() {
    use crate::summary::head::{Baseline, Shape, MEMORY_FORMAT};
    let rendered = Shape {
        memory_enabled: false,
        project_docs_disabled: false,
        agent_memory_owner: None,
        agent_memory_workspace: None,
        memory_budget_tokens: 4_000,
        history_budget_tokens: 9_652,
        history_budget_percentage_bp: Some(1_500),
        profile_budget_tokens: None,
    };
    let now = Shape {
        profile_budget_tokens: Some(4_000),
        ..rendered.clone()
    };
    // A baseline from before memory levels: format 0.
    let before = Baseline {
        shape: Some(rendered.clone()),
        ..Baseline::default()
    };
    assert_eq!(before.memory_format, 0);
    assert!(
        !before.format_fold_due(now.memory_enabled) && !rendered.requires_fold(&now),
        "a memory-off head folds for the memory format alone"
    );
    // With memory on, the same baseline folds once.
    assert!(before.format_fold_due(true));
    assert_ne!(before.memory_format, MEMORY_FORMAT);
}

/// A baseline saved by the build before memory levels, read back and used
/// for `m[1]` before its format fold (a `/ctx-flush`, which never folds, or
/// an execute pass that rebuilds while the fold waits out heavy thinking).
/// Its `m[0]` already shows the user profile, so `m[1]` must not announce
/// the same profile line as a new memory.
#[test]
fn review_an_old_baseline_used_before_its_fold_adds_no_profile_line_m0_shows() {
    use crate::summary::head::{delta, Baseline};
    let old: Baseline = serde_json::from_str(
        r#"{"through_sequence":-1,"max_memory_id":3,"withheld":[],
            "shown":{"3":{"state":"text","text":"Files are kebab-case."}},
            "profile_max_id":1,
            "profile_digest":"fc194943a86ff851fc97659dbea6028c18feef8baa8281ceafbd4bea107492c1",
            "m0":"<user-profile>\n- Prefers short answers\n</user-profile>\n\n<project-memory>\n<NAMING>\n#3: Files are kebab-case.\n</NAMING>\n</project-memory>",
            "committed":[],"seen":{"3":"Files are kebab-case."},
            "shape":{"memory_enabled":true,"memory_budget_tokens":4000,
                     "history_budget_tokens":60000,"history_budget_percentage_bp":1500},
            "mural":null}"#,
    )
    .expect("a baseline the previous build saved");
    let mut profile = row(100, "global", "USER_MEMORY", "User prefers short answers");
    profile.learned = (Some(1), 1);
    let rows = [
        row(3, "project", "NAMING", "Files are kebab-case."),
        profile,
    ];
    let (m1, _, _) = delta(&old, &head_inputs(&rows));
    assert!(
        !m1.contains(r#"<added id="100" level="global""#),
        "m[1] announces a profile line m[0] already shows:\n{m1}"
    );
}

/// The mural draws the project memories the head's text leaves out for
/// room. A memory the selection hides because a newer one overrides it is
/// not left out for room, so the mural must not draw it either.
#[test]
fn review_the_mural_leaves_out_a_memory_the_head_hides_by_override() {
    let replaced = row(1, "project", "NAMING", "snake case");
    let mut replacing = row(2, "project", "NAMING", "kebab case");
    replacing.overrides = Some(1);
    let rows = [replaced, replacing];
    let chosen = crate::summary::head::chosen_at_fold(&head_inputs(&rows));
    assert_eq!(chosen.shown, HashSet::from([2]));
    let memories: Vec<StoredMemory> = rows.iter().map(Row::stored).collect();
    let cues: HashMap<i64, crate::mural::Cue> = memories
        .iter()
        .map(|memory| {
            (
                memory.id,
                crate::mural::Cue {
                    text: Some(format!("cue {}", memory.id)),
                    hash: Some(crate::mural::content_hash(&memory.content)),
                },
            )
        })
        .collect();
    let drawn: Vec<i64> = crate::mural::entries(
        &memories,
        &cues,
        &chosen.left_out(&rows),
        Categories::bundled(),
    )
    .iter()
    .map(|entry| entry.id)
    .collect();
    assert!(
        !drawn.contains(&1),
        "the mural draws memory 1, which memory 2 overrides: {drawn:?}"
    );
}
