//! Render stretch texts only as part of a full history fold.

use serde::{Deserialize, Serialize};

use super::{history_run, HistoryStretch};
use crate::context_db::StoredCompartment;
use crate::count::Counter;
use crate::memory_profile::history_settings;
use crate::summary::head::fit_history_attempts;
use crate::summary::line::{self, PieceCounts};
use crate::summary::prompts::{fill, frame};
use crate::summary::render::{
    heading_days, history_body, render_history_counted, DecayRenderCompartment, HistoryCounts,
    StretchText, UndatedHistoryCounts,
};

mod forms;
use forms::{Priced, Printable};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintedStretch {
    pub stretch_index: i64,
    pub first_message: i64,
    pub last_message: i64,
    pub level: u8,
    pub tokens: u64,
}

/// Decide which stretches are due without dates, once per fold. The wrapper
/// can tighten the budget on retry, changing only the printed prefix and forms.
pub(crate) struct Run<'a> {
    pub(crate) due: &'a [HistoryStretch],
    budget: f64,
    printed_once: bool,
    /// Where the counts of the stretches' texts are kept between folds.
    kept: Option<(Counter, &'a UndatedHistoryCounts)>,
}

impl<'a> Run<'a> {
    pub(crate) fn new(
        stretches: &'a [HistoryStretch],
        summaries: &[StoredCompartment],
        local_budget: f64,
        counter: Counter,
        counts: &'a UndatedHistoryCounts,
        printed_once: bool,
    ) -> Self {
        let budget = line::effective_budget(local_budget);
        Self {
            due: history_run(stretches, summaries, budget, counter, counts),
            budget,
            printed_once: printed_once && stretches.iter().any(HistoryStretch::has_text),
            kept: Some((counter, counts)),
        }
    }

