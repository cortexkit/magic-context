//! Reply-only shaping: stored transcripts, memories and notes stay unchanged.

use std::ops::Range;

use cortexkit_role_tool_provider::result::{
    legacy_model_visible_bytes, legacy_model_visible_lines, model_visible_bytes,
    model_visible_lines, ContentPart, ToolResult, MAX_MODEL_VISIBLE_BYTES, MAX_MODEL_VISIBLE_LINES,
};

/// ck-mc also serves consumers without a negotiated result format. Account
/// for the legacy JSON envelope and escaping as well as the decoded text.
pub(crate) fn fits(text: &str) -> bool {
    if text.len() > MAX_MODEL_VISIBLE_BYTES {
        return false;
    }
    let mut result = ToolResult::new(vec![ContentPart::text(text)]);
    result.is_error = Some(true);
    if model_visible_bytes(&result) > MAX_MODEL_VISIBLE_BYTES
        || model_visible_lines(&result) > MAX_MODEL_VISIBLE_LINES
    {
        return false;
    }
    let legacy = serde_json::to_value(result).expect("tool result serializes");
    legacy_model_visible_bytes(&legacy) <= MAX_MODEL_VISIBLE_BYTES
        && legacy_model_visible_lines(&legacy) <= MAX_MODEL_VISIBLE_LINES
}

/// Keep both ends of a reply that has no paging operation, such as a tool
/// error. Tools with a meaningful continuation budget it before reaching here.
pub(crate) fn bounded(text: String) -> String {
    bounded_with_cut(text).0
}

/// The omitted byte interval is in the original UTF-8 reply, not the result
/// with the omission marker. An item survives only if its whole span remains.
pub(crate) fn bounded_with_cut(text: String) -> (String, Option<Range<usize>>) {
    if fits(&text) {
        return (text, None);
    }
    let mut low = 0;
    let mut high = text.len().min(MAX_MODEL_VISIBLE_BYTES);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(&cut_middle(&text, mid).0) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let (reply, omitted) = cut_middle(&text, low);
    (reply, Some(omitted))
}

fn cut_middle(text: &str, limit: usize) -> (String, Range<usize>) {
    let marker_budget = format!(
        "\n[… {} bytes omitted here to fit the tool result limit …]\n",
        usize::MAX
    )
    .len();
    let kept = limit.saturating_sub(marker_budget);
    let mut head = kept * 3 / 4;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (kept - head);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let omitted = tail - head;
    (
        format!(
            "{}\n[… {omitted} bytes omitted here to fit the tool result limit …]\n{}",
            &text[..head],
            &text[tail..]
        ),
        head..tail,
    )
}

/// End of the longest UTF-8 prefix that leaves room for a footer (including
/// any separating newlines). Callers can round this down to a line boundary.
pub(crate) fn prefix_end(heading: &str, text: &str, footer: &str) -> usize {
    let mut high = text.len().min(MAX_MODEL_VISIBLE_BYTES);
    let mut low = 0;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(&format!(
            "{heading}{}{footer}",
            &text[..text.floor_char_boundary(mid)]
        )) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    text.floor_char_boundary(low)
}

/// An oversized read with no cursor keeps a prefix and says how much of the
/// original didn't fit. `guidance` remains visible even when the body is cut.
pub(crate) fn read_preview(body: String, guidance: &str) -> String {
    read_preview_with_end(body, guidance).0
}

