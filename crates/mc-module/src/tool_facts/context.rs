use std::ops::Range;

use crate::expand::Mode;
use crate::reduce::SkipReason;
use crate::tool_views::{
    detail::{KeepDetail, ReduceDetail, ReduceSkip},
    record::{
        Effect, Expand, ExpandPage, ExpandSelector, Keep, KeepFields, Outcome, Ranges, Reduce,
        ReduceFields, ReduceSkipReason,
    },
    summary::{ExpandAction, KeepAction, ReduceAction},
};

use super::{count, scalar_or_list, survived, Collector, Facts};

pub(crate) enum ContextFacts {
    Reduce(ReduceObservation),
    Keep(Facts<KeepAction, Keep, KeepDetail>),
    Expand(Facts<ExpandAction, Expand, ()>),
}

pub(crate) struct SkippedStamp {
    tag: u64,
    reason: ReduceSkipReason,
    span: Range<usize>,
}

impl SkippedStamp {
    pub(crate) fn new(tag: u64, reason: SkipReason, span: Range<usize>) -> Self {
        let reason = match reason {
            SkipReason::ProtectedNotice => ReduceSkipReason::ProtectedNotice,
            SkipReason::ProtectedFile => ReduceSkipReason::ProtectedFile,
            SkipReason::ProviderFraming => ReduceSkipReason::ProviderFraming,
        };
        Self { tag, reason, span }
    }

    pub(crate) fn before_cut(tag: u64, span: Range<usize>) -> Self {
        Self {
            tag,
            reason: ReduceSkipReason::BeforeCut,
            span,
        }
    }
}

pub(crate) struct ReduceObservation {
    pub(crate) facts: Facts<ReduceAction, Reduce, ReduceDetail>,
    skips: Vec<SkippedStamp>,
}

impl ReduceObservation {
    pub(crate) fn accepted(
        stamped: &[u64],
        self_stamps: usize,
        added: bool,
        skips: Vec<SkippedStamp>,
    ) -> Self {
        let ranges = ranges(stamped);
        let record_ranges = scalar_or_list(&ranges);
        let detail = records_need_detail(&ranges, record_ranges.is_some() && skips.is_empty())
            .then_some(ReduceDetail {
                ranges,
                ..Default::default()
            });
        Self {
            facts: Facts::new(
                outcome(!stamped.is_empty() || self_stamps > 0, !skips.is_empty()),
                (!stamped.is_empty()).then_some(ReduceAction::Drop),
                if added {
                    Some(Effect::Applied)
                } else {
                    (!stamped.is_empty()).then_some(Effect::Noop)
                },
                count(stamped.len()),
                Reduce {
                    ranges: Ranges {
                        ranges: record_ranges,
                    },
                    fields: ReduceFields {
                        self_count: count(self_stamps),
                        ..Default::default()
                    },
                },
                detail,
            ),
            skips,
        }
    }

    pub(crate) fn retain_reply(&mut self, omitted: Option<Range<usize>>) {
        let mut reasons = Vec::new();
        let mut skipped = Vec::new();
        for item in std::mem::take(&mut self.skips) {
            if !survived(&item.span, omitted.as_ref()) {
                continue;
            }
            if !reasons.iter().any(|reason| {
                std::mem::discriminant(reason) == std::mem::discriminant(&item.reason)
            }) {
                reasons.push(item.reason);
            }
            skipped.push(ReduceSkip {
                range: item.tag.to_string(),
                reason: item.reason,
            });
        }
        self.facts.fields.fields.skipped = count(skipped.len());
        self.facts.fields.fields.skip_reasons = scalar_or_list(&reasons);
        if !skipped.is_empty() {
            self.facts
                .detail
                .get_or_insert_with(ReduceDetail::default)
                .skipped = skipped;
        }
    }
}

pub(crate) fn reduce_error(collector: Option<&mut Collector>) {
    if let Some(collector) = collector {
        collector.context = Some(ContextFacts::Reduce(ReduceObservation {
            facts: error(Reduce::default()),
            skips: Vec::new(),
        }));
    }
}

pub(crate) fn kept(collector: &mut Collector, kept: &[u64], missing: &[u64], over: &[u64]) {
    let kept_ranges = ranges(kept);
    let record_ranges = scalar_or_list(&kept_ranges);
    let skipped = !missing.is_empty() || !over.is_empty();
    let detail =
        (skipped || records_need_detail(&kept_ranges, record_ranges.is_some())).then(|| {
            KeepDetail {
                ranges: kept_ranges,
                not_found: ranges(missing),
                over_limit: ranges(over),
                cut: None,
            }
        });
    collector.context = Some(ContextFacts::Keep(Facts::new(
        outcome(!kept.is_empty(), skipped),
        Some(KeepAction::Keep),
        Some(Effect::Applied),
        count(kept.len()),
        Keep {
            ranges: Ranges {
                ranges: record_ranges,
            },
            fields: KeepFields {
                not_found: count(missing.len()),
                over_limit: count(over.len()),
            },
        },
        detail,
    )));
}

pub(crate) fn keep_error(collector: &mut Collector) {
    collector.context = Some(ContextFacts::Keep(error(Keep::default())));
}

pub(crate) fn selector(mode: &Mode) -> ExpandSelector {
    let integer = |number| i64::try_from(number).ok();
    match *mode {
        Mode::Tag(tag) => ExpandSelector {
            tag: integer(tag),
            ..Default::default()
        },
        Mode::Message(message) => ExpandSelector {
            from_message: integer(message),
            to_message: integer(message),
            ..Default::default()
        },
        Mode::Range { start, end, .. } => ExpandSelector {
            from_message: integer(start),
            to_message: integer(end),
            ..Default::default()
        },
    }
}

pub(crate) fn expanded(
    collector: &mut Collector,
    selector: ExpandSelector,
    page: ExpandPage,
    ok: bool,
) {
    collector.context = Some(ContextFacts::Expand(if ok {
        Facts::new(
            Outcome::Success,
            page.returned.map(|_| ExpandAction::Expand),
            Some(Effect::None),
            page.returned,
            Expand { selector, page },
            None,
        )
    } else {
        error(Expand {
            selector,
            page: ExpandPage::default(),
        })
    }));
}

pub(crate) fn include_message(page: &mut ExpandPage, ordinal: u64) {
    let ordinal = i64::try_from(ordinal).ok();
    page.first_message = page.first_message.or(ordinal);
    page.last_message = ordinal;
    page.returned = Some(page.returned.unwrap_or(0) + 1);
}

pub(crate) fn page_limits(page: &mut ExpandPage, more: bool, cut: bool, unsent: bool) {
    page.more = Some(more);
    page.cut = Some(cut);
    page.unsent = unsent.then_some(true);
}

fn error<A, F, D>(fields: F) -> Facts<A, F, D> {
    Facts::new(Outcome::Error, None, Some(Effect::None), None, fields, None)
}

fn outcome(accepted: bool, skipped: bool) -> Outcome {
    if accepted && skipped {
        Outcome::Partial
    } else {
        Outcome::Success
    }
}

fn records_need_detail(ranges: &[String], represented: bool) -> bool {
    !ranges.is_empty() && !represented
}

/// Compact consecutive tags without reordering the keep's priority order.
fn ranges(tags: &[u64]) -> Vec<String> {
    tags.chunk_by(|before, after| before.checked_add(1) == Some(*after))
        .map(|group| match group {
            [tag] => tag.to_string(),
            [first, .., last] => format!("{first}-{last}"),
            [] => unreachable!("range group is nonempty"),
        })
        .collect()
}
