use crate::context_db::StoredCompartment;
use crate::count::Counter;
use crate::memory_profile::history_settings;
use crate::summary::line::{self, Costs, Heading, Options, Plan};
use crate::summary::render::{
    history_body, line_joint, line_summary, StretchText, UndatedHistoryCounts, UndatedSummary,
    Visibility,
};

use super::print::undated_heading;
use super::HistoryStretch;

/// The gapless prefix due for stretch texts. Both inputs are in sequence order;
/// the summaries include the uncut tail, which also affects what the line shows.
pub(crate) fn history_run<'a>(
    stretches: &'a [HistoryStretch],
    summaries: &[StoredCompartment],
    budget: f64,
    counter: Counter,
    cache: &UndatedHistoryCounts,
) -> &'a [HistoryStretch] {
    if stretches.is_empty() {
        return stretches;
    }
    let settings = history_settings();
    let (_, visible) = undated_plan(summaries, budget, counter, cache);
    let visible_prefix = &stretches[..prefix_len(
        stretches,
        &visible,
        settings.threshold,
        settings.title_weight,
    )];
    &visible_prefix[..within_share(
        visible_prefix,
        stretches,
        budget * settings.share,
        counter,
        cache,
    )]
}

fn within_share(
    due: &[HistoryStretch],
    session: &[HistoryStretch],
    share: f64,
    counter: Counter,
    cache: &UndatedHistoryCounts,
) -> usize {
    if due.is_empty() {
        return 0;
    }
    let written_body = |row: &HistoryStretch| {
        row.has_text()
            .then(|| history_body(row.forms[3].as_deref().expect("P4 when written")))
    };
    let (body_tokens, written) = session
        .iter()
        .filter_map(|row| Some((row, written_body(row)?)))
        .fold((0_u64, 0_u64), |(tokens, count), (row, body)| {
            let body = cache.stretch(counter, row.stretch_index, StretchText::Body, &body);
            (tokens + body, count + 1)
        });
    let mean_body = if written == 0 {
        40
    } else {
        body_tokens.div_ceil(written)
    };
    // The writer has no transcript dates. Both paths reserve the same space
    // for days; the fold later checks the joined text with its actual headings.
    let allowance = cache.day_allowance(counter);
    let joint = counter.count("\n\n");
    let mut used = 0;
    due.iter()
        .enumerate()
        .take_while(|(i, row)| {
            let heading = undated_heading(row);
            let piece = written_body(row).map_or_else(
                || counter.count(&heading) + mean_body,
                |body| {
                    let text = format!("{heading}\n{body}");
                    cache.stretch(counter, row.stretch_index, StretchText::Undated, &text)
                },
            );
            used += piece + allowance + if *i == 0 { 0 } else { joint };
            used as f64 <= share
        })
        .count()
}

/// Visibility in the line's first plan, without days, grouping or the
/// renderer's retries for the size of the joined history block.
pub(super) fn undated_plan(
    summaries: &[StoredCompartment],
    budget: f64,
    counter: Counter,
    cache: &UndatedHistoryCounts,
) -> (Plan, Vec<(i64, Visibility)>) {
    let mut rows = cache.known(counter, summaries);
    let scores: Vec<_> = rows
        .iter()
        .map(|row| line_summary(Some(row.row.importance), None))
        .collect();
    let joint = line_joint(
        rows.len(),
        |i| rows[i].heading(),
        |text| counter.count(text),
    );
    let plan = line::plan(
        &scores,
        budget,
        &mut UndatedCosts {
            rows: &mut rows,
            counter,
            joint,
        },
        Options::default(),
    );
    let visible = rows
        .iter()
        .zip(&plan.forms)
        .map(|(row, &form)| (row.row.sequence, row.visibility(form)))
        .collect();
    cache.keep(counter, rows);
    (plan, visible)
}

struct UndatedCosts<'a, 'b> {
    rows: &'a mut [UndatedSummary<'b>],
    counter: Counter,
    joint: f64,
}

impl Costs for UndatedCosts<'_, '_> {
    fn piece(&mut self, index: usize, form: u8) -> u64 {
        self.rows[index].piece(form, |text| self.counter.count(text))
    }

    fn group_line(&mut self, index: usize) -> u64 {
        self.rows[index].group_line(|text| self.counter.count(text))
    }

    fn group_header(&mut self, _: Heading) -> u64 {
        unreachable!("the undated line never groups titles")
    }

    fn joint(&mut self) -> f64 {
        self.joint
    }
}

/// Use the fold's normal cost adapter after copying rows and removing dates.
#[cfg(test)]
pub(super) fn undated_reference(
    summaries: &[StoredCompartment],
    budget: f64,
    counter: Counter,
) -> (Plan, Vec<(i64, Visibility)>, Vec<line::PieceCounts>) {
    use crate::summary::render::{
        line_costs, line_summaries, render_one_compartment, rendered_tier, DecayRenderCompartment,
    };
    let undated: Vec<_> = summaries
        .iter()
        .map(|summary| {
            let mut row = DecayRenderCompartment::from(summary);
            row.start_date = None;
            row.end_date = None;
            row
        })
        .collect();
    let indices: Vec<_> = undated
        .iter()
        .enumerate()
        .filter_map(|(i, row)| (!row.is_no_content()).then_some(i))
        .collect();
    let rows: Vec<_> = indices.iter().map(|&i| &undated[i]).collect();
    let mut counts = vec![line::PieceCounts::default(); indices.len()];
    let plan = line::plan(
        &line_summaries(&rows),
        budget,
        &mut line_costs(&rows, &mut counts, |text| counter.count(text)),
        Options::default(),
    );
    let visible = indices
        .into_iter()
        .zip(rows)
        .zip(&plan.forms)
        .map(|((i, row), &form)| {
            let text = render_one_compartment(row, rendered_tier(row, form));
            let visibility = if text.is_empty() {
                Visibility::Hidden
            } else if text.contains('\n') {
                Visibility::Body
            } else {
                Visibility::Heading
            };
            (summaries[i].sequence, visibility)
        })
        .collect();
    (plan, visible, counts)
}

pub(super) fn prefix_len(
    stretches: &[HistoryStretch],
    mut visible: &[(i64, Visibility)],
    threshold: f64,
    title_weight: f64,
) -> usize {
    let mut end = 0;
    for (i, stretch) in stretches.iter().enumerate() {
        let start = visible.partition_point(|&(sequence, _)| sequence < stretch.first_sequence);
        let stop = visible.partition_point(|&(sequence, _)| sequence <= stretch.last_sequence);
        let share = visible_share(
            visible[start..stop]
                .iter()
                .map(|&(_, visibility)| visibility),
            stretch.members,
            title_weight,
        );
        if share < threshold {
            end = i + 1;
        }
        visible = &visible[stop..];
    }
    end
}

pub(super) fn visible_share(
    visibility: impl IntoIterator<Item = Visibility>,
    members: usize,
    title_weight: f64,
) -> f64 {
    let (bodies, headings) =
        visibility
            .into_iter()
            .fold((0, 0), |(bodies, headings), visibility| match visibility {
                Visibility::Body => (bodies + 1, headings),
                Visibility::Heading => (bodies, headings + 1),
                Visibility::Hidden => (bodies, headings),
            });
    (f64::from(bodies) + f64::from(headings) * title_weight) / members as f64
}
