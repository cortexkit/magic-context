use std::time::Instant;

use crate::context_db::StoredCompartment;
use crate::count::Counter;
use crate::summary::head::{fold_with_counts, Inputs};
use crate::summary::index::Summaries;
use crate::summary::line::{PieceCounts, NOT_SHOWN, TITLE};
use crate::summary::render::{SummaryBody, Visibility};

use super::run::{prefix_len, undated_plan, undated_reference, visible_share};
use super::{history_run, HistoryStretch};

fn summary(sequence: i64) -> StoredCompartment {
    let content = format!(
        "Changed {sequence}: {}",
        "Inspect the history and retain the decision. ".repeat(8)
    );
    StoredCompartment {
        sequence,
        start_message: 8 * sequence,
        end_message: 8 * sequence + 7,
        title: format!("Change {sequence}"),
        p1: Some(content.clone().into()),
        p2: Some("Checked the result and preserved the original decisions.".into()),
        p3: Some("Preserved original decisions.".into()),
        p4: Some("Preserved decisions.".into()),
        content: content.into(),
        importance: (sequence % 100 + 1) as i32,
        created_at: sequence,
        ..Default::default()
    }
}

fn stretches(count: i64, members: usize) -> Vec<HistoryStretch> {
    (0..count)
        .map(|i| HistoryStretch {
            stretch_index: i + 1,
            first_sequence: i * members as i64 + 1,
            last_sequence: (i + 1) * members as i64,
            members,
            ..Default::default()
        })
        .collect()
}

#[test]
fn the_run_ends_at_the_newest_strictly_under_threshold_without_gaps() {
    use Visibility::{Body, Heading, Hidden};
    let summaries = [Heading, Hidden, Body, Body, Hidden, Hidden, Body, Heading];
    let visible: Vec<_> = (1..).zip(summaries).collect();
    let stretches = stretches(4, 2);
    for percent in 0..=100 {
        let expected = match percent {
            0 => 0,
            1..=75 => 3,
            _ => 4,
        };
        assert_eq!(
            prefix_len(&stretches, &visible, f64::from(percent) / 100.0, 0.5),
            expected,
            "{percent}%"
        );
    }
    assert_eq!(prefix_len(&stretches[3..], &visible, 0.75, 0.5), 0);
}

#[test]
fn visibility_counts_rendered_headings_not_the_numeric_form() {
    let mut legacy = summary(1);
    legacy.legacy = 1;
    let mut no_p4 = summary(3);
    no_p4.p4 = Some("   ".into());
    let current = summary(4);
    let show = |row: &StoredCompartment, form| SummaryBody::from(row).visibility(&row.title, form);
    let two_legacy = [
        show(&legacy, 4),
        show(&legacy, 4),
        show(&current, NOT_SHOWN),
        show(&current, NOT_SHOWN),
        show(&current, NOT_SHOWN),
    ];
    assert_eq!(visible_share(two_legacy, 5, 0.5), 0.2);
    assert_eq!(show(&no_p4, 4), Visibility::Heading);
    assert_eq!(show(&current, TITLE), Visibility::Heading);
    assert_eq!(show(&current, 4), Visibility::Body);
    assert_eq!(show(&StoredCompartment::default(), 1), Visibility::Hidden);
}

#[test]
fn computing_the_run_keeps_the_dated_fold_bytes_and_counts_unchanged() {
    let counter = Counter::for_model(None);
    let rows: Vec<_> = (1..=120).map(summary).collect();
    let mut dated = rows.clone();
    for row in &mut dated {
        row.start_date = Some("2026-11-27".into());
        row.end_date = Some("2026-11-28".into());
    }
    let stretches = stretches(6, 20);
    let mut session = Summaries::default();
    session.replace(dated.clone());
    let inputs = Inputs {
        counter,
        summaries: &dated,
        docs: "",
        rows: &[],
        classes: &Default::default(),
        now_ms: 0,
        gone: &[],
        history_budget_tokens: 400,
        history_local_budget_tokens: 400,
        memory_budget_tokens: 0,
        profile_budget_tokens: 0,
    };
    let fold = || fold_with_counts(&inputs, &Default::default(), None, session.counts());
    let before = fold();
    let before_counts = session.counts().known(counter, &dated);
    assert!(before_counts.iter().any(|c| *c != PieceCounts::default()));
    assert!(before.m0.contains("2026-11-27"));
    let first = history_run(&stretches, &dated, 400.0, counter, session.undated_counts());
    assert!(!first.is_empty());
    assert_eq!(session.counts().known(counter, &dated), before_counts);
    let warm = history_run(&stretches, &rows, 400.0, counter, session.undated_counts());
    let cold = history_run(&stretches, &rows, 400.0, counter, &Default::default());
    assert_eq!(first, warm);
    assert_eq!(first, cold);
    assert_eq!(before.m0, fold().m0);
    assert_eq!(before_counts, session.counts().known(counter, &dated));
}

