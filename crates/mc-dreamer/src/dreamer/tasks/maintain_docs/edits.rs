//! The docs-upkeep task's answer, and the checks every change of it passes
//! before it is kept.
//!
//! The answer is one JSON array of section changes,
//! `{file, action, heading, text, reason}`, as the task's output frame asks.
//! A section is a heading line (`#` to `######`, outside code fences) and
//! everything under it until the next heading of the same or a higher level,
//! or the end of the file. Each change is checked on
//! its own, against both documents as the changes kept before it left them,
//! and is dropped with its reason when a check fails; the rest are kept and
//! applied in their order. The checks:
//!
//! - `file` is `ARCHITECTURE.md` or `STRUCTURE.md`, `action` is `replace`,
//!   `remove` or `add`, `heading` is one heading line, and `reason` one line;
//! - `replace` and `remove` name a heading the file holds exactly once, and
//!   `add` one it doesn't hold;
//! - the `text` of `replace` and `add` is one section that starts with its
//!   heading line, and holds no date;
//! - of two new sections about the same thing, the fuller one is kept;
//! - protected regions are preserved byte for byte and in order
//!   ([`super::protected`]), even when a change targets a parent section;
//! - the documents stay within their budget: when the kept changes make them
//!   larger than the budget (or larger than they are, when they already
//!   exceed it), the latest changes that make them larger are dropped first.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::protected;
use crate::docs_proposals::{DroppedChange, SectionChange, DOCUMENTS};
use crate::dreamer::dropped::{Dropped, Kind};

/// The actions a change may take.
const ACTIONS: [&str; 3] = ["replace", "remove", "add"];

/// The one JSON array of an answer, wherever it stands in the reply: alone,
/// in a code fence, or among prose. An empty array is an answer.
///
/// The reply is read from each `[` in turn as JSON; an array found there is
/// taken whole, and the reading goes on after its end, so the arrays inside
/// it and any code fences in its text don't count. A `[` that starts no JSON
/// (a bracket in prose) is passed over. The reply is refused when it holds
/// no array, more than one, or a `[{` that starts no readable JSON: a
/// malformed answer, whose inner arrays must not be taken for it.
pub(crate) fn parse_answer(reply: &str) -> Result<Vec<Value>, String> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = reply[from..].find('[') {
        let start = from + offset;
        let mut values = serde_json::Deserializer::from_str(&reply[start..]).into_iter::<Value>();
        match values.next() {
            Some(Ok(Value::Array(changes))) => {
                found.push(changes);
                from = start + values.byte_offset();
            }
            Some(Err(error)) if reply[start + 1..].trim_start().starts_with('{') => {
                return Err(format!(
                    "the reply's JSON array of section changes can't be read: {error}"
                ));
            }
            _ => from = start + 1,
        }
    }
    match found.len() {
        0 => Err("the reply holds no JSON array of section changes".into()),
        1 => Ok(found.remove(0)),
        count => Err(format!(
            "the reply holds {count} JSON arrays, not one array of section changes"
        )),
    }
}

/// One section of a document: its heading line and its line range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Section {
    pub heading: String,
    pub start: usize,
    pub end: usize,
}

fn heading_line() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^#{1,6} \S").expect("the heading pattern compiles"))
}

fn fence_line(line: &str) -> Option<(u8, usize, &str)> {
    let line = line.trim_start();
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let length = line.bytes().take_while(|byte| *byte == marker).count();
    (length >= 3).then(|| (marker, length, &line[length..]))
}

