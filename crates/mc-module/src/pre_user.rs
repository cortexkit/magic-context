//! What ck-mc adds to a person's message before the runner stores it (the
//! `pre_user` hook of the step-transform-provider contract): for sessions
//! with automatic memory, a short hint after it when a search over memories,
//! history and commits finds something relevant.
//!
//! The runner stores the message with the hint, so it is written once and
//! replayed byte for byte like any other message: it never costs a cache
//! rebuild. The rules follow the plugin's `auto-search-runner.ts`.

use regex::Regex;
use std::sync::OnceLock;

use crate::search::text;

/// Text to put after a person's message. Absent changes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Addition {
    pub append: Option<String>,
}

/// How long the search behind a hint may take, the query embedding
/// included. A slower search gives the message no hint; the message is never
/// held up for it.
pub const AUTO_SEARCH_TIMEOUT_MS: u64 = 1_000;
pub(crate) const HINT_FOOTER: &str = "If the fragments above seem relevant to the current request, you may run ctx_search to retrieve full context. Otherwise ignore.";

/// Whether the message already carries a memory hint, which a second one
/// would only repeat.
pub fn has_hint(text: &str) -> bool {
    text.contains("<ctx-search-hint>") || text.contains("<ctx-search-auto>")
}

/// A stored hint was rendered for the reader that received the prompt, not
/// for a later reader of the transcript. Omit it only from derived inputs.
pub(crate) fn without_stored_hint(text: &str) -> &str {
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
pub(crate) fn without_normalized_hint(text: &str) -> std::borrow::Cow<'_, str> {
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

/// What the person typed, for searching: system reminders, comments, markup
/// and tag numbers removed, as the plugin cleans a prompt before embedding
/// it, so plugin text never reaches the search or the embedding endpoint.
pub fn prompt_text(raw: &str) -> String {
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static TRAILING: OnceLock<Regex> = OnceLock::new();
    static BLANK_LINES: OnceLock<Regex> = OnceLock::new();
    let compile = |cell: &'static OnceLock<Regex>, pattern: &str| -> &'static Regex {
        cell.get_or_init(|| Regex::new(pattern).expect("prompt pattern"))
    };
    let text = text::remove_system_reminders(raw);
    let text = compile(&COMMENT, r"(?s)<!--.*?-->").replace_all(&text, "");
    let text = compile(&TAG, r"</?[a-zA-Z][^<>]*>").replace_all(&text, "");
    let text = compile(&NUMBER, r"§\d+§\s*").replace_all(&text, "");
    let text = compile(&TRAILING, r"[ \t]+\n").replace_all(&text, "\n");
    let text = compile(&BLANK_LINES, r"\n{3,}").replace_all(&text, "\n\n");
    text.trim().to_owned()
}

/// Text blocks eligible for additions before the runner stores a prompt,
/// with the message's time from the runner's machine when it sends one.
pub(crate) fn person_blocks(
    subject: &cortexkit_role_step_transform_provider::hook::Subject,
) -> Option<(&[String], Option<u64>)> {
    match subject {
        cortexkit_role_step_transform_provider::hook::Subject::PreUser {
            blocks,
            delivery: None,
            mark: None,
            at_ms,
        } if !blocks.is_empty() => Some((blocks, *at_ms)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_delivered_or_marked_prompts_are_not_person_messages() {
        use cortexkit_role_step_transform_provider::hook::Subject;
        use serde_json::json;
        let human: Subject =
            serde_json::from_value(json!({"hook":"pre_user","blocks":["Fix the parser"]})).unwrap();
        assert_eq!(person_blocks(&human).map(|(_, at)| at), Some(None));
        let stamped: Subject = serde_json::from_value(
            json!({"hook":"pre_user","blocks":["Fix the parser"],"at_ms":42}),
        )
        .unwrap();
        assert_eq!(person_blocks(&stamped).map(|(_, at)| at), Some(Some(42)));
        for extra in [
            json!({"delivery":"steer"}),
            json!({"delivery":"queue"}),
            json!({"mark":{"kind":"notice"}}),
        ] {
            let mut value = json!({"hook":"pre_user","blocks":["Fix the parser"]});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let subject: Subject = serde_json::from_value(value).unwrap();
            assert!(person_blocks(&subject).is_none());
        }
    }

    #[test]
    fn prompts_lose_plugin_text() {
        assert_eq!(
            prompt_text("<system-reminder>a <system-reminder>b</system-reminder> c</system-reminder>Fix <b>the</b> parser<!-- +5m -->"),
            "Fix the parser"
        );
        assert_eq!(prompt_text("§12§ hello"), "hello");
        assert!(has_hint("x\n\n<ctx-search-hint>\n…"));
    }

    #[test]
    fn only_a_generated_hint_at_the_end_of_the_last_text_part_is_removed() {
        let earlier = "Words\n\n<ctx-search-hint>\nYour memory may contain 1 related fragment:\n- quotedcontrol…\n</ctx-search-hint>";
        let last = "Last words\n\n<ctx-search-hint>\nYour memory may contain 1 related fragment:\n- modulehint…\n</ctx-search-hint>";
        let text = text::indexable_content(true, &[earlier, last]);
        assert!(text.contains("quotedcontrol"));
        assert!(text.ends_with(" / Last words"));
        assert!(!text.contains("modulehint"));
    }
}
