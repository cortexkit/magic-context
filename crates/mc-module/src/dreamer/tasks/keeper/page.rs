//! Read every open proposal of a project, a page at a time.
//!
//! The daily list holds only as many proposals as fit in one notice's body,
//! and a night can make more than that. Its body therefore names the
//! `ctx_memory` call that lands here, and the agent reads the rest itself.

use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use super::gate::Kind;
use super::proposals::{self, Access, Answerable, Outdated, Policy, Proposal};
use super::{daily_list, session::display};

/// What `ctx_memory` `list` is given as its category to list proposals. A
/// pack may name a category `PROPOSALS`, and `list` ignores case, so a plain
/// `proposals` could mean that category. No category tag can hold a hyphen.
pub(crate) const CATEGORY: &str = "keeper-proposals";

const PAGE_PROPOSALS: usize = 40;
const PAGE_BYTES: usize = 24 * 1024;
/// Characters shown of each text of a proposal. Every text at this length,
/// at four bytes a character, still leaves one proposal well below
/// [`PAGE_BYTES`], so a page always has room for its first proposal.
const TEXT_CHARS: usize = 800;

/// The call that reads the first page.
pub(super) fn read_call() -> Value {
    json!({"action": "list", "content": "", "category": CATEGORY, "ids": []})
}

fn next_call(offset: usize) -> Value {
    let mut call = read_call();
    call["offset"] = json!(offset);
    call
}

struct Open {
    proposal: Proposal,
    checked: Answerable,
    reviewed: Option<String>,
}

/// The page of open proposals that starts at `offset`. The proposals on it
/// count as listed today. When another process is writing, the page is read
/// all the same and only that bookkeeping is left out.
pub(crate) fn read(
    conn: &mut Connection,
    project: &str,
    offset: usize,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> Result<String, String> {
    match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => return page(tx, project, offset, policy, access, true),
        Err(error) if busy(&error) => {}
        Err(error) => return Err(display(error)),
    }
    let tx = conn.transaction().map_err(display)?;
    page(tx, project, offset, policy, access, false)
}

fn busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// The proposals an answer could act on: newest review first, inside one
/// review date the most confident first.
fn open(
    tx: &Transaction<'_>,
    project: &str,
    policy: &Policy<'_>,
    access: Access<'_>,
) -> rusqlite::Result<Vec<Open>> {
    // The proposal's row has no date; its list item has the pass it is from.
    let mut reviewed = tx.prepare_cached(
        "SELECT i.pass_date FROM keeper_list_item_memories m JOIN keeper_list_items i USING(item_id)
          WHERE m.memory_id=?1 AND i.project_id=?2 AND i.kind='proposal'
            AND json_extract(i.payload_json,'$.proposal_id')=?3
          ORDER BY i.item_id LIMIT 1",
    )?;
    let mut open = Vec::new();
    for proposal in proposals::all_open(tx, project, access.reader)? {
        let Ok(checked) = proposals::answerable(tx, project, &proposal, policy.now, access)? else {
            continue;
        };
        let reviewed = reviewed
            .query_row(
                rusqlite::params![proposal.memory, project, proposal.number],
                |row| row.get(0),
            )
            .optional()?;
        open.push(Open {
            proposal,
            checked,
            reviewed,
        });
    }
    open.sort_by(|a, b| {
        let key = |open: &Open| (open.reviewed.clone(), open.checked.verdict.confidence);
        key(b)
            .cmp(&key(a))
            .then_with(|| a.proposal.number.cmp(&b.proposal.number))
    });
    Ok(open)
}

fn page(
    tx: Transaction<'_>,
    project: &str,
    offset: usize,
    policy: &Policy<'_>,
    access: Access<'_>,
    writes: bool,
) -> Result<String, String> {
    let open = open(&tx, project, policy, access).map_err(display)?;
    let mut total = open.len();
    let mut shown: Vec<&Open> = Vec::new();
    // Positions this page passed over because their proposal is outdated but
    // could not be closed. The next page must count them, or it would show
    // proposals of this page again.
    let mut passed = Vec::new();
    let mut bytes = 0;
    // Look at the files behind a proposal only when it is about to be shown:
    // reading them for the whole backlog would hold the store for too long.
    for next in open.iter().skip(offset) {
        if shown.len() == PAGE_PROPOSALS || bytes > PAGE_BYTES {
            break;
        }
        if let Some(outdated) = outdated(&next.checked, policy) {
            total -= 1;
            if writes {
                proposals::supersede(&tx, &next.proposal, outdated)?;
            } else {
                passed.push(shown.len());
            }
            continue;
        }
        bytes += describe(next).len();
        shown.push(next);
    }
    let text = loop {
        let left_over = passed.iter().filter(|at| **at <= shown.len()).count();
        let text = render(&shown, offset, left_over, total);
        if shown.len() <= 1 || (text.len() <= PAGE_BYTES && crate::tool_output::fits(&text)) {
            break text;
        }
        shown.pop();
    };
    if writes {
        let numbers: Vec<i64> = shown.iter().map(|open| open.proposal.number).collect();
        if !numbers.is_empty() {
            daily_list::mark_read(&tx, project, &numbers, policy.today).map_err(display)?;
        }
        match tx.commit() {
            Err(error) if !busy(&error) => return Err(display(error)),
            _ => {}
        }
    }
    Ok(text)
}