/// The sections of `text`, in heading order, including nested sections.
/// A heading inside a code fence opens none. Lines before the first heading
/// belong to no section.
pub(crate) fn sections(text: &str) -> Vec<Section> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut found: Vec<Section> = Vec::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut fence = None;
    for (at, line) in lines.iter().enumerate() {
        if let Some((marker, length, suffix)) = fence_line(line) {
            match fence {
                None if marker != b'`' || !suffix.contains('`') => fence = Some((marker, length)),
                Some((opener, minimum))
                    if marker == opener && length >= minimum && suffix.trim().is_empty() =>
                {
                    fence = None;
                }
                _ => (),
            }
        }
        if fence.is_none() && heading_line().is_match(line) {
            let level = line.bytes().take_while(|byte| *byte == b'#').count();
            // A new heading closes its peers and their descendants, but not
            // its parents, whose edits must include the nested text.
            while let Some(&(index, open_level)) = open.last() {
                if open_level < level {
                    break;
                }
                found[index].end = at;
                open.pop();
            }
            open.push((found.len(), level));
            found.push(Section {
                heading: line.trim_end_matches('\r').to_owned(),
                start: at,
                end: lines.len(),
            });
        }
    }
    found
}

/// A change as the model wrote it, its fields read as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Proposed {
    pub file: String,
    pub action: String,
    pub heading: String,
    pub text: String,
    pub reason: String,
}

impl Proposed {
    /// The change at `value`, or `None` when it isn't an object.
    pub(crate) fn of(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let field = |name: &str| {
            object
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Some(Self {
            file: field("file").trim().to_owned(),
            action: field("action").trim().to_owned(),
            heading: field("heading").trim().to_owned(),
            text: field("text"),
            reason: field("reason").trim().to_owned(),
        })
    }

    fn dropped(&self, reason: Dropped) -> Rejected {
        Rejected {
            file: self.file.clone(),
            action: self.action.clone(),
            heading: self.heading.clone(),
            reason,
        }
    }
}

impl From<&SectionChange> for Proposed {
    fn from(change: &SectionChange) -> Self {
        Self {
            file: change.file.clone(),
            action: change.action.clone(),
            heading: change.heading.clone(),
            text: change.text.clone(),
            reason: change.reason.clone(),
        }
    }
}

/// One document's text while the changes are applied; `None` while it
/// doesn't exist.
type Texts = [Option<String>; 2];

/// A rejected edit has a typed run entry but the pending proposal keeps its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Rejected {
    pub file: String,
    pub action: String,
    pub heading: String,
    pub reason: Dropped,
}

impl Rejected {
    pub(super) fn for_run(&self) -> Dropped {
        self.reason
            .clone()
            .map_text(|reason| format!("{} {} {}: {reason}", self.file, self.action, self.heading))
    }

    pub(super) fn for_proposal(&self) -> DroppedChange {
        DroppedChange {
            file: self.file.clone(),
            action: self.action.clone(),
            heading: self.heading.clone(),
            reason: self.reason.text().to_owned(),
        }
    }
}

/// What checking an answer kept and dropped, and the documents it leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Checked {
    pub kept: Vec<SectionChange>,
    pub dropped: Vec<Rejected>,
    /// Each document once the kept changes are applied, in [`DOCUMENTS`]
    /// order.
    pub results: Texts,
    /// The documents' tokens together, before and after.
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// The documents' tokens together, by `count`.
fn tokens(texts: &Texts, count: &dyn Fn(&str) -> u64) -> u64 {
    texts.iter().flatten().map(|text| count(text)).sum()
}

/// `text` with its trailing blank lines removed and one newline at its end,
/// when it had any text.
fn ended(text: &str) -> String {
    let body = text.trim_end_matches(['\n', '\r', ' ', '\t']);
    if body.is_empty() {
        String::new()
    } else {
        format!("{body}\n")
    }
}

