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
        categories: crate::memory_categories::Categories::bundled(),
        guide_at: None,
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
    let first = history_run(&stretches, &dated, 800.0, counter, session.undated_counts());
    assert!(!first.is_empty());
    assert_eq!(session.counts().known(counter, &dated), before_counts);
    let warm = history_run(&stretches, &rows, 800.0, counter, session.undated_counts());
    let cold = history_run(&stretches, &rows, 800.0, counter, &Default::default());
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
        categories: crate::memory_categories::Categories::bundled(),
        guide_at: None,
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
                let price =
                    counter.count("## 0-0") + counter.count(" · 2026-01-01→2026-12-31") + 40;
                let joint = counter.count("\n\n");
                let affordable = ((budget * settings.share) as u64 + joint) / (price + joint);
                assert_eq!(run, &stretches[..expected_end.min(affordable as usize)]);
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
fn undated_counts_clear_cached_pieces_on_a_counter_family_change() {
    let estimated = Counter::for_model(None);
    let exact = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    assert_ne!(estimated.family(), exact.family());
    let cache = crate::summary::render::UndatedHistoryCounts::default();
    let rows = [summary(1)];
    let mut first = cache.known(estimated, &rows);
    first[0].piece(2, |_| 500);
    cache.keep(estimated, first);
    let mut second = cache.known(exact, &rows);
    assert_eq!(second[0].piece(2, |_| 600), 600);
}

#[test]
fn undated_counts_refuse_a_commit_after_another_counter_switches_family() {
    let estimated = Counter::for_model(None);
    let exact = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    assert_ne!(estimated.family(), exact.family());
    let cache = crate::summary::render::UndatedHistoryCounts::default();
    let rows = [summary(1)];
    let mut first = cache.known(estimated, &rows);
    first[0].piece(2, |_| 500);
    let mut second = cache.known(exact, &rows);
    second[0].piece(2, |_| 600);
    cache.keep(exact, second);
    cache.keep(estimated, first);
    assert_eq!(cache.piece_counts(1).forms[1].unwrap().tokens, 600);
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
    for budget in [98_100.0, 67_000.0, 20_000.0] {
        let due = history_run(&stretches, &rows, budget, counter, &counts);
        eprintln!("run length at {budget}: {}", due.len());
    }
}

#[test]
fn the_writer_run_prices_unwritten_stretches_before_first_fill() {
    let rows: Vec<_> = (1..=400).map(summary).collect();
    let mut cuts = stretches(20, 10);
    for (cut, covered) in cuts.iter_mut().zip(rows.as_chunks::<10>().0) {
        cut.first_message = covered[0].start_message;
        cut.last_message = covered[9].end_message;
    }
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    let counts = Default::default();
    let allowance = counter.count(" · 2026-01-01→2026-12-31");
    let first = counter.count("## 8-87") + allowance + 40;
    assert!(history_run(&cuts, &rows, (first * 10 - 1) as f64, counter, &counts).is_empty());
    let due = history_run(&cuts, &rows, (first * 10 + 1) as f64, counter, &counts);
    assert_eq!(due.len(), 1, "a second unwritten piece exceeds the share");
    assert_eq!(
        due.iter()
            .find(|cut| !cut.has_text())
            .unwrap()
            .stretch_index,
        1
    );

    cuts[0].forms = [
        None,
        None,
        Some("Readable detail".into()),
        Some("Cue".into()),
    ];
    let other_body = ["The", "Verified", "Yes", "Kept the decisions."]
        .into_iter()
        .find(|body| (counter.count("Cue") + counter.count(body)) % 2 == 1)
        .expect("two different body costs with a fractional mean");
    cuts[19].forms = [
        None,
        None,
        Some("Other written detail".into()),
        Some(other_body.into()),
    ];
    let first = counter.count("## 8-87\nCue") + allowance;
    let body_sum = counter.count("Cue") + counter.count(other_body);
    let second = counter.count("## 88-167") + allowance + body_sum.div_ceil(2);
    let joint = counter.count("\n\n");
    let budget = (10 * (first + second + joint) - 1) as f64;
    let run = super::print::Run::new(&cuts, &rows, budget, counter, &counts, false);
    assert_eq!(run.due.len(), 1);
    let folded = super::print::render_fold(&rows, counter, &Default::default(), run);
    assert_eq!(
        folded.printed_stretches.len(),
        1,
        "first fill ignores unwritten cuts outside the share"
    );
    let due = history_run(&cuts, &rows, budget + 2.0, counter, &counts);
    assert_eq!(
        due.len(),
        2,
        "the written one-line body replaces the default price"
    );
    assert_eq!(
        due.iter()
            .find(|cut| !cut.has_text())
            .unwrap()
            .stretch_index,
        2
    );
}

