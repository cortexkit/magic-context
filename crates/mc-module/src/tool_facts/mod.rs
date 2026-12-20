//! Optional observations from the execution that produced a session tool reply.

pub(crate) mod context;
pub(crate) mod items;

use std::ops::Range;

use crate::tool_views::record::{Common, Effect, Label, Outcome, Record, ScalarOrList};

#[derive(Default)]
pub(crate) struct Collector {
    pub(crate) context: Option<context::ContextFacts>,
    pub(crate) items: Option<items::ItemObservation>,
}

impl Collector {
    pub(crate) fn retain_reply(&mut self, omitted: Option<Range<usize>>) {
        if let Some(context::ContextFacts::Reduce(reduce)) = self.context.as_mut() {
            reduce.retain_reply(omitted.clone());
        }
        if let Some(items) = &mut self.items {
            items.retain_reply(omitted.as_ref());
        }
    }
}

pub(crate) struct Facts<A, F, D> {
    pub(crate) outcome: Outcome,
    pub(crate) common: Common<A>,
    pub(crate) label: Label,
    pub(crate) fields: F,
    pub(crate) detail: Option<D>,
}

impl<A, F, D> Facts<A, F, D> {
    pub(crate) fn new(
        outcome: Outcome,
        action: Option<A>,
        effect: Option<Effect>,
        count: Option<i64>,
        fields: F,
        detail: Option<D>,
    ) -> Self {
        Self {
            outcome,
            common: Common {
                action,
                effect,
                count,
            },
            label: Label::default(),
            fields,
            detail,
        }
    }

    pub(crate) fn into_record(self, duration_ms: i64) -> (Record<A, F>, Option<D>) {
        (
            Record {
                duration_ms,
                outcome: self.outcome,
                common: self.common,
                label: self.label,
                fields: self.fields,
            },
            self.detail,
        )
    }
}

pub(crate) fn count(value: usize) -> Option<i64> {
    i64::try_from(value).ok().filter(|n| *n > 0)
}

/// A wire list must represent the whole set, not just its first 64 values.
pub(super) fn scalar_or_list<T: Clone>(values: &[T]) -> Option<ScalarOrList<T>> {
    match values {
        [value] => Some(ScalarOrList::Scalar(value.clone())),
        [_, _, ..] if values.len() <= 64 => Some(ScalarOrList::List(values.to_vec())),
        _ => None,
    }
}

pub(super) fn survived(span: &Range<usize>, omitted: Option<&Range<usize>>) -> bool {
    omitted.is_none_or(|cut| span.end <= cut.start || cut.end <= span.start)
}