/// Apply one change to `text` (a document's current text, empty when it
/// doesn't exist) once its own checks passed.
fn applied(text: &str, change: &Proposed, section: Option<&Section>) -> String {
    let new_section = change.text.trim_end_matches(['\n', '\r', ' ', '\t']);
    match (change.action.as_str(), section) {
        ("add", _) => {
            let body = text.trim_end_matches(['\n', '\r', ' ', '\t']);
            if body.is_empty() {
                format!("{new_section}\n")
            } else {
                format!("{body}\n\n{new_section}\n")
            }
        }
        (_, Some(section)) => {
            let mut lines: Vec<&str> = text.split('\n').collect();
            // A rewritten section keeps the blank lines that set it apart
            // from the next one; a removed section takes them with it.
            let mut content_end = section.end;
            while content_end > section.start + 1 && lines[content_end - 1].trim().is_empty() {
                content_end -= 1;
            }
            if change.action == "remove" {
                lines.drain(section.start..section.end);
            } else {
                lines.splice(section.start..content_end, new_section.split('\n'));
            }
            ended(&lines.join("\n"))
        }
        _ => text.to_owned(),
    }
}

/// Why `change` can't apply to `texts`, given the changes kept before it, or
/// the section it names and the document it leads to.
fn check(
    change: &Proposed,
    texts: &Texts,
    kept: &[SectionChange],
) -> Result<(usize, String), Dropped> {
    let Some(index) = DOCUMENTS.iter().position(|name| *name == change.file) else {
        return Err(Kind::Unreadable.reason("the file is neither ARCHITECTURE.md nor STRUCTURE.md"));
    };
    if !ACTIONS.contains(&change.action.as_str()) {
        return Err(Kind::Unreadable.reason("the action is neither replace, remove nor add"));
    }
    if change.heading.contains('\n') || !heading_line().is_match(&change.heading) {
        return Err(Kind::Unreadable.reason("the heading is not one markdown heading line"));
    }
    if change.reason.is_empty() || change.reason.contains('\n') {
        return Err(Kind::Unreadable.reason("the change gives no one-line reason"));
    }
    if kept
        .iter()
        .any(|earlier| earlier.file == change.file && earlier.heading == change.heading)
    {
        return Err(Kind::Unreadable.reason("an earlier change already changes this section"));
    }
    let text = texts[index].as_deref().unwrap_or_default();
    let found: Vec<Section> = sections(text)
        .into_iter()
        .filter(|section| section.heading == change.heading)
        .collect();
    let section = match (change.action.as_str(), found.len()) {
        ("add", 0) => None,
        ("add", _) => {
            return Err(Dropped::unclassified(
                "the file already has a section with this heading",
            ))
        }
        (_, 1) => Some(&found[0]),
        (_, 0) => {
            return Err(Dropped::unclassified(
                "the file has no section with this heading",
            ))
        }
        (_, count) => {
            return Err(Kind::Unreadable.reason(format!(
                "the heading appears {count} times in the file, so the section is ambiguous"
            )))
        }
    };
    if change.action != "remove" {
        let first_line = change.text.split('\n').next().unwrap_or_default();
        if first_line.trim_end() != change.heading {
            let kind = if change.text.trim().is_empty() {
                Kind::UnsuitableText
            } else {
                Kind::Unreadable
            };
            return Err(kind.reason("the text doesn't start with its heading line"));
        }
        let first_section_covers_text = sections(&change.text)
            .first()
            .is_some_and(|section| section.end == change.text.split('\n').count());
        if !first_section_covers_text {
            return Err(Kind::Unreadable.reason("the text holds more than one section"));
        }
        if let Some(date) =
            crate::dreamer::tasks::reflect_events::learnings::date_pattern().find(&change.text)
        {
            return Err(
                Kind::UnsuitableText.reason(format!("the text holds a date ({})", date.as_str()))
            );
        }
    }
    let after = applied(text, change, section);
    if after == text {
        return Err(Kind::NothingToDo.reason("the change leaves the section as it is"));
    }
    if !protected::kept(text, &after) {
        return Err(Kind::Protected.reason(if change.action == "remove" {
            "the removed section holds a protected region"
        } else {
            "the change alters a protected region"
        }));
    }
    Ok((index, after))
}

