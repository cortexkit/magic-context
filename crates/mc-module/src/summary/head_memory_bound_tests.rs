//! The memory blocks' budget is limited to the history budget's share of the
//! window, so a large `memory.injection_budget_tokens` cannot make the
//! history head bigger than the model's window.

use super::*;

/// The history budget of a window with the default 65 percent execute
/// threshold and 15 percent history share.
fn history_budget(window: u64) -> u64 {
    (window as f64 * 0.65 * 0.15) as u64
}

#[test]
fn a_large_memory_budget_is_limited_to_the_history_budget() {
    // 200k window: 19,500 tokens of history budget.
    assert_eq!(history_budget(200_000), 19_500);
    assert_eq!(
        bounded_memory_budgets(200_000, 4_000, history_budget(200_000)),
        (15_500, 4_000)
    );
    // 1M window: 97,500.
    assert_eq!(
        bounded_memory_budgets(200_000, 4_000, history_budget(1_000_000)),
        (93_500, 4_000)
    );
    assert_eq!(
        bounded_memory_budgets(50_000, 4_000, history_budget(1_000_000)),
        (50_000, 4_000)
    );
    // A history budget below the profile's leaves no memory budget.
    assert_eq!(bounded_memory_budgets(4_000, 4_000, 3_000), (0, 3_000));
    // An unknown window (no history budget) changes nothing.
    assert_eq!(bounded_memory_budgets(200_000, 4_000, 0), (200_000, 4_000));
}

#[test]
fn a_small_memory_budget_is_unchanged() {
    for window in [200_000, 1_000_000] {
        assert_eq!(
            bounded_memory_budgets(4_000, 4_000, history_budget(window)),
            (4_000, 4_000)
        );
    }
}

fn rule(id: i64) -> Row {
    Row::from_stored(
        "project",
        &crate::context_db::StoredMemory {
            id,
            project_path: "pj".into(),
            category: "PROJECT_RULES".into(),
            content: format!(
                "Rule {id}: run the migration checks for module {id} before merging, and record the result in the release notes for module {id}."
            ),
            importance: Some(70),
            status: "active".into(),
            ..crate::context_db::StoredMemory::default()
        },
    )
}

static NO_CLASSES: std::sync::LazyLock<std::collections::HashMap<String, String>> =
    std::sync::LazyLock::new(Default::default);

fn inputs(rows: &[Row], window: u64, memory_budget: u64) -> Inputs<'_> {
    Inputs {
        counter: crate::count::Counter::for_model(None),
        summaries: &[],
        docs: "",
        rows,
        classes: &NO_CLASSES,
        categories: crate::memory_categories::Categories::bundled(),
        guide_at: None,
        now_ms: 0,
        gone: &[],
        history_budget_tokens: history_budget(window),
        history_local_budget_tokens: history_budget(window),
        memory_budget_tokens: memory_budget,
        profile_budget_tokens: 4_000,
    }
}

/// 200,000 tokens of memory budget on a 200k window: without the limit the
/// fold's memory blocks alone would hold more than the window.
#[test]
fn a_fold_with_a_large_memory_budget_stays_inside_the_window() {
    let rows: Vec<Row> = (1..=8_000).map(rule).collect();
    for window in [200_000, 1_000_000] {
        let inputs = inputs(&rows, window, 200_000);
        let total: u64 = rows
            .iter()
            .map(|row| inputs.counter.count(&row.content))
            .sum();
        assert!(
            total > 2 * history_budget(window) && total > 200_000,
            "the fixture must hold more than the history budget and a 200k window: {total}"
        );
        let baseline = fold(&inputs, None);
        let m0 = inputs.counter.count(&baseline.m0);
        assert!(
            m0 <= history_budget(window) + history_budget(window) / 10,
            "{window}: m[0] holds {m0} tokens, over the history budget {}",
            history_budget(window)
        );
        assert!(m0 < window, "{window}: m[0] holds {m0} tokens");
    }
}

#[test]
fn a_fold_with_a_small_memory_budget_shows_what_it_did() {
    let rows: Vec<Row> = (1..=400).map(rule).collect();
    let bounded = inputs(&rows, 200_000, 4_000);
    let unbounded = Inputs {
        history_budget_tokens: 0,
        ..inputs(&rows, 200_000, 4_000)
    };
    assert_eq!(shown_at_fold(&bounded), shown_at_fold(&unbounded));
}

#[test]
fn the_memory_updates_allowance_uses_the_limited_budget() {
    let rows: Vec<Row> = Vec::new();
    let small = inputs(&rows, 200_000, 4_000);
    assert_eq!(updates_allowance(&small), updates_allowance_tokens(8_000));
    let large = inputs(&rows, 200_000, 200_000);
    assert_eq!(
        updates_allowance(&large),
        updates_allowance_tokens(history_budget(200_000))
    );
    let wide = inputs(&rows, 1_000_000, 200_000);
    assert_eq!(
        updates_allowance(&wide),
        updates_allowance_tokens(history_budget(1_000_000))
    );
}