/// Whether the proposal can no longer be accepted. `accept` closes a proposal
/// when the project's branches can't be read, because it can't prove the
/// evidence still holds. A page only shows it: otherwise one failed look at
/// the repository would close a whole page of proposals nobody answered.
fn outdated(checked: &Answerable, policy: &Policy<'_>) -> Option<Outdated> {
    checked
        .outdated(policy)
        .filter(|why| *why != Outdated::WatchedFile || policy.lines.is_some())
}

fn render(shown: &[&Open], offset: usize, passed: usize, total: usize) -> String {
    if total == 0 {
        return "This project has no open keeper proposals.".into();
    }
    let waiting = if total == 1 {
        "1 open keeper proposal".to_owned()
    } else {
        format!("{total} open keeper proposals")
    };
    if shown.is_empty() {
        return format!(
            "This project has {waiting}, but none at offset {offset}. Read from the start: {}",
            read_call()
        );
    }
    let end = offset + shown.len();
    let mut lines = vec![
        format!(
            "{waiting} in this project. Showing {}–{end}, newest review first.",
            offset + 1
        ),
        format!(
            "Accept one: {}. For rewrite and shorten, and for a merge with a new text, content may hold your own text instead.",
            answer("accept")
        ),
        format!("Decline one: {}", answer("keep")),
        "[+N characters] marks a text that was cut; ctx_memory get with the memory's id shows all of it."
            .to_owned(),
    ];
    if end < total {
        lines.push(format!(
            "Next page, if you answered nothing since this one: {}",
            next_call(end + passed)
        ));
        lines.push(
            "After answering, read from offset 0 again: answered proposals leave this list, so a later offset would skip some. The ones you left open show again."
                .to_owned(),
        );
    } else {
        lines.push("This is the last page.".to_owned());
    }
    let mut date = None;
    for open in shown {
        if date != Some(&open.reviewed) {
            date = Some(&open.reviewed);
            lines.push(match &open.reviewed {
                Some(date) => format!("\nReviewed on {date}:"),
                None => "\nReviewed on an unknown date:".to_owned(),
            });
        }
        lines.push(describe(open));
    }
    lines.join("\n")
}

/// The call that answers a proposal, with names in place of its two ids.
fn answer(action: &str) -> String {
    format!(r#"{{"action":"{action}","content":"","category":"","ids":[memory, proposal]}}"#)
}

fn describe(open: &Open) -> String {
    let verdict = &open.checked.verdict;
    let source = &open.checked.source.memory;
    let mut lines = vec![
        format!(
            "ids [{}, {}]: {}, confidence {}, {}",
            source.id,
            open.proposal.number,
            verdict.kind.name(),
            verdict.confidence,
            source.category
        ),
        format!("  note: {}", cut(&verdict.note)),
        format!("  memory: {}", cut(&source.content)),
    ];
    if let Some(survivor) = &open.checked.survivor {
        lines.push(format!(
            "  merge into {}: {}",
            survivor.memory.id,
            cut(&survivor.memory.content)
        ));
    }
    if let Some(text) = &verdict.new_text {
        lines.push(match verdict.into {
            Some(id) => format!("  new text of {id}: {}", cut(text)),
            None => format!("  new text: {}", cut(text)),
        });
    }
    if let Some(until) = &verdict.until {
        lines.push(format!("  ends when: {}", cut(until)));
    }
    if let Some(date) = verdict.until_date {
        lines.push(format!("  end date: {date}"));
    }
    if verdict.kind == Kind::Retire {
        lines.push(format!("  reasons: {}", cut(&reasons(&open.proposal))));
    }
    lines.join("\n")
}

/// Why the keeper would retire the memory: its proof and what each piece of
/// evidence shows.
fn reasons(proposal: &Proposal) -> String {
    let stored = [&proposal.evidence, &proposal.payload]
        .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or_default());
    let field = |name: &str| {
        stored
            .iter()
            .map(|source| &source[name])
            .find(|value| !value.is_null())
    };
    let word = |value: &Value| value.as_str().map(str::to_owned);
    let mut parts: Vec<String> = ["proof", "reasoning"]
        .iter()
        .filter_map(|name| word(field(name)?))
        .collect();
    for entry in field("evidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let named: Vec<String> = ["kind", "ref"]
            .iter()
            .filter_map(|name| word(&entry[*name]))
            .collect();
        parts.push(match word(&entry["shows"]) {
            Some(shows) => format!("{}: {shows}", named.join(" ")),
            None => named.join(" "),
        });
    }
    if parts.is_empty() {
        return "none recorded".into();
    }
    parts.join("; ")
}

/// A text on one line, cut to its first [`TEXT_CHARS`] characters.
fn cut(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((end, _)) = text.char_indices().nth(TEXT_CHARS) else {
        return text;
    };
    format!(
        "{}… [+{} characters]",
        &text[..end],
        text[end..].chars().count()
    )
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