/// One pass of the checks over an answer.
struct Pass {
    kept: Vec<SectionChange>,
    /// Each dropped change with its position in the answer.
    dropped: Vec<(usize, Rejected)>,
    texts: Texts,
    /// Each kept change's position in the answer, with how many tokens it
    /// added to the documents (negative when it shrank them).
    grown: Vec<(usize, i64)>,
}

/// Check every change of `answer` against the documents `base` (each
/// `None` when it doesn't exist), skipping the ones in `withheld`, and
/// apply the rest in order.
fn check_all(
    answer: &[Proposed],
    new_edits: usize,
    base: &Texts,
    withheld: &BTreeMap<usize, Dropped>,
    count: &dyn Fn(&str) -> u64,
) -> Pass {
    let mut texts = base.clone();
    let mut kept: Vec<SectionChange> = Vec::new();
    let mut dropped = Vec::new();
    let mut grown = Vec::new();
    let mut new_kept = 0;
    for (position, change) in answer.iter().enumerate() {
        if let Some(reason) = withheld.get(&position) {
            dropped.push((position, change.dropped(reason.clone())));
            continue;
        }
        if position >= new_edits && overlaps_new_edit(change, &kept[..new_kept], base, &texts) {
            dropped.push((
                position,
                change.dropped(Dropped::unclassified(
                    "superseded by a new edit to the section",
                )),
            ));
            continue;
        }
        match check(change, &texts, &kept) {
            Ok((index, after)) => {
                let before = texts[index].as_deref().map_or(0, count);
                let added = count(&after) as i64 - before as i64;
                texts[index] = (!after.is_empty() || texts[index].is_some()).then_some(after);
                kept.push(SectionChange {
                    file: change.file.clone(),
                    action: change.action.clone(),
                    heading: change.heading.clone(),
                    text: change.text.clone(),
                    reason: change.reason.clone(),
                });
                grown.push((position, added));
                new_kept += usize::from(position < new_edits);
            }
            Err(reason) => dropped.push((position, change.dropped(reason))),
        }
    }
    Pass {
        kept,
        dropped,
        texts,
        grown,
    }
}

/// The changes that add a section another change adds as well, under another
/// heading. A model that reads the code in parts can find the same gap twice.
/// The longer text is kept; a new answer's goes before a pending proposal's.
fn repeated_additions(changes: &[Proposed], new_edits: usize) -> BTreeMap<usize, Dropped> {
    let mut repeated = BTreeMap::new();
    let additions: Vec<(usize, &Proposed)> = changes
        .iter()
        .enumerate()
        .filter(|(_, change)| change.action == "add")
        .collect();
    for (at, (first, one)) in additions.iter().enumerate() {
        for (second, other) in &additions[at + 1..] {
            if one.file != other.file || !say_the_same(&one.text, &other.text) {
                continue;
            }
            let second_is_pending = *first < new_edits && *second >= new_edits;
            let (gone, kept) = if second_is_pending || one.text.len() >= other.text.len() {
                (*second, one)
            } else {
                (*first, other)
            };
            repeated.entry(gone).or_insert_with(|| {
                Dropped::unclassified(format!("the new section {} says the same", kept.heading))
            });
        }
    }
    repeated
}

/// Whether two texts describe the same part of a project: they share at least
/// three names in code marks, and half of the words of the one with fewer.
/// Two parts that only touch share a name or two, or the names alone.
fn say_the_same(one: &str, other: &str) -> bool {
    static NAMES: OnceLock<Regex> = OnceLock::new();
    static WORDS: OnceLock<Regex> = OnceLock::new();
    let names = NAMES.get_or_init(|| Regex::new(r"`[^`\n]+`").expect("the pattern compiles"));
    let words = WORDS.get_or_init(|| Regex::new(r"\w{4,}").expect("the pattern compiles"));
    let found = |pattern: &Regex, text: &str| -> BTreeSet<String> {
        pattern
            .find_iter(text)
            .map(|found| found.as_str().to_lowercase())
            .collect()
    };
    let names = found(names, one).intersection(&found(names, other)).count();
    let (one, other) = (found(words, one), found(words, other));
    names >= 3 && one.intersection(&other).count() * 2 >= one.len().min(other.len())
}

