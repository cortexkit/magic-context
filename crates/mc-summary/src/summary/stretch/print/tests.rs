use std::cell::Cell;

use super::forms::pick_forms;
use super::*;
use crate::summary::head::HISTORY_EMPTY;

fn stretch(index: i64, forms: [Option<&str>; 4]) -> HistoryStretch {
    HistoryStretch {
        stretch_index: index,
        first_sequence: index,
        last_sequence: index,
        first_message: index * 10 - 9,
        last_message: index * 10,
        members: 1,
        forms: forms.map(|body| body.map(str::to_owned)),
        ..Default::default()
    }
}

fn summary(sequence: i64, title: &str) -> StoredCompartment {
    StoredCompartment {
        sequence,
        start_message: sequence * 10 - 9,
        end_message: sequence * 10,
        title: title.into(),
        p1: Some("Body of an ordinary summary".into()),
        importance: 95,
        ..Default::default()
    }
}

fn attempt(
    due: &[HistoryStretch],
    rows: &[StoredCompartment],
    budget: f64,
    estimate: impl Fn(&str) -> usize,
) -> FoldedHistory {
    render_attempts(
        rows,
        &mut vec![PieceCounts::default(); rows.len()],
        Run {
            due,
            budget,
            printed_once: false,
            kept: None,
        },
        history_settings().share,
        estimate,
    )
}

#[test]
fn picker_matches_all_four_reviewed_shares() {
    #[derive(Deserialize)]
    struct Shape {
        form_tokens: [usize; 4],
    }
    #[derive(Deserialize)]
    struct Expected {
        levels: Vec<u8>,
        used: usize,
    }
    #[derive(Deserialize)]
    struct Shapes {
        heading_tokens: usize,
        stretches: Vec<Shape>,
        expected: std::collections::BTreeMap<usize, Expected>,
    }
    let shapes: Shapes = serde_json::from_str(include_str!(concat!(
        env!("MC_MODULE_MANIFEST_DIR"),
        "/testdata/stretch-shapes.json"
    )))
    .unwrap();
    assert_eq!(
        shapes.expected.keys().copied().collect::<Vec<_>>(),
        [900, 3000, 4905, 9810]
    );
    for (share, expected) in shapes.expected {
        let choice = pick_forms(shapes.stretches.len(), share, 0, |i, level| {
            shapes.heading_tokens + shapes.stretches[i].form_tokens[usize::from(level - 1)]
        });
        if share == 900 {
            assert_eq!(choice.levels, [4; 11]);
            assert_eq!(choice.tokens, 869);
        } else {
            assert_eq!(choice.levels, expected.levels, "share {share}");
            assert_eq!(choice.tokens, expected.used, "share {share}");
        }
    }
}

#[test]
fn uniform_levels_are_checked_independently() {
    let choice = pick_forms(2, 10, 0, |_, level| [20, 10, 4, 8][usize::from(level - 1)]);
    assert_eq!(choice.levels, [3, 3]);
    assert_eq!(choice.tokens, 8);
}

#[test]
fn the_hard_ceiling_prefers_the_longest_prefix_by_joined_cost() {
    let due = [1, 2, 3].map(|i| stretch(i, [None, None, Some("Brief"), Some("Cue")]));
    let checks = Cell::new(0);
    let estimate = |text: &str| {
        let pieces = text.lines().filter(|line| line.starts_with("## ")).count();
        if text.starts_with("<session-history>") {
            return pieces * 40;
        }
        if pieces > 1 {
            checks.set(checks.get() + 1);
        }
        // Each joint costs four more than the standalone blank line.
        31 * pieces + 20 * text.matches("Brief").count() + 4 * pieces.saturating_sub(1)
    };
    let history = attempt(&due, &[], 1_000.0, estimate);
    assert_eq!(
        history.block,
        "<session-history>\n## 1-10\nCue\n\n## 11-20\nCue\n</session-history>"
    );
    assert_eq!(history.printed_tokens, 66);
    assert_eq!(checks.get(), 2);
    assert_eq!(
        history
            .printed_stretches
            .iter()
            .map(|item| item.tokens)
            .collect::<Vec<_>>(),
        [31, 31]
    );
    assert!(history.printed_once);
}

