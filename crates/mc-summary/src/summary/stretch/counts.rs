//! Undated piece counts for deciding which older stretches need a text.

use super::{
    format_group_line, format_heading, render_with_body, CountedAs, HistoryCounts, SummaryBody,
    Visibility,
};
use crate::context_db::StoredCompartment;
use crate::count::KeptCounts;
use crate::summary::line::{self, PieceCounts};

impl CountedAs {
    fn undated(summary: &StoredCompartment, body: SummaryBody<'_>) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hash = std::hash::DefaultHasher::new();
        // Compare the borrowed inputs once for all forms of this summary.
        // Rows can be rewritten without changing their sequence or timestamp.
        summary.title.hash(&mut hash);
        body.legacy.hash(&mut hash);
        body.uses_flat_content().hash(&mut hash);
        if body.uses_flat_content() {
            body.content.hash(&mut hash);
        } else {
            body.tiers.hash(&mut hash);
        }
        Self {
            start_message: summary.start_message,
            end_message: summary.end_message,
            created_at: summary.created_at,
            start_date: None,
            end_date: None,
            undated_text: Some(hash.finish()),
        }
    }
}

/// Unlike a full rebuild of history, selecting stretches ignores days.
/// Keep its counts separate so it cannot evict the rebuild's dated counts.
#[derive(Debug, Default)]
pub(crate) struct UndatedHistoryCounts {
    history: HistoryCounts,
    day_allowances: std::sync::Mutex<Vec<(Option<cortexkit_tokens::Family>, u64)>>,
    stretches: KeptCounts<(i64, StretchText)>,
}

/// One of the texts of a stretch that a fold prices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::summary) enum StretchText {
    /// The shortest form's body alone.
    Body,
    /// The shortest form under its heading without days.
    Undated,
    /// A form (1 to 4) under its heading, as it is printed.
    Printed(u8),
}

impl UndatedHistoryCounts {
    pub(in crate::summary) fn day_allowance(&self, counter: crate::count::Counter) -> u64 {
        let mut allowances = self.day_allowances.lock().expect("count cache");
        let family = counter.family();
        if let Some((_, tokens)) = allowances.iter().find(|(key, _)| *key == family) {
            return *tokens;
        }
        let suffix = super::heading_days(Some("2026-01-01"), Some("2026-12-31"));
        let tokens = counter.count(&suffix);
        allowances.push((family, tokens));
        tokens
    }

    /// The tokens of `text`, one of the texts of stretch `index`. Every fold
    /// prices every form of every stretch, and a written stretch rarely
    /// changes.
    pub(in crate::summary) fn stretch(
        &self,
        counter: crate::count::Counter,
        index: i64,
        which: StretchText,
        text: &str,
    ) -> u64 {
        self.stretches.count(counter, (index, which), text)
    }

    pub(in crate::summary) fn known<'a>(
        &self,
        counter: crate::count::Counter,
        summaries: &'a [StoredCompartment],
    ) -> Vec<UndatedSummary<'a>> {
        let mut counts = self.history.lock();
        if counts.family != Some(counter.family()) {
            counts.entries.clear();
            counts.family = Some(counter.family());
        }
        summaries
            .iter()
            .filter_map(|row| {
                let body = SummaryBody::from(row);
                if body.is_no_content(&row.title) {
                    return None;
                }
                let key = CountedAs::undated(row, body);
                let known = counts
                    .entries
                    .get(&row.sequence)
                    .filter(|(old, _)| *old == key)
                    .map_or_else(PieceCounts::default, |(_, known)| *known);
                Some(UndatedSummary {
                    row,
                    key,
                    known,
                    added_counts: false,
                })
            })
            .collect()
    }

    pub(in crate::summary) fn keep(
        &self,
        counter: crate::count::Counter,
        summaries: Vec<UndatedSummary<'_>>,
    ) {
        let mut counts = self.history.lock();
        if counts.family == Some(counter.family()) {
            for summary in summaries.into_iter().filter(|summary| summary.added_counts) {
                counts
                    .entries
                    .insert(summary.row.sequence, (summary.key, summary.known));
            }
        }
    }

    #[cfg(test)]
    pub(in crate::summary) fn piece_counts(&self, sequence: i64) -> PieceCounts {
        self.history
            .lock()
            .entries
            .get(&sequence)
            .map_or_else(PieceCounts::default, |(_, known)| *known)
    }

    pub(crate) fn retain(&self, keep: impl Fn(i64) -> bool) {
        self.history.retain(keep);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.history.len()
    }
}

/// A borrowed summary and the counts the undated line can use. The counts
/// carry their own row, so no second index is needed around no-content rows.
pub(in crate::summary) struct UndatedSummary<'a> {
    pub row: &'a StoredCompartment,
    key: CountedAs,
    known: PieceCounts,
    added_counts: bool,
}

impl UndatedSummary<'_> {
    pub(in crate::summary) fn heading(&self) -> String {
        format_heading(
            self.row.start_message,
            self.row.end_message,
            &self.row.title,
            "",
        )
    }

    pub(in crate::summary) fn visibility(&self, form: u8) -> Visibility {
        SummaryBody::from(self.row).visibility(&self.row.title, form)
    }

    // `line::fill_titles` uses the line cost to price a title on its own,
    // even when no titles can share a day heading.
    pub(in crate::summary) fn group_line(&mut self, count: impl FnOnce(&str) -> u64) -> u64 {
        if let Some(known) = self.known.line {
            return known.tokens;
        }
        let text = format_group_line(self.row.start_message, &self.row.title);
        let tokens = count(&text);
        self.known.line = Some(line::Counted {
            tokens,
            text: line::text_hash(&text),
        });
        self.added_counts = true;
        tokens
    }

    pub(in crate::summary) fn piece(&mut self, form: u8, count: impl FnOnce(&str) -> u64) -> u64 {
        let slot = usize::from(form - 1);
        if let Some(known) = self.known.forms[slot] {
            return known.tokens;
        }
        let body = SummaryBody::from(self.row);
        let text = render_with_body(self.heading(), body, body.rendered_tier(form));
        let tokens = count(&text);
        self.known.forms[slot] = Some(line::Counted {
            tokens,
            text: line::text_hash(&text),
        });
        self.added_counts = true;
        tokens
    }
}
