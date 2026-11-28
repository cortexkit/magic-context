//! Omission annotations in message search's stored text and displayed excerpts.

use crate::js_text::string_from_utf16_prefix;
use crate::neutral::OMITTED_PART_LABEL;

use super::super::text::{snippet_start, utf16_len, utf16_slice, PREVIEW_LIMIT};

// The same SQLite column stores text and supplies the FTS terms. Punctuation
// adds no search terms, and normalized fragments cannot contain these lines.
const OMITTED_START: &str = "\n[!]\n";
const OMITTED_END: &str = "\n[/!]\n";

pub(super) fn indexed_fragment(text: String, omitted: bool) -> String {
    if omitted {
        format!("{OMITTED_START}{text}{OMITTED_END}")
    } else {
        text
    }
}

/// Find the excerpt using only the actual words, then label each omitted
/// fragment it intersects, even if the match starts inside that fragment.
/// Unannotated rows continue through the ordinary snippet and preview paths.
pub(super) fn labeled_excerpt(content: &str, query: &str) -> Option<String> {
    let (mut before, mut rest) = content.split_once(OMITTED_START)?;
    let mut units = Vec::new();
    let mut spans = Vec::new();
    let mut record = |text: &str, omitted| {
        let start = units.len();
        units.extend(text.encode_utf16());
        spans.push((start..units.len(), omitted));
    };
    loop {
        record(before, false);
        let (omitted, remaining) = rest.split_once(OMITTED_END)?;
        record(omitted, true);
        match remaining.split_once(OMITTED_START) {
            Some(pair) => (before, rest) = pair,
            None => {
                record(remaining, false);
                break;
            }
        }
    }
    let text = String::from_utf16_lossy(&units);
    let cap = PREVIEW_LIMIT - utf16_len(OMITTED_PART_LABEL) - 3;
    let start = snippet_start(&text, &units, query, cap).unwrap_or(0);
    let end = (start + cap).min(units.len());
    let mut output = String::new();
    let mut clipped = end < units.len();
    let mut previous_omitted = false;
    for (range, omitted) in spans {
        let from = start.max(range.start);
        let until = end.min(range.end);
        if from >= until {
            continue;
        }
        let text = utf16_slice(&units, from, until);
        let text = if omitted || previous_omitted || output.is_empty() {
            text.trim_start()
        } else {
            &text
        };
        if text.is_empty() {
            continue;
        }
        let mut budget = PREVIEW_LIMIT - 1 - utf16_len(&output);
        if omitted {
            let label_width = utf16_len(OMITTED_PART_LABEL) + 1 + usize::from(!output.is_empty());
            if budget <= label_width {
                clipped = true;
                break;
            }
            output.truncate(output.trim_end().len());
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(OMITTED_PART_LABEL);
            output.push('\n');
            budget -= label_width;
        } else if previous_omitted && budget > 0 {
            output.push('\n');
            budget -= 1;
        }
        if from == start && start > 0 && budget > 0 {
            output.push('…');
            budget -= 1;
        }
        if utf16_len(text) > budget {
            output.push_str(&string_from_utf16_prefix(
                &text.encode_utf16().collect::<Vec<_>>(),
                budget,
            ));
            clipped = true;
            break;
        }
        output.push_str(text);
        previous_omitted = omitted;
    }
    output.truncate(output.trim_end().len());
    if clipped {
        output.push('…');
    }
    Some(output)
}
