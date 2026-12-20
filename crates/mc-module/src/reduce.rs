//! `ctx_reduce`: the model names tag numbers it no longer needs, and ck-mc
//! holds them for the next view. Nothing is dropped by the call itself; the
//! drops land on the next pass that may rebuild.

use std::collections::BTreeSet;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};

use crate::lanes::{self, PartKey};

pub(crate) enum Stamp {
    Queue(PartKey),
    AcknowledgeOnly,
    Skip(SkipReason),
    SelfCall,
    BeforeCut,
}

#[derive(Clone, Copy)]
pub(crate) enum SkipReason {
    ProtectedNotice,
    ProtectedFile,
    ProviderFraming,
}

impl SkipReason {
    pub(crate) fn reply(self) -> &'static str {
        match self {
            Self::ProtectedNotice => "is a kept notice from the person",
            Self::ProtectedFile => "is a file in a protected message",
            Self::ProviderFraming => "is provider framing, nothing to reclaim",
        }
    }
}

/// Classify a resolved tag for `ctx_reduce` and for reminders about what it
/// could queue. A part can count toward the tool's acknowledgement without
/// changing the queue: it was already queued, processed, or kept in place.
pub(crate) fn classify_stamp(
    entry: &Entry,
    part: &Part,
    cut: Option<u64>,
    first_kept: Option<&str>,
    covered: bool,
    queued: &BTreeSet<PartKey>,
) -> Stamp {
    if crate::neutral::protects_from_explicit_drop(entry) {
        Stamp::Skip(SkipReason::ProtectedNotice)
    } else if matches!(&part.body, PartBody::File(_))
        && crate::neutral::protects_from_automatic_reclaim(entry)
    {
        Stamp::Skip(SkipReason::ProtectedFile)
    } else if matches!(&part.body, PartBody::Tool(tool) if lanes::normalize_tool_name(&tool.name) == "ctx_reduce")
    {
        Stamp::SelfCall
    } else if entry.role == Role::Assistant
        && matches!(&part.body, PartBody::Text { text } if text.trim().is_empty())
    {
        Stamp::Skip(SkipReason::ProviderFraming)
    } else if cut.is_some_and(|cut| entry.ordinal <= cut) {
        Stamp::BeforeCut
    } else if Some(entry.mid.as_str()) == first_kept || covered {
        Stamp::AcknowledgeOnly
    } else {
        let key = (entry.mid.clone(), part.id.clone());
        if queued.contains(&key) {
            Stamp::AcknowledgeOnly
        } else {
            Stamp::Queue(key)
        }
    }
}

/// The most numbers one range may name, so a typo such as `1-999999999`
/// cannot make a call expand into millions of numbers.
pub const MAX_RANGE: u64 = 1_000;

/// Parse a tag list like [`parse_tags`], keeping the order given and the
/// first of any repeat.
pub fn parse_tags_in_order(spec: &str) -> Result<Vec<u64>, String> {
    use std::sync::OnceLock;
    static DROPPED: OnceLock<regex::Regex> = OnceLock::new();
    static TAG_WORD: OnceLock<regex::Regex> = OnceLock::new();
    static HANDLE: OnceLock<regex::Regex> = OnceLock::new();
    let dropped = DROPPED.get_or_init(|| regex::Regex::new(r"\[dropped\s+§(\d+)§\]").unwrap());
    let tag_word = TAG_WORD.get_or_init(|| regex::Regex::new(r"tag\s+(\d+)").unwrap());
    let handle = HANDLE.get_or_init(|| regex::Regex::new(r"§(\d+)§?").unwrap());
    let normalized = dropped.replace_all(spec, "$1");
    let normalized = tag_word.replace_all(&normalized, "$1");
    let normalized = handle.replace_all(&normalized, "$1");
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return Err("Range string must not be empty".into());
    }
    let mut tags = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in normalized.split(',') {
        let item = item.trim();
        let number = |value: &str| {
            let value = value.trim();
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!("Invalid integer: \"{value}\""));
            }
            value
                .parse::<u64>()
                .map_err(|_| format!("Invalid integer: \"{value}\""))
        };
        let (low, high) = match item.split_once('-') {
            Some((low, high)) => (number(low)?, number(high)?),
            None => {
                let tag = number(item)?;
                (tag, tag)
            }
        };
        if low > high {
            return Err(format!(
                "Invalid range \"{item}\": start ({low}) must be <= end ({high})"
            ));
        }
        let size = u128::from(high) - u128::from(low) + 1;
        if size > u128::from(MAX_RANGE) {
            return Err(format!(
                "Range \"{item}\" exceeds maximum size of {MAX_RANGE} elements (got {size})"
            ));
        }
        for tag in low..=high {
            if seen.insert(tag) {
                tags.push(tag);
            }
        }
    }
    if tags.len() > MAX_RANGE as usize {
        return Err(format!(
            "Total range size exceeds maximum of {MAX_RANGE} elements (got {})",
            tags.len()
        ));
    }
    Ok(tags)
}

/// Parse a drop list such as `3-5,8,§12§`: numbers and inclusive ranges,
/// separated by commas, with optional section signs around a number.
pub fn parse_tags(spec: &str) -> Result<Vec<u64>, String> {
    let mut tags = parse_tags_in_order(spec)?;
    tags.sort_unstable();
    Ok(tags)
}

/// The plugin's acknowledgement, including calls it leaves for automatic cleanup.
/// A stamped tag is all the reply reports: ranges usually name earlier
/// `ctx_reduce` calls alongside real work, so repeating the cleanup note on
/// every stamped reply would be noise. A call that names only such calls
/// stamps nothing, and then the note is the whole reply, so the model learns
/// that retrying is pointless.
pub fn reply(stamped: usize, self_stamps: usize) -> String {
    if stamped > 0 {
        return format!(
            "{stamped} tag{} stamped.",
            if stamped == 1 { "" } else { "s" }
        );
    }
    if self_stamps > 0 {
        return "Nothing stamped: ctx_reduce calls are cleaned up automatically.".into();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_ranges_and_section_signs_parse() {
        assert_eq!(parse_tags("3-5, 8,§12§,5").unwrap(), [3, 4, 5, 8, 12]);
        assert!(parse_tags("5-3").is_err());
        assert!(parse_tags("x").is_err());
        assert!(parse_tags(" , ").is_err());
        assert!(parse_tags("1-999999999").is_err());
    }

    #[test]
    fn reply_reports_only_the_stamped_count_once_anything_stamped() {
        assert_eq!(reply(1, 0), "1 tag stamped.");
        assert_eq!(reply(3, 0), "3 tags stamped.");
        assert_eq!(reply(1, 1), "1 tag stamped.");
        assert_eq!(reply(2, 1), "2 tags stamped.");
        assert_eq!(reply(2, 3), "2 tags stamped.");
    }

    #[test]
    fn reply_names_the_cleanup_note_only_when_nothing_stamped() {
        assert_eq!(
            reply(0, 1),
            "Nothing stamped: ctx_reduce calls are cleaned up automatically."
        );
        assert_eq!(
            reply(0, 2),
            "Nothing stamped: ctx_reduce calls are cleaned up automatically."
        );
        assert_eq!(reply(0, 0), "");
    }

    #[test]
    fn surface_range_and_total_limits_match_the_plugin_for_reduce_and_keep() {
        for parse in [parse_tags, parse_tags_in_order] {
            assert!(parse("1-1001").is_err());
            assert!(parse("1-1000,1001").is_err());
            assert_eq!(parse("1-1000,1-1000").unwrap().len(), 1000);
        }
    }
}