/// A replacement or removal also covers its nested headings. Check both
/// texts so an old parent edit cannot undo a new addition or removal.
fn overlaps_new_edit(
    change: &Proposed,
    new: &[SectionChange],
    base: &Texts,
    current: &Texts,
) -> bool {
    let Some(index) = DOCUMENTS.iter().position(|name| *name == change.file) else {
        return false;
    };
    new.iter()
        .filter(|edit| edit.file == change.file)
        .any(|edit| {
            if edit.heading == change.heading {
                return true;
            }
            [base, current].iter().any(|texts| {
                let headings = sections(texts[index].as_deref().unwrap_or_default());
                let older = headings
                    .iter()
                    .find(|section| section.heading == change.heading);
                let newer = headings
                    .iter()
                    .find(|section| section.heading == edit.heading);
                older.zip(newer).is_some_and(|(older, newer)| {
                    (change.action != "add" && older.start < newer.start && newer.start < older.end)
                        || (edit.action != "add"
                            && newer.start < older.start
                            && older.start < newer.end)
                })
            })
        })
}

/// Check `answer` (the parsed array) against `base`, within `budget` tokens
/// counted by `count`.
#[cfg(test)]
fn check_answer(
    answer: &[Value],
    base: &Texts,
    budget: u64,
    count: &dyn Fn(&str) -> u64,
) -> Checked {
    check_with_pending(answer, &[], base, budget, count)
}

pub(super) fn check_with_pending(
    answer: &[Value],
    pending: &[SectionChange],
    base: &Texts,
    budget: u64,
    count: &dyn Fn(&str) -> u64,
) -> Checked {
    let proposed: Vec<Proposed> = answer
        .iter()
        .map(|value| Proposed::of(value).unwrap_or_default())
        .chain(pending.iter().map(Proposed::from))
        .collect();
    let mut withheld = repeated_additions(&proposed, answer.len());
    for (position, value) in answer.iter().enumerate() {
        if !value.is_object() {
            withheld.insert(
                position,
                Kind::Unreadable.reason("the change is not a JSON object"),
            );
        }
    }
    let tokens_before = tokens(base, count);
    // Documents already over the budget may keep their size, or shrink.
    let limit = budget.max(tokens_before);
    loop {
        let Pass {
            kept,
            dropped,
            texts: results,
            grown,
        } = check_all(&proposed, answer.len(), base, &withheld, count);
        let tokens_after = tokens(&results, count);
        let latest_growth = grown.iter().rev().find(|(_, added)| *added > 0);
        match latest_growth {
            Some((position, _)) if tokens_after > limit => {
                let reason = if tokens_before > budget {
                    format!(
                        "the documents would hold {tokens_after} tokens, more than the {tokens_before} they hold now, which is already over their budget of {budget}"
                    )
                } else {
                    format!(
                        "the documents would hold {tokens_after} tokens, over their budget of {budget}"
                    )
                };
                withheld.insert(*position, Dropped::unclassified(reason));
            }
            _ => {
                let mut dropped = dropped;
                dropped.sort_by_key(|(position, _)| *position);
                return Checked {
                    kept,
                    dropped: dropped
                        .into_iter()
                        .map(|(position, mut change)| {
                            if position >= answer.len() {
                                change.reason = change
                                    .reason
                                    .map_text(|reason| format!("pending proposal: {reason}"));
                            }
                            change
                        })
                        .collect(),
                    results,
                    tokens_before,
                    tokens_after,
                };
            }
        }
    }
}

#[cfg(test)]
#[path = "edits_tests.rs"]
mod tests;