/// Also return the byte boundary of the retained original body. Guidance
/// and the omission notice are not part of any returned item.
pub(crate) fn read_preview_with_end(mut body: String, guidance: &str) -> (String, usize) {
    let end = body.len();
    body.push_str(guidance);
    if fits(&body) {
        return (body, end);
    }
    body.truncate(end);
    let notice = |text: &str| {
        let lines = cortexkit_role_tool_provider::result::text_lines(text);
        format!(
            "\n\n[{} bytes across {lines} line(s) omitted from this read.]{guidance}",
            text.len()
        )
    };
    let cut = prefix_end("", &body, &notice(&body));
    let footer = notice(&body[cut..]);
    body.truncate(cut);
    body.push_str(&footer);
    (body, cut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_tool_provider::result::{model_visible_bytes, ContentPart, ToolResult};

    #[test]
    fn single_item_keeps_both_utf8_ends_and_counts_the_omitted_bytes() {
        let original = format!("BEGIN{}END", "🦀界".repeat(30_000));
        assert!(original.len() > 200_000);
        let shaped = bounded(original.clone());
        let (head, rest) = shaped.split_once("\n[… ").unwrap();
        let (count, rest) = rest
            .split_once(" bytes omitted here to fit the tool result limit")
            .unwrap();
        let (_, tail) = rest.split_once(" …]\n").unwrap();
        assert!(original.starts_with(head));
        assert!(original.ends_with(tail));
        assert_eq!(
            count.parse::<usize>().unwrap(),
            original.len() - head.len() - tail.len()
        );
        assert!(head.len().abs_diff(tail.len() * 3) < 16);
        let result = ToolResult::new(vec![ContentPart::text(shaped)]);
        let bytes = model_visible_bytes(&result);
        assert!(bytes <= MAX_MODEL_VISIBLE_BYTES, "{bytes}");
    }

    #[test]
    fn exact_boundary_is_unchanged() {
        let mut result = ToolResult::new(vec![ContentPart::text("")]);
        result.is_error = Some(true);
        let envelope = legacy_model_visible_bytes(&serde_json::to_value(result).unwrap());
        let text = "a".repeat(MAX_MODEL_VISIBLE_BYTES - envelope);
        assert_eq!(bounded(text.clone()), text);
        assert!(bounded(format!("{text}b")).len() <= MAX_MODEL_VISIBLE_BYTES);
    }

    #[test]
    fn legacy_envelope_includes_json_escaping() {
        let text = "\0\n\"\\".repeat(20_000);
        let shaped = bounded(text);
        assert!(fits(&shaped));
        assert!(shaped.contains("bytes omitted here"));
    }

    #[test]
    fn middle_cut_reports_original_boundaries_with_legacy_escaping() {
        let short = "🦀\n\"\\".to_owned();
        assert_eq!(bounded_with_cut(short.clone()), (short, None));

        // The text alone fits, but its escaped legacy envelope does not.
        let original = format!("BEGIN{}END", "🦀\0\"\\".repeat(6_000));
        assert!(original.len() < MAX_MODEL_VISIBLE_BYTES);
        let (shaped, omitted) = bounded_with_cut(original.clone());
        let cut = omitted.expect("legacy escape expansion requires a cut");
        assert!(fits(&shaped));
        assert!(original.is_char_boundary(cut.start) && original.is_char_boundary(cut.end));
        assert_eq!(
            shaped,
            format!(
                "{}\n[… {} bytes omitted here to fit the tool result limit …]\n{}",
                &original[..cut.start],
                cut.len(),
                &original[cut.end..]
            )
        );
        use crate::tool_facts::survived;
        assert!(survived(&(0..cut.start), Some(&cut)));
        assert!(survived(&(cut.end..original.len()), Some(&cut)));
        assert!(!survived(
            &(original.floor_char_boundary(cut.start - 1)..cut.end),
            Some(&cut)
        ));
        assert!(!survived(
            &(cut.start..original.ceil_char_boundary(cut.end + 1)),
            Some(&cut)
        ));
        assert!(!survived(&cut, Some(&cut)));
    }

    #[test]
    fn preview_reports_original_body_bytes_without_guidance() {
        let guidance = "\n\nRead a smaller page.";
        assert_eq!(
            read_preview_with_end("café".into(), guidance),
            (format!("café{guidance}"), "café".len())
        );
        let body = format!("first\n{}\nlast", "🦀\n".repeat(3_000));
        let (reply, end) = read_preview_with_end(body.clone(), guidance);
        assert!(end < body.len());
        assert!(body.is_char_boundary(end));
        assert_eq!(&reply[..end], &body[..end]);
        assert!(reply[end..].starts_with(&format!("\n\n[{} bytes across", body.len() - end)));
        assert!(reply.ends_with(guidance));
        assert!(fits(&reply));
    }
}