#[test]
fn replacing_and_truncating_summaries_prune_both_count_caches() {
    let counter = Counter::for_model(None);
    let rows: Vec<_> = (1..=6).map(summary).collect();
    let stretches = stretches(2, 2);
    let mut session = Summaries::default();
    session.replace(rows.clone());
    let inputs = Inputs {
        counter,
        summaries: &rows,
        docs: "",
        rows: &[],
        classes: &Default::default(),
        now_ms: 0,
        gone: &[],
        history_budget_tokens: 10_000,
        history_local_budget_tokens: 10_000,
        memory_budget_tokens: 0,
        profile_budget_tokens: 0,
    };
    fold_with_counts(&inputs, &Default::default(), None, session.counts());
    history_run(
        &stretches,
        &rows,
        10_000.0,
        counter,
        session.undated_counts(),
    );
    let lengths = |s: &Summaries| (s.counts().len(), s.undated_counts().len());
    assert_eq!(lengths(&session), (6, 6));
    session.replace([rows[..2].to_vec(), rows[3..].to_vec()].concat());
    assert_eq!(lengths(&session), (5, 5));
    session.truncate(2);
    assert_eq!(lengths(&session), (2, 2));
}

#[test]
fn optimized_undated_plan_matches_reference_forms_counts_and_run() {
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    let settings = crate::memory_profile::history_settings();
    for size in [0, 1, 50, 4_000] {
        let mut rows: Vec<_> = (1..=size).map(summary).collect();
        for row in &mut rows {
            row.start_date = Some("2026-11-27".into());
            row.end_date = Some("2026-11-28".into());
            match row.sequence % 11 {
                1 if row.sequence != 1 => {
                    *row = StoredCompartment {
                        sequence: row.sequence,
                        ..Default::default()
                    }
                }
                2 => row.p4 = Some("   ".into()),
                3 => {
                    row.legacy = 1;
                    row.content = "U: Use this form with legacy content.".into();
                }
                4 => row.legacy = 1,
                5 => row.p1 = None,
                6 => row.p3 = None,
                7 => row.title.push_str("<&>\n## heading"),
                _ => {}
            }
        }
        let mut stretches = stretches(size.div_euclid(10), 10);
        for stretch in &mut stretches {
            stretch.members = rows
                [(stretch.first_sequence - 1) as usize..stretch.last_sequence as usize]
                .iter()
                .filter(|r| !SummaryBody::from(*r).is_no_content(&r.title))
                .count();
        }
        for budget in [200.0, 1_000_000.0] {
            let cache = Default::default();
            let (expected, expected_visible, expected_counts) =
                undated_reference(&rows, budget, counter);
            for _ in 0..2 {
                let (actual, actual_visible) = undated_plan(&rows, budget, counter, &cache);
                assert_eq!(actual, expected, "{size}, {budget}");
                assert_eq!(actual_visible, expected_visible, "{size}, {budget}");
                assert_eq!(
                    actual_visible
                        .iter()
                        .map(|&(s, _)| cache.piece_counts(s))
                        .collect::<Vec<_>>(),
                    expected_counts,
                    "{size}, {budget}"
                );
                let run = history_run(&stretches, &rows, budget, counter, &cache);
                let expected_end = prefix_len(
                    &stretches,
                    &expected_visible,
                    settings.threshold,
                    settings.title_weight,
                );
                assert_eq!(run, &stretches[..expected_end]);
            }
        }
    }
}

#[test]
fn undated_counts_recount_a_rewritten_summary_in_the_same_counter_family() {
    let counter = Counter::for_model(None);
    let cache = Default::default();
    let mut rows = [summary(1), summary(2)];
    let (first, _) = undated_plan(&rows, 100_000.0, counter, &cache);
    rows[0].p1 = Some(
        "The title, sequence, timestamps and dates all stay the same, but the full form is new."
            .into(),
    );
    let (second, second_visible) = undated_plan(&rows, 100_000.0, counter, &cache);
    let (expected, expected_visible, expected_counts) =
        undated_reference(&rows, 100_000.0, counter);
    assert_ne!(first.total, second.total);
    assert_eq!(second, expected);
    assert_eq!(second_visible, expected_visible);
    assert_eq!(cache.piece_counts(1), expected_counts[0]);
}

#[test]
fn measures_history_run_on_four_thousand_summaries() {
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    // Initialize the vocabulary outside the timing; cold here means no session counts.
    counter.count("Initialize the counter");
    let rows: Vec<_> = (1..=4_000).map(summary).collect();
    let stretches = stretches(40, 100);
    let counts = Default::default();
    let start = Instant::now();
    let cold = history_run(&stretches, &rows, 25_000.0, counter, &counts);
    let cold_time = start.elapsed();
    let start = Instant::now();
    let warm = history_run(&stretches, &rows, 25_000.0, counter, &counts);
    let warm_time = start.elapsed();
    assert!(!cold.is_empty());
    assert_eq!(cold, warm);
    eprintln!("history run (4,000 summaries): cold={cold_time:?}, warm={warm_time:?}");
}
