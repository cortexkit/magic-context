//! `ctx_memory` `list`: every live memory the session may see at one level,
//! a page at a time. Unlike `ctx_search`, which leaves out what the prompt's
//! memory block already shows, a list counts and shows every such memory, so
//! an agent cleaning up memories can enumerate all of them.
//!
//! The rows are the ones the session's other memory reads may see: owned by
//! the level's owner (the project, the workspace, the person's own global
//! memories, or a workspace head's own agent memories), live (active or
//! permanent, not expired), and visible to the session's memory profile
//! (its categories and the private-memory rule, `mc_memory_visible`).

use rusqlite::{params, Connection};
use serde_json::Value;

use super::{text, utc_date, Level};
use crate::memory_writes::{self, Writer};

#[cfg(test)]
use super::{DisplayRow, ItemObservation, MemoryAction, MemoryRowKind, Page};

/// Rows on one page.
pub(super) const PAGE: usize = 100;
/// Characters of a memory's text a row shows.
const PREVIEW_CHARS: usize = 200;

/// The rows a list may show: the level's owner, live, and visible to the
/// reader. `?1` level, `?2` owner, `?3` now, `?4` the reader, `?5` the
/// category tag or NULL for every category.
const LISTED: &str = "FROM memories
     WHERE level = ?1 AND owner_id = ?2
       AND COALESCE(status, 'active') IN ('active', 'permanent')
       AND (expires_at IS NULL OR expires_at > ?3)
       AND mc_memory_visible(category, sensitive, ?4)
       AND (?5 IS NULL OR origin_category = ?5 COLLATE NOCASE)";

struct Row {
    id: i64,
    category: String,
    importance: Option<i64>,
    created_at: i64,
    content: String,
    #[cfg(test)]
    category_id: String,
}

/// `offset` as a row number: absent means the first row.
fn offset(input: &Value) -> Result<usize, String> {
    let refused = || "Error: 'offset' must be a non-negative integer when action is 'list'.";
    match input.get("offset") {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_u64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|n| *n >= 0.0 && n.fract() == 0.0 && *n < u64::MAX as f64)
                    .map(|n| n as u64)
            })
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| refused().to_owned()),
    }
}

/// The level and owner whose memories a list reads, and the level's name
/// for the reply's first line.
fn owner(who: &Writer, level: Level) -> Result<(&'static str, String), String> {
    Ok(match level {
        Level::Agent => ("agent", who.own_agent().unwrap_or_default().to_owned()),
        Level::Project => ("project", who.project.to_owned()),
        Level::Workspace => (
            "workspace",
            who.workspace()
                .ok_or("Error: This session's project is in no workspace; there are no workspace memories to list.")?
                .to_owned(),
        ),
        // The person's own profile: the global memories the head shows.
        Level::Global => ("global", "self".to_owned()),
    })
}

/// A memory's text as one row shows it: on one line, cut to its first
/// [`PREVIEW_CHARS`] characters.
fn preview(content: &str) -> String {
    let one_line: String = content
        .replace("\r\n", " ")
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= PREVIEW_CHARS {
        return one_line;
    }
    let mut cut: String = one_line.chars().take(PREVIEW_CHARS).collect();
    cut.push('…');
    cut
}

fn line(row: &Row) -> String {
    format!(
        "{} | {} | {} | {} | {}",
        row.id,
        row.category,
        row.importance
            .map_or_else(|| "-".to_owned(), |importance| importance.to_string()),
        utc_date(row.created_at),
        preview(&row.content)
    )
}

/// One page of the memories `who` may see at the call's level.
pub(super) fn list(
    conn: &mut Connection,
    who: &Writer,
    input: &Value,
    reader: &crate::memory_profile::visibility::Reader,
    #[cfg(test)] observed: Option<&mut Option<ItemObservation>>,
) -> Result<String, String> {
    let store = |error: rusqlite::Error| error.to_string();
    let level = super::level(input, who)?;
    let (level_name, owner) = owner(who, level)?;
    let category = text(input, "category");
    let start = offset(input)?;
    let now = memory_writes::now_ms();
    // Count and page from one snapshot, so the total matches the rows.
    let tx = conn.transaction().map_err(store)?;
    let total: i64 = tx
        .query_row(
            &format!("SELECT COUNT(*) {LISTED}"),
            params![level_name, owner, now, reader.sql_arg(), category],
            |row| row.get(0),
        )
        .map_err(store)?;
    #[cfg(test)]
    let category_column = ", category";
    #[cfg(not(test))]
    let category_column = "";
    let rows = tx
        .prepare(&format!(
            "SELECT id, origin_category, importance, created_at, content{category_column} {LISTED}
              ORDER BY id LIMIT ?6 OFFSET ?7"
        ))
        .and_then(|mut statement| {
            statement
                .query_map(
                    params![
                        level_name,
                        owner,
                        now,
                        reader.sql_arg(),
                        category,
                        PAGE as i64,
                        i64::try_from(start).unwrap_or(i64::MAX)
                    ],
                    |row| {
                        Ok(Row {
                            id: row.get(0)?,
                            category: row.get(1)?,
                            importance: row.get(2)?,
                            created_at: row.get(3)?,
                            content: row.get(4)?,
                            #[cfg(test)]
                            category_id: row.get(5)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(store)?;
    tx.commit().map_err(store)?;
    let total = usize::try_from(total).unwrap_or_default();
    let heading = format!(
        "Memories at {level_name} level, category {}: {total} active.",
        category.unwrap_or("all")
    );
    if rows.is_empty() {
        #[cfg(test)]
        if let Some(observed) = observed {
            *observed = Some(ItemObservation::Memory(MemoryAction::List, Page::read()));
        }
        return Ok(format!("{heading}\nNo memories at this offset."));
    }
    let lines: Vec<String> = rows.iter().map(line).collect();
    // A page of long multi-byte texts can pass the tool-result limit; show
    // fewer rows then, and let the next page's offset start after the last
    // row shown, so nothing is skipped.
    let mut shown = lines.len();
    loop {
        let _lead = format!("{heading} Showing {}–{}.\n", start + 1, start + shown);
        let reply = page(&_lead, &lines[..shown], start, total);
        if shown == 1 || crate::tool_output::fits(&reply) {
            #[cfg(test)]
            if let Some(observed) = observed {
                let mut facts = Page::read();
                let mut start = _lead.len();
                let readable = match level {
                    Level::Project => who.own_agent().is_none(),
                    Level::Agent | Level::Workspace => true,
                    Level::Global => false,
                };
                for (row, line) in rows.iter().zip(&lines).take(shown) {
                    let span = start..start + line.len();
                    start = span.end + 1;
                    facts.push(
                        span,
                        row.id,
                        DisplayRow::new(MemoryRowKind::Ordinary, &row.category_id, level_name),
                        readable,
                    );
                }
                let (reply, omitted) = crate::tool_output::bounded_with_cut(reply);
                facts.retain_reply(omitted.as_ref());
                *observed = Some(ItemObservation::Memory(MemoryAction::List, facts));
                return Ok(reply);
            }
            return Ok(crate::tool_output::bounded(reply));
        }
        shown -= 1;
    }
}

fn page(lead: &str, lines: &[String], start: usize, total: usize) -> String {
    let end = start + lines.len();
    let mut reply = format!("{lead}{}", lines.join("\n"));
    if end < total {
        reply.push_str(&format!("\nNext page: offset={end}."));
    }
    reply
}
