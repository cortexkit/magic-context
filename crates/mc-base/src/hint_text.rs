//! Recognize and remove stored automatic search hints from derived text.

use regex::Regex;
use std::sync::OnceLock;

pub const HINT_FOOTER: &str = "If the fragments above seem relevant to the current request, you may run ctx_search to retrieve full context. Otherwise ignore.";

/// A stored hint was rendered for the reader that received the prompt, not
/// for a later reader of the transcript. Omit it only from derived inputs.
pub fn without_stored_hint(text: &str) -> &str {
    let Some(start) = text.rfind("\n\n<ctx-search-hint>") else {
        return text;
    };
    if is_generated_hint(text[start..].trim_start()) {
        &text[..start]
    } else {
        text
    }
}

// This recognizes the text shape, not who wrote it. A user's own copy of
// the exact generated block at the end of their text is stripped too. If an
// old index row joins the hint to the next fragment with one space, the
// fragment boundary is lost and the hint's words remain searchable.
fn is_generated_hint(text: &str) -> bool {
    let Some(body) = text.strip_suffix("</ctx-search-hint>") else {
        return false;
    };
    let body = body.trim_end();
    if !body.ends_with(HINT_FOOTER) && !body.ends_with('…') {
        return false;
    }
    static HINT: OnceLock<Regex> = OnceLock::new();
    HINT.get_or_init(|| {
        Regex::new(
            r"\A<ctx-search-hint>\s+Your memory may contain [1-9][0-9]* related fragments?:\s+- ",
        )
        .unwrap()
    })
    .is_match(body)
}

/// Old evidence and index rows collapsed whitespace after the hint was appended. Only
/// recognize the module's rendering at the end of a fragment, not arbitrary
/// paired markup. Index fragments can end before a join or omission marker.
pub fn without_normalized_hint(text: &str) -> std::borrow::Cow<'_, str> {
    const CLOSE: &str = "</ctx-search-hint>";
    let mut cleaned = String::new();
    let mut cursor = 0;
    for (start, _) in text.match_indices("<ctx-search-hint>") {
        if start < cursor || (start != 0 && !matches!(text.as_bytes()[start - 1], b' ' | b'\n')) {
            continue;
        }
        // A retrieved fragment can quote the closing marker as ordinary text.
        let end = text[start..]
            .match_indices(CLOSE)
            .map(|(close, _)| start + close + CLOSE.len())
            .find(|&end| {
                let rest = &text[end..];
                (rest.is_empty() || rest.starts_with(" / ") || rest.starts_with("\n[/!]\n"))
                    && is_generated_hint(&text[start..end])
            });
        if let Some(end) = end {
            cleaned.push_str(text[cursor..start].trim_end_matches(' '));
            cursor = end;
        }
    }
    if cursor == 0 {
        std::borrow::Cow::Borrowed(text)
    } else {
        cleaned.push_str(&text[cursor..]);
        std::borrow::Cow::Owned(cleaned)
    }
}