    pub(crate) fn without_stretches(local_budget: f64) -> Self {
        Self {
            due: &[],
            budget: line::effective_budget(local_budget),
            printed_once: false,
            kept: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_due_stretches_for_test(due: &'a [HistoryStretch], budget: f64) -> Self {
        Self {
            due,
            budget,
            printed_once: false,
            kept: None,
        }
    }

    pub(crate) fn checked(mut self, summaries: &[StoredCompartment]) -> Self {
        let matching = self
            .due
            .iter()
            .take_while(|row| row.matches_input(summaries))
            .count();
        if matching < self.due.len() {
            self.due = &self.due[..matching];
            self.printed_once &= self.due.iter().any(HistoryStretch::has_text);
        }
        self
    }

    fn ready(&self) -> &[HistoryStretch] {
        let written = self.due.iter().take_while(|row| row.has_text()).count();
        if self.printed_once || written == self.due.len() {
            &self.due[..written]
        } else {
            &[]
        }
    }
}

pub(crate) struct FoldedHistory {
    pub(crate) block: String,
    /// Indices into the full input, including summaries with no content.
    pub(crate) summary_items: Vec<(usize, u8, u64)>,
    pub(crate) printed_stretches: Vec<PrintedStretch>,
    pub(crate) printed_once: bool,
    /// The joined stretch text's count, for the offline history replay.
    #[allow(dead_code)]
    pub(crate) printed_tokens: usize,
    /// The offline history replay flags a fold with no budget for the rest.
    #[allow(dead_code)]
    pub(crate) no_rest_budget: bool,
}

/// Render with the same effective local budget used to compute `run`.
pub(crate) fn render_fold(
    rows: &[StoredCompartment],
    counter: Counter,
    counts: &HistoryCounts,
    run: Run<'_>,
) -> FoldedHistory {
    let mut known = counts.known(counter, rows);
    let history = render_attempts(rows, &mut known, run, history_settings().share, |text| {
        counter.count(text) as usize
    });
    counts.keep(counter, rows, known);
    history
}

fn render_attempts(
    rows: &[StoredCompartment],
    known: &mut [PieceCounts],
    run: Run<'_>,
    share: f64,
    estimate: impl Fn(&str) -> usize,
) -> FoldedHistory {
    let summaries: Vec<_> = rows.iter().map(DecayRenderCompartment::from).collect();
    let ready: Vec<_> = run
        .ready()
        .iter()
        .map(|stretch| {
            Priced::new(printable(stretch, rows), |level, text| match run.kept {
                Some((counter, counts)) => {
                    let which = StretchText::Printed(level);
                    counts.stretch(counter, stretch.stretch_index, which, text) as usize
                }
                None => estimate(text),
            })
        })
        .collect();
    let joint = if ready.len() > 1 { estimate("\n\n") } else { 0 };
    let (block, (printed, summary_items, no_rest_budget)) = fit_history_attempts(
        run.budget,
        |budget| {
            let mut printed = forms::render(&ready, budget * share, joint, &estimate);
            let offset = printed.last_sequence.map_or(0, |through| {
                rows.partition_point(|row| row.sequence <= through)
            });
            let rest_budget = budget - printed.tokens as f64;
            let mut items = Vec::new();
            let no_rest_budget = rest_budget <= 0.0;
            if !no_rest_budget {
                let rest = render_history_counted(
                    &summaries[offset..],
                    rest_budget,
                    &estimate,
                    &mut known[offset..],
                    line::Options::default(),
                );
                items = rest.items;
                items.iter_mut().for_each(|(i, _, _)| *i += offset);
                forms::append_piece(&mut printed.text, &rest.text);
            }
            (
                std::mem::take(&mut printed.text),
                (printed, items, no_rest_budget),
            )
        },
        &estimate,
    );
    // The block's first heading starts at the oldest message it shows.
    let first_shown = printed
        .items
        .iter()
        .map(|stretch| stretch.first_message)
        .chain(summary_items.iter().map(|&(i, _, _)| rows[i].start_message))
        .min();
    let block = open_with_older_line(block, first_shown);
    FoldedHistory {
        block,
        summary_items,
        printed_once: run.printed_once || !printed.items.is_empty(),
        printed_stretches: printed.items,
        printed_tokens: printed.tokens,
        no_rest_budget,
    }
}

fn printable<'a>(stretch: &'a HistoryStretch, rows: &[StoredCompartment]) -> Printable<'a> {
    let find = |sequence| {
        rows.binary_search_by_key(&sequence, |row| row.sequence)
            .ok()
            .map(|i| &rows[i])
    };
    let start = find(stretch.first_sequence).and_then(|row| row.start_date.as_deref());
    let end = find(stretch.last_sequence).and_then(|row| row.end_date.as_deref());
    let heading = format!("{}{}", undated_heading(stretch), heading_days(start, end));
    Printable {
        stretch,
        pieces: stretch.forms.each_ref().map(|form| {
            form.as_deref()
                .map(|body| format!("{heading}\n{}", history_body(body)))
        }),
    }
}

/// The MC frame that opens a history block starting after the session's
/// first message.
const OLDER_FRAME: &str = "main-agent/session-history.older";

/// Open `block` with a line naming the messages older than its first shown
/// message, `first_shown`, so a reader does not take a block that starts
/// later for the whole session and stop looking further back. Message
/// numbers count from 1 in every session (a moved session is renumbered into
/// the runner's numbering), so the line names 1 as the first.
///
/// The line is added after the budget fit has chosen what the block shows:
/// counting it there could push one more old stretch out, hiding more of what
/// the line points to. A block starting at message 1, or an empty one, is
/// returned unchanged.
fn open_with_older_line(block: String, first_shown: Option<i64>) -> String {
    let Some(first) = first_shown.filter(|&first| first > 1) else {
        return block;
    };
    let Some(body) = block.strip_prefix("<session-history>\n") else {
        return block;
    };
    let line = fill(frame(OLDER_FRAME), &[("last", &(first - 1).to_string())]);
    format!("<session-history>\n{line}\n{body}")
}

pub(super) fn undated_heading(stretch: &HistoryStretch) -> String {
    format!("## {}-{}", stretch.first_message, stretch.last_message)
}