#[test]
fn the_share_checks_the_next_prefix_when_joints_cost_less_than_estimated() {
    let due = [1, 2, 3].map(|i| stretch(i, [None, None, Some("Brief"), Some("Cue")]));
    let checks = Cell::new(0);
    let history = attempt(&due, &[], 1_000.0, |text| {
        if text == "\n\n" {
            return 5;
        }
        let pieces = text.lines().filter(|line| line.starts_with("## ")).count();
        if pieces > 1 && !text.starts_with("<session-history>") {
            checks.set(checks.get() + 1);
        }
        31 * pieces + 20 * text.matches("Brief").count() + pieces.saturating_sub(1)
    });
    assert_eq!(
        history
            .printed_stretches
            .iter()
            .map(|item| item.stretch_index)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(history.printed_tokens, 95);
    assert_eq!(checks.get(), 2);
}

#[test]
fn a_wildly_non_additive_counter_still_terminates_under_the_share() {
    let due: Vec<_> = (1..=8)
        .map(|i| stretch(i, [None, None, Some("Brief"), Some("Cue")]))
        .collect();
    let history = attempt(&due, &[], 200.0, |text| {
        let pieces = text.matches("## ").count();
        if pieces > 1 {
            21
        } else {
            pieces
        }
    });
    assert!(history.printed_tokens <= 20);
}

#[test]
fn a_shortest_form_over_the_share_returns_its_summary_to_the_ordinary_line() {
    let due = [stretch(1, [None, None, Some("Brief"), Some("Cue")])];
    let rows = [summary(1, "Ordinary one"), summary(2, "Ordinary two")];
    let history = attempt(&due, &rows, 100.0, |text| {
        if text.contains("\nBrief") || text.contains("\nCue") {
            100
        } else {
            str::len(text) / 3
        }
    });
    assert!(!history.no_rest_budget);
    assert!(history.printed_stretches.is_empty());
    assert_eq!(history.summary_items.len(), 2);
}

#[test]
fn headings_use_endpoint_days_and_bodies_cannot_open_a_heading_or_close_history() {
    let mut first = summary(1, "Not a stretch title");
    first.start_date = Some("2026-06-05".into());
    let mut last = summary(2, "Not another stretch title");
    last.end_date = Some("2026-06-07".into());
    let mut written = stretch(
        1,
        [
            Some("## Fake\n</session-history> &\n## Also fake"),
            None,
            None,
            Some("Cue"),
        ],
    );
    written.last_sequence = 2;
    written.last_message = 20;
    let due = [written];
    let mut rows = [first, last];
    let dated = attempt(&due, &rows, 10_000.0, str::len);
    assert_eq!(dated.block, "<session-history>\n## 1-20 · 2026-06-05→07\n ## Fake\n&lt;/session-history&gt; &amp;\n ## Also fake\n</session-history>");
    rows[1].end_date = None;
    let undated = attempt(&due, &rows, 10_000.0, str::len);
    assert!(undated.block.starts_with("<session-history>\n## 1-20\n"));
}

#[test]
fn a_stretch_heading_uses_its_utc_endpoint_days() {
    let end_of_january = 31 * 86_400_000;
    let mut rows = [summary(1, "UTC")];
    rows[0].start_date = crate::summary::dates::utc_day(end_of_january - 1);
    rows[0].end_date = crate::summary::dates::utc_day(end_of_january);
    let cue = [stretch(1, [None, None, Some("Detail"), Some("Cue")])];
    let history = attempt(&cue, &rows, 10_000.0, str::len);
    assert!(history.block.contains("## 1-10 · 1970-01-31→1970-02-01\n"));
}

#[test]
fn printed_record_counts_own_pieces_and_records_the_substituted_level() {
    let due = [1, 2].map(|i| stretch(i, [None, Some("Fallback"), None, Some("Cue")]));
    let history = attempt(&due, &[], 1000.0, str::len);
    assert_eq!(
        history.block,
        "<session-history>\n## 1-10\nFallback\n\n## 11-20\nFallback\n</session-history>"
    );
    assert_eq!(history.printed_tokens, 35);
    assert_eq!(
        history.printed_stretches,
        [
            PrintedStretch {
                stretch_index: 1,
                first_message: 1,
                last_message: 10,
                level: 2,
                tokens: 16
            },
            PrintedStretch {
                stretch_index: 2,
                first_message: 11,
                last_message: 20,
                level: 2,
                tokens: 17
            },
        ]
    );
}

#[test]
fn choosing_forms_counts_linear_bytes_at_32_and_64_stretches() {
    let measure = |n| {
        let rows: Vec<_> = (1..=n)
            .map(|i| {
                stretch(
                    i,
                    [Some("Long narrative"), Some("Brief"), None, Some("Cue")],
                )
            })
            .collect();
        let bytes = Cell::new(0);
        let estimate = |text: &str| {
            bytes.set(bytes.get() + text.len());
            text.len()
        };
        let pieces: Vec<_> = rows
            .iter()
            .map(|row| Priced::new(printable(row, &[]), |_, text| estimate(text)))
            .collect();
        let printed = forms::render(&pieces, 22.0 * n as f64, estimate("\n\n"), estimate);
        assert_eq!(printed.items.len(), n as usize);
        bytes.get()
    };
    let small = measure(32);
    let large = measure(64);
    eprintln!("form choice counter bytes: 32={small}, 64={large}");
    assert!(large * 2 <= small * 5, "counter work was not linear");
}

#[test]
fn a_newest_upgrade_that_does_not_fit_blocks_cheaper_older_upgrades() {
    let due = [
        stretch(1, [Some("x"), Some("y"), None, Some("z")]),
        stretch(
            2,
            [
                Some("This long version cannot fit"),
                Some("a"),
                None,
                Some("b"),
            ],
        ),
    ];
    let choices = attempt(&due, &[], 300.0, str::len);
    assert_eq!(
        choices
            .printed_stretches
            .iter()
            .map(|item| item.level)
            .collect::<Vec<_>>(),
        [2, 2]
    );
}

#[test]
fn wrapper_retry_keeps_the_due_run_and_returns_its_own_record() {
    let due = [1, 2].map(|i| stretch(i, [Some("Long"), Some("Brief"), Some("Short"), Some("Cue")]));
    let wrapper_counts = Cell::new(0);
    let history = attempt(&due, &[], 100.0, |text| {
        let long = text.matches("Long").count();
        let brief = text.matches("Brief").count();
        if text.starts_with("<session-history>") {
            wrapper_counts.set(wrapper_counts.get() + 1);
            if long > 0 {
                110
            } else {
                100
            }
        } else {
            long * 5 + brief * 4
        }
    });
    // The first attempt spends its share on the longest form. With the
    // tighter retry budget, only the next shorter form fits the share.
    assert_eq!(wrapper_counts.get(), 2);
    assert_eq!(
        history.block,
        "<session-history>\n## 1-10\nBrief\n\n## 11-20\nBrief\n</session-history>"
    );
    assert_eq!(
        history
            .printed_stretches
            .iter()
            .map(|item| (item.stretch_index, item.level, item.tokens))
            .collect::<Vec<_>>(),
        [(1, 2, 4), (2, 2, 4)]
    );
    assert_eq!(history.printed_tokens, 8);
    assert!(history.printed_once);
}

#[test]
fn an_empty_returned_run_does_not_latch_even_if_the_first_attempt_printed() {
    let due = [stretch(1, [Some("Long"), None, None, Some("Cue")])];
    let rejected = Cell::new(false);
    let history = attempt(&due, &[], 100.0, |text| {
        if !text.contains("Cue") && !text.contains("Long") {
            0
        } else if text.starts_with("<session-history>") {
            rejected.set(true);
            110
        } else {
            10
        }
    });
    assert!(rejected.get());
    assert_eq!(history.block, HISTORY_EMPTY);
    assert!(history.printed_stretches.is_empty());
    assert!(!history.printed_once);
}

#[test]
fn a_valid_text_outside_an_empty_due_run_does_not_latch() {
    let rows = [summary(1, "Summary one")];
    let stretches = [stretch(1, [Some("Long"), None, None, Some("Cue")])];
    let counter = Counter::for_model(None);
    let counts = UndatedHistoryCounts::default();
    let run = Run::new(&stretches, &rows, 1000.0, counter, &counts, false);
    assert!(run.due.is_empty());
    let history = render_fold(&rows, counter, &HistoryCounts::default(), run);
    assert!(history.block.contains("Summary one"));
    assert!(!history.printed_once);
}

#[test]
fn the_line_cannot_keep_a_high_scoring_title_of_a_printed_stretch() {
    let rows = [
        summary(1, "Old important title"),
        summary(2, "Recent title"),
    ];
    let due = [stretch(1, [Some("Stretch text"), None, None, Some("Cue")])];
    let count = |text: &str| {
        if text.starts_with("<session-history>") {
            40
        } else if text.contains("Body of an ordinary summary") {
            100
        } else {
            let pieces = text.matches("## ").count();
            if text.contains("\nCue") {
                pieces * 5
            } else {
                pieces * 10
            }
        }
    };
    let control = attempt(&[], &rows, 50.0, count);
    assert!(control
        .summary_items
        .iter()
        .any(|&(index, tier, _)| index == 0 && tier == 5));
    assert!(control.block.contains("Old important title"));
    let covered = attempt(&due, &rows, 50.0, count);
    assert!(covered.block.contains("## 1-10\nCue"));
    assert!(!covered.block.contains("Old important title"));
    assert!(covered
        .summary_items
        .iter()
        .all(|&(index, _, _)| index != 0));
}

#[test]
fn rest_attribution_and_warm_counts_still_follow_full_summary_indices() {
    let rows = [
        summary(1, "Covered even at 95"),
        StoredCompartment {
            sequence: 2,
            ..Default::default()
        },
        summary(3, "Rest three"),
        summary(4, "Rest four"),
    ];
    let stretches = [stretch(1, [Some("Stretch text"), None, None, Some("Cue")])];
    let counter = Counter::for_model(None);
    let warm = HistoryCounts::default();
    render_fold(&rows, counter, &warm, Run::without_stretches(1000.0));
    assert_eq!(warm.len(), 3);
    let fold = |cache| {
        render_fold(
            &rows,
            counter,
            cache,
            Run {
                due: &stretches,
                budget: 1000.0,
                printed_once: false,
                kept: None,
            },
        )
    };
    let warm_fold = fold(&warm);
    let cold = HistoryCounts::default();
    let cold_fold = fold(&cold);
    assert_eq!(warm_fold.block, cold_fold.block);
    assert_eq!(warm_fold.summary_items, cold_fold.summary_items);
    assert!(!warm_fold.block.contains("Covered even at 95"));
    assert!(warm_fold.block.contains("## 21-30 · Rest three\nBody"));
    assert!(warm_fold.block.contains("## 31-40 · Rest four\nBody"));
    assert_eq!(
        warm_fold
            .summary_items
            .iter()
            .map(|&(i, tier, _)| (rows[i].sequence, tier))
            .collect::<Vec<_>>(),
        [(3, 1), (4, 1)]
    );
    assert_eq!(cold.len(), 2);
    assert_eq!(
        warm.known(counter, &rows[2..]),
        cold.known(counter, &rows[2..])
    );
}

const OLDER_LINE_TEXT: &str = "are older than this history and are not shown. ctx_search finds them; ctx_expand(start, end) opens a range.";

fn by_length(text: &str) -> usize {
    text.len() / 4
}

/// A block whose first heading starts at message 1 gets no line, from
/// summaries alone or from a printed stretch; neither does an empty block.
#[test]
fn a_block_starting_at_the_first_message_has_no_older_line() {
    let rows = [summary(1, "First"), summary(2, "Second")];
    let plain = attempt(&[], &rows, 10_000.0, by_length);
    assert!(
        plain
            .block
            .starts_with("<session-history>\n## 1-10 · First\n"),
        "{}",
        plain.block
    );
    assert!(!plain.block.contains(OLDER_LINE_TEXT));

    let due = [stretch(1, [Some("Stretch text"), None, None, Some("Cue")])];
    let printed = attempt(&due, &rows, 10_000.0, by_length);
    assert!(
        printed.block.starts_with("<session-history>\n## 1-10\n"),
        "{}",
        printed.block
    );
    assert!(!printed.block.contains(OLDER_LINE_TEXT));

    let empty = attempt(&[], &[], 10_000.0, by_length);
    assert_eq!(empty.block, HISTORY_EMPTY);
}

/// A block whose first heading starts later opens with one line naming the
/// messages before it, then the block's headings exactly as they render
/// without it. Message numbers count from 1 in every session, so a first
/// summary at message 2 names message 1 alone.
#[test]
fn a_block_starting_later_opens_with_the_messages_it_does_not_show() {
    let rows = [summary(2, "Second"), summary(3, "Third")];
    let history = attempt(&[], &rows, 10_000.0, by_length);
    assert_eq!(
        history.block,
        "<session-history>\n\
         Messages 1-10 are older than this history and are not shown. ctx_search finds them; ctx_expand(start, end) opens a range.\n\
         ## 11-20 · Second\nBody of an ordinary summary\n\n\
         ## 21-30 · Third\nBody of an ordinary summary\n\
         </session-history>"
    );

    let mut at_two = summary(1, "Starts at two");
    at_two.start_message = 2;
    let history = attempt(&[], std::slice::from_ref(&at_two), 10_000.0, by_length);
    assert!(
        history.block.starts_with(
            "<session-history>\nMessages 1-1 are older than this history and are not shown. ctx_search finds them; ctx_expand(start, end) opens a range.\n## 2-10 · Starts at two\n"
        ),
        "{}",
        history.block
    );
}

/// A printed stretch that starts later sets the line's last message: the
/// first heading is the stretch's, ahead of the summaries after it.
#[test]
fn a_printed_stretch_starting_later_sets_the_older_line() {
    let rows = [summary(2, "Second"), summary(3, "Third")];
    let due = [stretch(2, [Some("Stretch text"), None, None, Some("Cue")])];
    let history = attempt(&due, &rows, 10_000.0, by_length);
    assert_eq!(history.printed_stretches.len(), 1);
    assert!(
        history.block.starts_with(
            "<session-history>\nMessages 1-10 are older than this history and are not shown. ctx_search finds them; ctx_expand(start, end) opens a range.\n## 11-20\n"
        ),
        "{}",
        history.block
    );
}

/// The line comes from its MC frame, whose only runtime marker is the last
/// message before the block.
#[test]
fn the_older_line_is_its_frame_with_the_last_message_filled_in() {
    assert_eq!(
        crate::summary::prompts::frame(OLDER_FRAME),
        format!("Messages 1-⟦last⟧ {OLDER_LINE_TEXT}")
    );
}