#[test]
fn the_dated_render_and_writer_run_agree_within_one_stretch() {
    let mut rows: Vec<_> = (1..=4_000).map(summary).collect();
    let undated = rows.clone();
    let mut cuts = stretches(40, 100);
    for (cut, covered) in cuts.iter_mut().zip(rows.as_chunks_mut::<100>().0) {
        cut.first_message = covered[0].start_message;
        cut.last_message = covered[99].end_message;
        covered[0].start_date = Some("2026-01-01".into());
        covered[99].end_date = Some("2026-12-31".into());
        cut.forms = [
            None,
            None,
            Some("The changes were verified and decisions retained.".repeat(8)),
            Some("Retained the stable decisions and verified the changes. ".repeat(5)),
        ];
    }
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    let counts = Default::default();
    for budget in [98_100.0, 67_000.0, 20_000.0] {
        let writer = history_run(&cuts, &undated, budget, counter, &counts);
        let run = super::print::Run::new(&cuts, &rows, budget, counter, &counts, false);
        assert_eq!(writer, run.due);
        let folded = super::print::render_fold(&rows, counter, &Default::default(), run);
        assert!(
            writer.len().abs_diff(folded.printed_stretches.len()) <= 1,
            "budget {budget}: writer {}, rendered {}",
            writer.len(),
            folded.printed_stretches.len()
        );
        assert!(
            folded.printed_tokens as f64
                <= budget * crate::memory_profile::history_settings().share
        );
    }
}

#[test]
#[ignore = "manual release measurement"]
fn measures_first_cut_and_fingerprint_check_in_release() {
    use super::{cut_history_stretches, fingerprint, writer_input};
    use crate::context_db::ContextDb;
    use rusqlite::params;

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut rows: Vec<_> = (1..=4_000).map(summary).collect();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for row in &rows {
            tx.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at) VALUES('measure','mock',?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![row.sequence, row.start_message, row.end_message, row.title, row.content.as_ref(), row.p1.as_deref(), row.p2.as_deref(), row.p3.as_deref(), row.p4.as_deref(), row.importance, row.created_at]).unwrap();
        }
        tx.commit().unwrap();
    });
    let start = Instant::now();
    cut_history_stretches(&db, "mock", "measure", 1).unwrap();
    let first_cut = start.elapsed();
    let cut_count = crate::summary::stretch::history_stretches(&db, "mock", "measure")
        .unwrap()
        .len();
    assert!(cut_count > 0);
    eprintln!("first cut (4,000 summaries): {first_cut:?}, {cut_count} closed stretches");

    for row in &mut rows[..3_000] {
        row.p2 = Some(row.p2.as_deref().unwrap().repeat(45));
    }
    let mut cuts = stretches(30, 100);
    let input_cost = mc_tokenizer::estimate_tokens;
    let mut sizes = Vec::new();
    for (cut, covered) in cuts.iter_mut().zip(rows.as_chunks::<100>().0) {
        let input = writer_input(covered);
        sizes.push(input_cost(&input));
        cut.input_fingerprint = fingerprint(&input);
    }
    for _ in 0..5 {
        let start = Instant::now();
        assert!(cuts.iter().all(|cut| cut.matches_input(&rows)));
        eprintln!(
            "30 fingerprint checks ({}..={} input tokens each): {:?}",
            sizes.iter().min().unwrap(),
            sizes.iter().max().unwrap(),
            start.elapsed()
        );
    }
}

/// A fold prices every form of every due stretch. The next fold of the same
/// history counts none of those texts again and prints the same block; a
/// stretch written again is counted afresh.
#[test]
fn a_second_fold_counts_no_stretch_text_again() {
    use crate::count::BYTES_COUNTED;
    use crate::summary::render::{HistoryCounts, UndatedHistoryCounts};
    let rows: Vec<_> = (1..=4_000).map(summary).collect();
    let mut unwritten = stretches(40, 100);
    for (cut, covered) in unwritten.iter_mut().zip(rows.as_chunks::<100>().0) {
        cut.first_message = covered[0].start_message;
        cut.last_message = covered[99].end_message;
    }
    let mut cuts = unwritten.clone();
    for cut in &mut cuts {
        let index = cut.stretch_index;
        cut.forms = [120, 50, 16, 5].map(|times| {
            let body = "It kept the decision. ".repeat(times);
            Some(format!("Stretch {index}. {body}"))
        });
    }
    let counter = Counter::for_model(Some("anthropic/claude-opus-5-5"));
    let kept = HistoryCounts::default();
    let fold = |cuts: &[HistoryStretch], counts: &UndatedHistoryCounts| {
        BYTES_COUNTED.set(0);
        let run = super::print::Run::new(cuts, &rows, 25_000.0, counter, counts, false);
        let due = run.due.len();
        let folded = super::print::render_fold(&rows, counter, &kept, run);
        let shown = (folded.block, folded.printed_stretches);
        (BYTES_COUNTED.get(), due, shown)
    };
    let counts = UndatedHistoryCounts::default();
    fold(&cuts, &counts);
    let (second, due, shown) = fold(&cuts, &counts);
    assert!(due > 0 && !shown.1.is_empty(), "{due} due");
    // The same fold with every count known but those of the stretch texts,
    // which is what every fold used to start from.
    let without_texts = UndatedHistoryCounts::default();
    fold(&unwritten, &without_texts);
    let (first, _, expected) = fold(&cuts, &without_texts);
    assert_eq!(shown, expected);
    let texts: usize = cuts[..due]
        .iter()
        .flat_map(|cut| cut.forms.iter().flatten())
        .map(String::len)
        .sum();
    println!("a fold counts {first} bytes, the next one {second}, {texts} of texts");
    assert!(first >= second + texts as u64, "{first} and {second}");

    cuts[0].forms[0] = Some("Stretch 1, written again and shorter.".into());
    let (_, _, rewritten) = fold(&cuts, &counts);
    let (_, _, expected) = fold(&cuts, &UndatedHistoryCounts::default());
    assert_eq!(rewritten, expected);
}
