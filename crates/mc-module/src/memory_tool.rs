//! `ctx_memory`: the agent saves, changes and reads the memories of its
//! project and of its project's workspace. The argument rules and replies
//! began as the TypeScript tool's (`packages/plugin/src/tools/ctx-memory`);
//! the `level` argument and its replies are the module's own. The writes go
//! through [`crate::memory_writes`].
//!
//! A write goes to the session's project unless `level` names another
//! level. `workspace` files it for every project in the session's workspace,
//! when the session's memory profile allows the category there. `global`
//! saves no memory: global memories have one writer, the review that keeps
//! the user profile, so the fact is passed to that review as an observation.
//! Update, archive, merge and get take ids of the project's memories and of
//! the workspace's; any other memory is not the session's to read or change.
//! Restore is only for the project's own archived memories. List pages
//! through every live memory the session may see at one level, or, given the
//! category `keeper-proposals`, through the project's open keeper proposals.

use rusqlite::{Connection, Transaction};
use serde_json::Value;

use crate::app_read::Change;
use crate::context_db::WriteBegin;
use crate::dreamer::tasks::keeper::{page, proposals, until};
use crate::memory_categories::Categories;
use crate::memory_dates;
use crate::memory_writes::{self, MutationError, Operation, Refused, SaveLevel, Writer};
use crate::moved_numbers::{self, Resolved};
use crate::tool_write;

const GET_MAX_IDS: usize = 20;

/// Why a global write saves nothing and a global memory can't be changed
/// here; both replies say it.
const GLOBAL_NOTE: &str =
    "global memories are written only by the review that keeps the user profile";

/// Where a write goes, as its `level` argument names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Project,
    Workspace,
    Global,
    Agent,
}

/// A write's level: the project when the argument is absent or empty.
fn level(input: &Value, who: &Writer) -> Result<Level, String> {
    match text(input, "level") {
        None if who.own_agent().is_some() => Ok(Level::Agent),
        Some("project") if who.own_agent().is_some() => Err(
            "Error: A workspace head has no project; omit the level to save its own memory.".into(),
        ),
        None | Some("project") => Ok(Level::Project),
        Some("workspace") => Ok(Level::Workspace),
        Some("global") => Ok(Level::Global),
        Some(other) => Err(format!(
            "Error: Unknown memory level '{other}'. Use project, workspace or global."
        )),
    }
}

/// The refusal for a session whose memory profile was not chosen: it has no
/// categories of its own to write under, and its memories are never filed
/// under another profile's. `outcome` says what did not happen.
fn no_profile(reason: &str, outcome: &str) -> String {
    format!("Error: {reason}; {outcome}.")
}

/// The refusal for a category the session's profile does not have at this
/// level. It names the ones it has, so the agent can pick one. `outcome`
/// says what did not happen ("memory was not saved").
fn unknown_category(
    categories: &Categories,
    category: &str,
    level: Level,
    outcome: &str,
) -> String {
    let valid: Vec<&str> = match level {
        // A global write is an observation for the user-profile review,
        // which also keeps the profile's categories about the user.
        Level::Global => categories.all().map(|c| c.tag.as_str()).collect(),
        _ => categories.facts().map(|c| c.tag.as_str()).collect(),
    };
    format!(
        "Error: \"{category}\" is not one of this project's memory categories ({}); {outcome}.",
        valid.join(", ")
    )
}

/// Whether a write at `level` may name `category`.
fn known_category(categories: &Categories, category: &str, level: Level) -> bool {
    match level {
        Level::Global => categories.get(category).is_some(),
        _ => categories.fact(category).is_some(),
    }
}

/// The apps' reload hint for the memories of `memory`'s owner.
fn owner_changed(memory: &memory_writes::MemoryRow) -> Change {
    Change::Memories {
        level: memory.level.clone(),
        owner: memory.owner_id.clone(),
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `ids`, when every entry is an integer.
fn ids(input: &Value) -> Option<Vec<i64>> {
    input
        .get("ids")?
        .as_array()?
        .iter()
        .map(|id| {
            id.as_i64()
                .or_else(|| id.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
        })
        .collect()
}

fn inactive(id: i64, verb: &str) -> String {
    format!("Error: Memory with ID {id} is archived or superseded; restore it before {verb}.")
}

fn utc_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// A memory's verification as the `get` table shows it. A confirmation that
/// kept no cited lines (every one recorded before verify required them)
/// shows as `unverified`, as the dreamer's verify treats it.
fn shown_verification(memory: &memory_writes::MemoryRow) -> String {
    if memory.verification_status == "verified"
        && !crate::dreamer::tasks::verify::spans::cites_its_confirmation(
            memory.metadata_json.as_deref(),
        )
    {
        return "unverified".into();
    }
    memory.verification_status.clone()
}

fn format_list(
    conn: &Connection,
    memories: &[memory_writes::MemoryRow],
) -> rusqlite::Result<String> {
    if memories.is_empty() {
        return Ok("No active memories found.".into());
    }
    let dates = memory_dates::read(conn, memories.iter().map(|m| m.id))?;
    let rows: Vec<[String; 7]> = memories
        .iter()
        .map(|memory| {
            let dates = dates
                .get(&memory.id)
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            Ok([
                memory.id.to_string(),
                memory.category.clone(),
                memory.status.clone(),
                shown_verification(memory),
                utc_date(dates.created_at),
                dates.text_changed_at.map_or_else(|| "-".into(), utc_date),
                until::append(
                    memory.content.as_str(),
                    until::condition(memory.metadata_json.as_deref()).as_deref(),
                )
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            ])
        })
        .collect::<rusqlite::Result<_>>()?;
    let headers = [
        "ID", "CATEGORY", "STATUS", "VERIFY", "CREATED", "CHANGED", "CONTENT",
    ]
    .map(str::to_owned);
    let content_col = headers.len() - 1;
    let widths: Vec<usize> = (0..content_col)
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain([headers[column].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let format_row = |row: &[String; 7]| {
        let mut cells: Vec<String> = (0..content_col)
            .map(|column| format!("{:<width$}", row[column], width = widths[column]))
            .collect();
        cells.push(row[content_col].clone());
        cells.join(" | ")
    };
    let all_active = memories.iter().all(|memory| memory.status == "active");
    let mut lines = vec![
        format!(
            "Found {} {}{}:",
            rows.len(),
            if all_active { "active " } else { "" },
            if rows.len() == 1 {
                "memory"
            } else {
                "memories"
            }
        ),
        String::new(),
        format_row(&headers),
        widths
            .iter()
            .map(|width| "-".repeat(*width))
            .chain(["-------".to_owned()])
            .collect::<Vec<_>>()
            .join("-+-"),
    ];
    lines.extend(rows.iter().map(format_row));
    Ok(lines.join("\n"))
}

/// One `ctx_memory` call's reply, and the owners whose memories or pending
/// observations it may have changed, for the apps' reload hints.
#[derive(Debug)]
pub(crate) struct Reply {
    pub text: String,
    pub changed: Vec<Change>,
    pub saved: bool,
}

impl Reply {
    fn read(text: String) -> Self {
        Self {
            text,
            changed: Vec::new(),
            saved: false,
        }
    }
}

/// The memories the numbers of a call name, found in the write transaction
/// that will change them, so that a memory arriving in between can't change
/// what a number means. A number that could be two memories changes nothing:
/// the call is refused with both texts.
fn named<'a>(
    conn: &'a mut Connection,
    begin: WriteBegin,
    who: &Writer,
    reader: &crate::memory_profile::visibility::Reader,
    ids: Vec<i64>,
) -> Result<(Transaction<'a>, Resolved), tool_write::Error> {
    let store = |error: rusqlite::Error| error.to_string();
    let tx = begin.immediate(conn)?;
    let Some(old) = moved_numbers::load(&tx, who.harness, who.session).map_err(store)? else {
        return Ok((tx, Resolved::as_named(ids)));
    };
    let resolved = moved_numbers::memories(&tx, &old, who, reader, &ids).map_err(store)?;
    let shown = match &resolved {
        Ok(resolved) => &resolved.ids,
        Err(refusal) => &refusal.shown,
    };
    moved_numbers::shown(&tx, who.harness, who.session, shown, &[]).map_err(store)?;
    match resolved {
        Ok(resolved) => Ok((tx, resolved)),
        Err(refusal) => {
            tx.commit().map_err(store)?;
            Err(refusal.text.into())
        }
    }
}

/// `answer`, saying which memories its call named by a number from before
/// the chat moved here.
fn say_renamed<T>(
    renamed: &[(i64, i64)],
    answer: Result<T, String>,
    text: impl FnOnce(&mut T) -> &mut String,
) -> Result<T, String> {
    if renamed.is_empty() {
        return answer;
    }
    let sentence = moved_numbers::renamed(renamed, moved_numbers::MEMORY);
    match answer {
        Ok(mut answer) => {
            let text = text(&mut answer);
            text.push(' ');
            text.push_str(&sentence);
            Ok(answer)
        }
        Err(error) => Err(format!("{error} {sentence}")),
    }
}

/// Run one `ctx_memory` call.
pub fn run(conn: &mut Connection, who: &Writer, input: &Value) -> Result<String, String> {
    call(conn, who, input, None).map(|reply| reply.text)
}

/// Run one `ctx_memory` call. `ordinal` is the newest message the session
/// had seen when the agent called the tool: a fact passed to the user-profile
/// review names it as its source.
pub(crate) fn call(
    conn: &mut Connection,
    who: &Writer,
    input: &Value,
    ordinal: Option<u64>,
) -> Result<Reply, String> {
    call_with_keeper(conn, who, input, ordinal, &Default::default(), None)
}

pub(crate) fn action(input: &Value) -> &str {
    input.get("action").and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn writes(input: &Value) -> bool {
    matches!(
        action(input),
        "write" | "update" | "archive" | "merge" | "restore" | "accept" | "keep"
    )
}

/// Whether the call lists the project's open keeper proposals, not memories.
fn lists_proposals(input: &Value) -> bool {
    action(input) == "list"
        && text(input, "category").is_some_and(|name| name.eq_ignore_ascii_case(page::CATEGORY))
}

/// Whether the call reads or answers keeper proposals, which only the
/// computer that runs the project's keeper has.
pub(crate) fn uses_keeper(input: &Value) -> bool {
    matches!(action(input), "accept" | "keep") || lists_proposals(input)
}

/// Whether the call declines a keeper proposal. It names the proposal; without
/// one, `keep` is a verdict on the memory itself.
pub(crate) fn declines_proposal(input: &Value) -> bool {
    action(input) == "keep" && keeper_ids(input).is_some_and(|ids| ids.len() == 2)
}

/// Whether the call compares the files behind a proposal with the project's
/// worktrees.
pub(crate) fn checks_keeper_files(input: &Value) -> bool {
    action(input) == "accept" || lists_proposals(input)
}

/// What every call on keeper proposals needs. `outcome` says what a refused
/// call did not do.
fn keeper_access<'a>(
    who: &'a Writer,
    reader: &'a crate::memory_profile::visibility::Reader,
    keeper: Option<&'a proposals::Policy<'a>>,
    outcome: &str,
) -> Result<(&'a proposals::Policy<'a>, proposals::Access<'a>), String> {
    if who.project.is_empty() || crate::memory_levels::is_reserved_project_key(who.project) {
        return Err("Error: This session has no keeper project.".into());
    }
    let categories = who.categories();
    if let Some(reason) = categories.refused() {
        return Err(no_profile(reason, outcome));
    }
    let keeper = keeper.ok_or(proposals::OTHER_COMPUTER)?;
    Ok((keeper, proposals::Access { reader, categories }))
}

pub(crate) fn call_with_keeper(
    mut store: impl page::Store,
    who: &Writer,
    input: &Value,
    ordinal: Option<u64>,
    reader: &crate::memory_profile::visibility::Reader,
    keeper: Option<&proposals::Policy<'_>>,
) -> Result<Reply, String> {
    if lists_proposals(input) {
        let (keeper, access) = keeper_access(who, reader, keeper, "no proposals were listed")?;
        let offset = list::offset(input)?;
        let (text, shown) = page::read(&mut store, who.project, offset, keeper, access)?;
        store.with(|conn| show(conn, who, &shown));
        return Ok(Reply::read(text));
    }
    store
        .with(|conn| call_on(conn, WriteBegin::Wait, who, input, ordinal, reader, keeper))
        .map_err(tool_write::Error::text)
}

pub(crate) fn try_write(
    conn: &mut Connection,
    who: &Writer,
    input: &Value,
    ordinal: Option<u64>,
    reader: &crate::memory_profile::visibility::Reader,
    keeper: Option<&proposals::Policy<'_>>,
) -> Result<Reply, tool_write::Error> {
    debug_assert!(writes(input));
    call_on(conn, WriteBegin::Try, who, input, ordinal, reader, keeper)
}

/// The answer shows these memories, each with its number and its text.
fn show(conn: &Connection, who: &Writer, memories: &[i64]) {
    moved_numbers::shown_in_answer(conn, who.harness, who.session, memories, &[]);
}

/// Each writing arm starts at most one transaction for the requested change.
/// A busy BEGIN can't come from receipt reads or moved-number accounting.
fn call_on(
    conn: &mut Connection,
    begin: WriteBegin,
    who: &Writer,
    input: &Value,
    ordinal: Option<u64>,
    reader: &crate::memory_profile::visibility::Reader,
    keeper: Option<&proposals::Policy<'_>>,
) -> Result<Reply, tool_write::Error> {
    let store = |error: rusqlite::Error| error.to_string();
    let action = action(input);
    match action {
        "write" => {
            let content = text(input, "content")
                .ok_or("Error: 'content' is required when action is 'write'.")?;
            let category = text(input, "category")
                .ok_or("Error: 'category' is required when action is 'write'.")?;
            let level = level(input, who)?;
            let categories = who.categories();
            if let Some(reason) = categories.refused() {
                return Err(no_profile(reason, "memory was not saved").into());
            }
            if !known_category(categories, category, level) {
                return Err(
                    unknown_category(categories, category, level, "memory was not saved").into(),
                );
            }
            match level {
                Level::Project | Level::Agent => {
                    let (save_level, changed) = match who.own_agent() {
                        Some(agent) => (
                            SaveLevel::Agent,
                            Change::Memories {
                                level: "agent".into(),
                                owner: agent.into(),
                            },
                        ),
                        None => (SaveLevel::Project, Change::project_memories(who.project)),
                    };
                    let receipt = memory_writes::save_in_as(
                        begin.immediate(conn)?,
                        who,
                        save_level,
                        category,
                        content,
                        Some(reader),
                    )
                    .map_err(store)?;
                    Ok(Reply {
                        text: saved(conn, who, &receipt, category, level),
                        changed: vec![changed],
                        saved: receipt.applied,
                    })
                }
                Level::Workspace => write_workspace(conn, begin, who, category, content, reader),
                Level::Global => {
                    if who
                        .authority
                        .is_some_and(|authority| !authority.may_observe())
                    {
                        return Err(
                            "Error: It is not known yet which memory pack this project uses, so nothing about the person can be saved; memory was not saved. Try again in a minute."
                                .into(),
                        );
                    }
                    let tx = begin.immediate(conn)?;
                    let named = mc_db::shared_changes::name_agent(&tx)?;
                    memory_writes::observe(&tx, who, category, content, ordinal)?;
                    mc_db::shared_changes::commit_agent(tx, named)?;
                    // The apps' global page counts the review's pending
                    // observations, so its reload hint covers this one.
                    Ok(Reply {
                        text: format!(
                            "Not saved as a memory: {GLOBAL_NOTE}. The fact was passed to that review."
                        ),
                        changed: vec![Change::global_memories()],
                        saved: true,
                    })
                }
            }
        }
        "get" => {
            let requested = ids(input).filter(|ids| !ids.is_empty()).ok_or(
                "Error: 'ids' must contain at least one integer memory ID when action is 'get'.",
            )?;
            if requested.len() > GET_MAX_IDS {
                return Err(format!(
                    "Error: 'ids' must contain at most {GET_MAX_IDS} memory IDs when action is 'get' (got {}).",
                    requested.len()
                ).into());
            }
            // Read the text and any open keeper proposals from the same snapshot.
            let tx = conn.transaction().map_err(store)?;
            let old = moved_numbers::load(&tx, who.harness, who.session).map_err(store)?;
            // What a number meant before the chat moved here, one per line.
            let mut before = Vec::new();
            let mut named = Vec::new();
            for id in requested {
                match &old {
                    None => named.push(id),
                    Some(old) => {
                        let (rows, sentence) =
                            moved_numbers::memory_read(&tx, old, who, reader, id).map_err(store)?;
                        named.extend(rows);
                        before.extend(sentence.filter(|sentence| !before.contains(sentence)));
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            let mut found = Vec::new();
            let mut missing = Vec::new();
            for id in named.into_iter().filter(|id| seen.insert(*id)) {
                match memory_writes::get_agent_memory(&tx, id, reader).map_err(store)? {
                    Some(memory) if who.owns(&memory) => found.push(memory),
                    _ => missing.push(format!(
                        "id {id}: not found or not visible from this project"
                    )),
                }
            }
            // One table for every memory found, in the order asked, so the
            // count line and the header appear once and not once per id.
            // Ids that gave nothing follow the table, one per line.
            let mut parts = Vec::new();
            if !found.is_empty() {
                parts.push(format_list(&tx, &found).map_err(store)?);
                for memory in found
                    .iter()
                    .filter(|memory| memory.is_project_owned_by(who.project))
                {
                    if let Some(proposal) =
                        proposals::describe_open(&tx, who.project, memory.id, reader)?
                    {
                        parts.push(proposal);
                    }
                }
            }
            tx.commit().map_err(store)?;
            if !missing.is_empty() {
                parts.push(missing.join("\n"));
            }
            if !before.is_empty() {
                parts.push(before.join("\n"));
            }
            let answer = parts.join("\n\n");
            // An answer cut off at the size limit may lack some of the texts.
            if old.is_some() && crate::tool_output::fits(&answer) {
                let shown: Vec<i64> = found.iter().map(|memory| memory.id).collect();
                show(conn, who, &shown);
            }
            Ok(Reply::read(crate::tool_output::read_preview(answer, "")))
        }
        "list" => Ok(Reply::read(list::list(conn, who, input, reader)?)),
        "update" | "archive" | "merge" => mutate(conn, begin, who, action, input, reader),
        "restore" => {
            let requested = keeper_ids(input).unwrap_or_default();
            let (id, revision) = match requested.as_slice() {
                [id] => (*id, None),
                [id, revision] => (*id, Some(*revision)),
                _ => return Err("Error: 'ids' must contain a positive integer memory ID and optionally its positive integer archived revision when action is 'restore'.".into()),
            };
            let (tx, resolved) = named(conn, begin, who, reader, vec![id])?;
            let id = resolved.ids[0];
            let restored = memory_writes::restore::restore(tx, who.project, id, revision, reader);
            Ok(say_renamed(
                &resolved.renamed,
                restored.map(|()| Reply {
                    text: format!("Restored memory [ID: {id}]."),
                    changed: vec![Change::project_memories(who.project)],
                    saved: true,
                }),
                |reply| &mut reply.text,
            )?)
        }
        "accept" | "keep" => {
            let (keeper, access) = keeper_access(who, reader, keeper, "nothing was changed")?;
            let requested = keeper_ids(input).unwrap_or_default();
            let (memory, proposal, content) = match (action, requested.as_slice()) {
                ("accept", [memory, proposal]) => {
                    let content = input.get("content").and_then(Value::as_str).ok_or(
                        "Error: 'content' must be a string when action is 'accept'.",
                    )?;
                    (*memory, Some(*proposal), content)
                }
                ("keep", [memory, proposal]) => (*memory, Some(*proposal), ""),
                ("keep", [memory]) => (*memory, None, ""),
                ("accept", _) => return Err("Error: 'ids' must contain a positive integer memory ID followed by its positive integer proposal number when action is 'accept'.".into()),
                _ => return Err("Error: 'ids' must contain a positive integer memory ID and optionally its positive integer proposal number when action is 'keep'.".into()),
            };
            let (tx, resolved) = named(conn, begin, who, reader, vec![memory])?;
            let memory = resolved.ids[0];
            let reply = match proposal {
                Some(proposal) if action == "accept" => {
                    proposals::accept(tx, who.project, memory, proposal, content, keeper, access)
                }
                _ => proposals::keep(tx, who.project, memory, proposal, keeper, access),
            };
            Ok(say_renamed(
                &resolved.renamed,
                reply.map(|text| Reply {
                    text,
                    changed: vec![Change::project_memories(who.project)],
                    saved: true,
                }),
                |reply| &mut reply.text,
            )?)
        }
        other => Err(format!("Error: Action '{other}' is not allowed in this context.").into()),
    }
}

fn keeper_ids(input: &Value) -> Option<Vec<i64>> {
    input
        .get("ids")?
        .as_array()?
        .iter()
        .map(|value| {
            value.as_i64().filter(|n| *n > 0).or_else(|| {
                let n = value.as_f64()?;
                // A float at the rounded i64::MAX boundary would saturate on cast.
                (n > 0.0 && n < i64::MAX as f64 && n.fract() == 0.0).then_some(n as i64)
            })
        })
        .collect()
}

/// A save's reply. A workspace memory says so; a project memory's reply is
/// the one the tool always gave.
fn saved(
    conn: &Connection,
    who: &Writer,
    receipt: &memory_writes::Receipt,
    category: &str,
    level: Level,
) -> String {
    if receipt.applied {
        show(conn, who, receipt.memory_id.as_slice());
    }
    let (exists, saved) = match level {
        Level::Workspace => ("Workspace memory already exists", "Saved workspace memory"),
        _ => ("Memory already exists", "Saved memory"),
    };
    match (receipt.applied, receipt.inserted, receipt.memory_id) {
        (false, _, _) => format!("{}: memory was not saved.", receipt.reason),
        (true, false, Some(id)) => {
            format!("{exists} [ID: {id}] in {category} (seen count incremented).")
        }
        (true, _, id) => format!("{saved} [ID: {}] in {category}.", id.unwrap_or_default()),
    }
}

/// Whether the session's memory profile lets a memory under `category` (a
/// tag) be filed at the workspace level: its categories' fact category of
/// that tag allows it.
fn workspace_allows(who: &Writer, category: &str) -> bool {
    who.authority.is_some_and(|authority| {
        crate::memory_levels::new_row_id(category, Some(authority))
            .is_some_and(|category_id| authority.allows(category_id, "workspace"))
    })
}

fn not_allowed_at_workspace(category: &str) -> String {
    format!("Error: This session's memory profile does not allow {category} memories at the workspace level.")
}

/// Save a memory for the session's workspace: owned by the workspace, with
/// the session's project as its source.
fn write_workspace(
    conn: &mut Connection,
    begin: WriteBegin,
    who: &Writer,
    category: &str,
    content: &str,
    reader: &crate::memory_profile::visibility::Reader,
) -> Result<Reply, tool_write::Error> {
    let Some(workspace) = who.workspace() else {
        return Err(
            "Error: This session's project is in no workspace; memory was not saved.".into(),
        );
    };
    // The memory context's project is the one whose membership makes the
    // workspace the session's, so a context that names none, or another one
    // than this call belongs to, can't vouch for the workspace.
    if who.own_agent().is_none() {
        let member = who
            .authority
            .and_then(|authority| authority.project_id.as_deref())
            .filter(|_| !who.project.trim().is_empty());
        match member {
            None => return Err(
                "Error: A workspace memory needs the session's project, and this session has none; memory was not saved."
                    .into(),
            ),
            Some(member) if member != who.project => return Err(
                "Error: It is not known yet which workspace this session's project is in; memory was not saved."
                    .into(),
            ),
            Some(_) => {}
        }
    }
    if !workspace_allows(who, category) {
        return Err(not_allowed_at_workspace(category).into());
    }
    let changed = Change::Memories {
        level: "workspace".into(),
        owner: workspace.to_owned(),
    };
    let receipt = memory_writes::save_in_as(
        begin.immediate(conn)?,
        who,
        SaveLevel::Workspace,
        category,
        content,
        Some(reader),
    )?;
    Ok(Reply {
        text: saved(conn, who, &receipt, category, Level::Workspace),
        changed: vec![changed],
        saved: receipt.applied,
    })
}

const NOT_DISTINCT: &str =
    "Error: 'ids' must include at least two distinct memory IDs when action is 'merge'.";

/// An update, archive or merge whose arguments were checked and whose
/// numbers were resolved.
struct Mutation<'a> {
    operation: Operation,
    verb: &'a str,
    ids: &'a [i64],
    content: Option<&'a str>,
    reason: Option<&'a str>,
    /// The category the call names, and the same one when the session's
    /// profile has it.
    named: Option<&'a str>,
    category: Option<&'a str>,
}

/// Why a mutation did nothing.
enum Unapplied {
    /// The new text is already stored as this memory.
    Duplicate(i64),
    Said(String),
}

impl From<String> for Unapplied {
    fn from(error: String) -> Self {
        Self::Said(error)
    }
}

/// The refusal of a text that is already stored as memory `id`.
fn duplicate(conn: &Connection, operation: Operation, id: i64) -> Result<String, String> {
    // Nobody reads a memory that has ended, so merging with it or
    // archiving it would not make the text visible.
    let ended = memory_writes::has_ended(conn, id).map_err(|error| error.to_string())?;
    Ok(match operation {
        _ if ended => format!(
            "Error: Memory content already exists as ID {id}, which has ended and is not shown; save the text with action 'write' to show it again."
        ),
        Operation::Merge => format!(
            "Error: Memory content already exists as ID {id}; update or archive existing duplicates instead."
        ),
        _ => format!("Error: Memory content already exists as ID {id}; merge or archive duplicates instead."),
    })
}

fn missing_target(operation: Operation, id: i64) -> String {
    if operation == Operation::Merge {
        "Error: One or more source memories were not found.".into()
    } else {
        format!("Error: Memory with ID {id} was not found.")
    }
}

fn mutate(
    conn: &mut Connection,
    begin: WriteBegin,
    who: &Writer,
    action: &str,
    input: &Value,
    reader: &crate::memory_profile::visibility::Reader,
) -> Result<Reply, tool_write::Error> {
    let content = text(input, "content");
    let reason = text(input, "reason");
    let profile = who.categories();
    // The category the call names. An archive ignores it. An update or a
    // merge files the memory under it when the session's profile has it;
    // one the profile lacks is refused below unless it only repeats the
    // memory's own category, which older memories may carry under a name no
    // profile declares any more.
    let named_category = text(input, "category").filter(|_| action != "archive");
    let category = named_category.filter(|category| profile.fact(category).is_some());
    if action != "archive" {
        if let Some(reason) = profile.refused() {
            return Err(no_profile(reason, "nothing was changed").into());
        }
    }
    let requested = ids(input);
    let (operation, ids, verb) = match action {
        "update" => {
            let ids = requested.filter(|ids| ids.len() == 1).ok_or(
                "Error: 'ids' must contain exactly one integer memory ID when action is 'update'.",
            )?;
            if content.is_none() {
                return Err("Error: 'content' is required when action is 'update'.".into());
            }
            (Operation::Update, ids, "updating")
        }
        "merge" => {
            let ids = requested.filter(|ids| ids.len() >= 2).ok_or(
                "Error: 'ids' must include at least two integer memory IDs when action is 'merge'.",
            )?;
            if ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len() {
                return Err(NOT_DISTINCT.into());
            }
            if content.is_none() {
                return Err("Error: 'content' is required when action is 'merge'.".into());
            }
            (Operation::Merge, ids, "merging")
        }
        _ => {
            let ids = requested
                .filter(|ids| !ids.is_empty())
                .ok_or("Error: 'ids' must contain at least one integer memory ID when action is 'archive'.")?;
            let mut seen = std::collections::HashSet::new();
            (
                Operation::Archive,
                ids.into_iter().filter(|id| seen.insert(*id)).collect(),
                "archiving",
            )
        }
    };
    let (
        tx,
        Resolved {
            ids,
            renamed,
            moved,
        },
    ) = named(conn, begin, who, reader, ids)?;
    if operation == Operation::Merge && ids.len() < 2 {
        return Err(NOT_DISTINCT.into());
    }
    let call = Mutation {
        operation,
        verb,
        ids: &ids,
        content,
        reason,
        named: named_category,
        category,
    };
    let outcome = match mutate_named(tx, who, &call, reader) {
        Err(Unapplied::Duplicate(id)) => {
            if moved {
                show(conn, who, &[id]);
            }
            Err(duplicate(conn, operation, id)?)
        }
        Err(Unapplied::Said(error)) => Err(error),
        Ok((reply, canonical)) => {
            if moved {
                show(conn, who, canonical.as_slice());
            }
            Ok(reply)
        }
    };
    Ok(say_renamed(&renamed, outcome, |reply| &mut reply.text)?)
}

/// Apply `call`, and return the answer with the id of the memory a merge
/// left, which can be a new one.
fn mutate_named(
    tx: Transaction<'_>,
    who: &Writer,
    call: &Mutation<'_>,
    reader: &crate::memory_profile::visibility::Reader,
) -> Result<(Reply, Option<i64>), Unapplied> {
    let store = |error: rusqlite::Error| error.to_string();
    let Mutation {
        operation,
        verb,
        ids,
        content,
        reason,
        named,
        category,
    } = *call;
    let profile = who.categories();
    let mut targets = Vec::new();
    let mut categories = std::collections::BTreeSet::new();
    let mut changed = Vec::new();
    for id in ids {
        let memory = memory_writes::get_agent_memory(&tx, *id, reader).map_err(store)?;
        if memory
            .as_ref()
            .is_some_and(|memory| memory.level == "global")
        {
            return Err(format!(
                "Error: Memory with ID {id} is a global memory, and {GLOBAL_NOTE}."
            )
            .into());
        }
        let Some(memory) = memory.filter(|memory| who.owns(memory)) else {
            return Err(missing_target(operation, *id).into());
        };
        if !memory.is_mutable() {
            return Err(inactive(*id, verb).into());
        }
        // A workspace memory moved to another category must still be
        // allowed at the workspace level.
        if let Some(category) = category {
            if memory.level == "workspace" && !workspace_allows(who, category) {
                return Err(not_allowed_at_workspace(category).into());
            }
        }
        if let Some(named) = named {
            if category.is_none() && named != memory.category {
                return Err(unknown_category(
                    profile,
                    named,
                    Level::Project,
                    "nothing was changed",
                )
                .into());
            }
        }
        categories.insert(memory.category.clone());
        targets.push((memory.id, memory.revision));
        let owner = owner_changed(&memory);
        if !changed.contains(&owner) {
            changed.push(owner);
        }
    }
    if operation == Operation::Merge && categories.len() > 1 {
        return Err(format!(
            "Error: Cannot merge memories from different categories ({}). If they are genuine duplicates, one is miscategorized — archive the redundant one instead of merging across categories.",
            categories.into_iter().collect::<Vec<_>>().join(", ")
        )
        .into());
    }
    let shown_category = category
        .map(str::to_owned)
        .unwrap_or_else(|| categories.into_iter().next().unwrap_or_default());
    let joined = ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let change = memory_writes::Change {
        operation,
        targets: &targets,
        content,
        category,
        reason,
    };
    match memory_writes::mutate_in(tx, who, &change, Some(reader)) {
        Ok(receipt) => Ok((
            Reply {
            text: match operation {
                Operation::Update => {
                    format!("Updated memory [ID: {}] in {shown_category}.", ids[0])
                }
                Operation::Merge => format!(
                    "Merged memories [{joined}] into canonical memory [ID: {}] in {shown_category}; superseded [{}].",
                    receipt.memory_id.unwrap_or_default(),
                    receipt.superseded_ids.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
                ),
                Operation::Archive => {
                    let plural = if ids.len() > 1 { "memories" } else { "memory" };
                    match reason {
                        Some(reason) => format!("Archived {plural} [ID: {joined}] ({reason})."),
                        None => format!("Archived {plural} [ID: {joined}]."),
                    }
                }
            },
            changed,
            saved: true,
            },
            receipt.memory_id,
        )),
        Err(MutationError::Refused(Refused::Duplicate(id))) => Err(Unapplied::Duplicate(id)),
        Err(MutationError::Refused(Refused::MissingTarget(id))) => {
            Err(missing_target(operation, id).into())
        }
        Err(MutationError::Refused(Refused::Pending(reason))) => Err(Unapplied::Said(match operation {
            Operation::Update => format!("Error: {reason}; memory [ID: {}] is unchanged.", ids[0]),
            _ => format!("Error: {reason}; memories [{joined}] are unchanged."),
        })),
        Err(MutationError::Store(error)) => Err(error.into()),
    }
}

#[path = "memory_tool_list.rs"]
pub(crate) mod list;

#[cfg(test)]
#[path = "memory_tool_list_tests.rs"]
mod list_tests;

#[cfg(test)]
#[path = "memory_tool_level_tests.rs"]
mod level_tests;

#[cfg(test)]
#[path = "memory_tool_category_tests.rs"]
mod category_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_writes::person::{self, OwnerRef, Target};
    use serde_json::json;

    const WRITER: Writer<'static> = Writer {
        harness: "mode3",
        session: "memory-edit-session",
        project: "dir:memory-edit-project",
        authority: None,
        line: None,
    };

    const DAY: i64 = 86_400_000;

    #[test]
    fn summary_only_is_not_a_keeper_project_at_the_memory_tool() {
        let reader = crate::memory_profile::visibility::Reader::default();
        let writer = Writer {
            project: crate::memory_levels::SUMMARY_ONLY_STAGE_KEY,
            ..WRITER
        };
        assert!(
            matches!(keeper_access(&writer, &reader, None, "no proposals were listed"),
            Err(error) if error == "Error: This session has no keeper project.")
        );
        assert!(
            matches!(keeper_access(&WRITER, &reader, None, "no proposals were listed"),
            Err(error) if error == proposals::OTHER_COMPUTER)
        );
    }

    fn test_store(dir: &tempfile::TempDir) -> Connection {
        let path = dir.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let conn =
            crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
        crate::memory_profile::visibility::install_sql(&conn).unwrap();
        conn
    }

    fn set_created(conn: &Connection, id: i64, at: i64) {
        conn.execute(
            "UPDATE memories SET created_at = ?2 WHERE id = ?1",
            [id, at],
        )
        .unwrap();
    }

    // Pin the latest writer-generated entry to a known time without waiting
    // for the clock to tick or changing the history the writer generated.
    fn set_latest_applied(conn: &Connection, id: i64, at: i64) {
        assert_eq!(
            conn.execute(
                "UPDATE memory_history SET applied_at = ?2
                  WHERE id = (SELECT MAX(id) FROM memory_history WHERE memory_id = ?1)",
                [id, at],
            )
            .unwrap(),
            1
        );
    }

    fn dates_shown(conn: &mut Connection, id: i64) -> (String, String) {
        let table = run(conn, &WRITER, &json!({"action": "get", "ids": [id]})).unwrap();
        let mut cells = table.lines().last().unwrap().split('|').skip(4);
        (
            cells.next().unwrap().trim().into(),
            cells.next().unwrap().trim().into(),
        )
    }

    fn edit_text(conn: &mut Connection, id: i64, content: &str) {
        run(
            conn,
            &WRITER,
            &json!({"action": "update", "ids": [id], "content": content}),
        )
        .unwrap();
    }

    fn write_memory(conn: &mut Connection, content: &str, category: &str) -> i64 {
        let reply = run(
            conn,
            &WRITER,
            &json!({"action": "write", "content": content, "category": category}),
        )
        .unwrap();
        assert!(reply.starts_with("Saved memory [ID:"), "{reply}");
        conn.query_row(
            "SELECT id FROM memories WHERE content = ?1",
            [content],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_get_of_several_ids_answers_with_one_table() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let first = write_memory(&mut conn, "Retries are disabled.", "ARCHITECTURE");
        let second = write_memory(&mut conn, "Ask before every push.", "PROJECT_RULES");

        // Asked in this order, with one id twice and two ids that give nothing.
        let get = json!({"action": "get", "ids": [second, 999_001, first, second, 999_002]});
        let shown = run(&mut conn, &WRITER, &get).unwrap();

        assert!(
            shown.starts_with("Found 2 active memories:\n\nID"),
            "{shown}"
        );
        assert_eq!(shown.matches("Found ").count(), 1, "{shown}");
        assert_eq!(shown.matches("| CONTENT").count(), 1, "{shown}");
        let rules = shown.find("Ask before every push.").unwrap();
        let retries = shown.find("Retries are disabled.").unwrap();
        assert!(rules < retries, "rows keep the order asked: {shown}");
        assert!(
            shown.ends_with(
                "\n\nid 999001: not found or not visible from this project\nid 999002: not found or not visible from this project"
            ),
            "{shown}"
        );

        // Nothing found: only the lines for the ids, no empty table.
        let none = run(
            &mut conn,
            &WRITER,
            &json!({"action": "get", "ids": [999_001]}),
        )
        .unwrap();
        assert_eq!(
            none,
            "id 999001: not found or not visible from this project"
        );
    }

    #[test]
    fn rewriting_a_memory_invalidates_the_old_cited_confirmation() {
        use crate::dreamer::tasks::verify::spans::{cites_its_confirmation, Cited, Confirmation};
        use crate::memory_writes::person::{self, Edit, OwnerRef, Target};

        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let original = "Retries are disabled.";
        let id = write_memory(&mut conn, original, "ARCHITECTURE");
        let spans = Confirmation {
            commit: "a".repeat(40),
            spans: vec![Cited {
                path: "src/retries.rs".into(),
                start: 1,
                end: 1,
                text: "retries = false;".into(),
            }],
            derive: None,
        }
        .json(5);
        let metadata =
            json!({"dreamerVerifiedAt": 5, "dreamerVerifiedSpans": spans, "keep": "unrelated"});
        conn.execute("UPDATE memories SET verification_status = 'verified', verified_at = 5, metadata_json = ?2 WHERE id = ?1", rusqlite::params![id, metadata.to_string()]).unwrap();

        let get = json!({"action": "get", "ids": [id]});
        assert!(run(&mut conn, &WRITER, &get)
            .unwrap()
            .contains("| verified |"));
        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        person::edit(
            &mut conn,
            &OwnerRef {
                level: "project".into(),
                owner_id: WRITER.project.into(),
            },
            Target {
                id,
                revision: row.revision,
            },
            &Edit {
                importance: Some(90),
                ..Edit::default()
            },
        )
        .unwrap();
        assert!(run(&mut conn, &WRITER, &get)
            .unwrap()
            .contains("| verified |"));

        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "update", "ids": [id], "content": "Retries are mandatory."}),
        )
        .unwrap();
        assert!(reply.starts_with("Updated memory"), "{reply}");
        let shown = run(&mut conn, &WRITER, &get).unwrap();
        assert!(shown.contains("| unverified |"), "{shown}");
        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        assert!(!cites_its_confirmation(row.metadata_json.as_deref()));
        let verified_at: Option<i64> = conn
            .query_row(
                "SELECT verified_at FROM memories WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(verified_at, None);
        assert_eq!(
            serde_json::from_str::<Value>(&row.metadata_json.unwrap()).unwrap(),
            json!({"keep": "unrelated"})
        );
    }

    #[test]
    fn a_merge_without_a_category_keeps_the_stored_category_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let a = write_memory(&mut conn, "The cache uses its own name.", "NAMING");
        let b = write_memory(&mut conn, "The queue uses its own name.", "NAMING");
        let collision = write_memory(&mut conn, "Names are local to each component.", "NAMING");
        // Use a category id from before packs that differs from the written
        // tag, so the merge must keep the stored id rather than resolve the tag.
        conn.execute(
            "UPDATE memories SET category = 'legacy-terminology' WHERE id IN (?1, ?2, ?3)",
            [a, b, collision],
        )
        .unwrap();
        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "merge", "ids": [a, b], "content": "Names are local to each component."}),
        );
        assert!(reply
            .unwrap_err()
            .contains(&format!("already exists as ID {collision}")));
        let content = "Cache and queue names are local to each component.";
        run(
            &mut conn,
            &WRITER,
            &json!({"action": "merge", "ids": [a, b], "content": content}),
        )
        .unwrap();
        let category: String = conn
            .query_row(
                "SELECT category FROM memories WHERE content = ?1",
                [content],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(category, "legacy-terminology");
    }

    #[test]
    fn edits_check_uniqueness_on_the_final_content_and_category_together() {
        use crate::memory_writes::person::{self, Edit, OwnerRef, Target};

        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let before = "Text before the edit.";
        let after = "Text after the edit.";
        let id = write_memory(&mut conn, before, "NAMING");
        let new_content_old_category = write_memory(&mut conn, after, "NAMING");
        // The tool refuses cross-category saves of identical text; seed this
        // existing row under a different text and then give it the old text.
        let old_content_new_category = write_memory(&mut conn, "Other content.", "ARCHITECTURE");
        conn.execute(
            "UPDATE memories SET content = ?2, normalized_hash = ?3 WHERE id = ?1",
            rusqlite::params![
                old_content_new_category,
                before,
                memory_writes::normalized_hash(before)
            ],
        )
        .unwrap();

        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "update", "ids": [id], "content": after, "category": "ARCHITECTURE"}),
        )
        .unwrap();
        assert!(reply.starts_with("Updated memory"), "{reply}");
        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        assert_eq!(
            (row.content.as_str(), row.category.as_str()),
            (after, "ARCHITECTURE")
        );
        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "update", "ids": [id], "content": after, "category": "NAMING"}),
        );
        assert!(reply
            .unwrap_err()
            .contains(&format!("already exists as ID {new_content_old_category}")));

        // Move the same row back across both intermediate collisions through
        // the person's edit path, leaving the final key free.
        let owner = OwnerRef {
            level: "project".into(),
            owner_id: WRITER.project.into(),
        };
        let target = Target {
            id,
            revision: row.revision,
        };
        let naming = Some(("swe:naming".into(), "NAMING".into()));
        assert!(matches!(
            person::edit(
                &mut conn,
                &owner,
                target,
                &Edit {
                    category: naming.clone(),
                    ..Edit::default()
                }
            ),
            Err(person::PersonError::Duplicate)
        ));
        person::edit(
            &mut conn,
            &owner,
            target,
            &Edit {
                content: Some(before.into()),
                category: naming,
                importance: None,
            },
        )
        .unwrap();
        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        assert_eq!(
            (row.content.as_str(), row.category.as_str()),
            (before, "NAMING")
        );
    }

    #[test]
    fn archived_text_does_not_prevent_updating_or_merging_live_memories() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let archived_text = "The queue drains at the end of a turn.";
        let archived = write_memory(&mut conn, archived_text, "ARCHITECTURE");
        let a = write_memory(&mut conn, "The queue drains eagerly.", "ARCHITECTURE");
        let b = write_memory(&mut conn, "The queue drains periodically.", "ARCHITECTURE");
        run(
            &mut conn,
            &WRITER,
            &json!({"action": "archive", "ids": [archived]}),
        )
        .unwrap();
        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "update", "ids": [a], "content": archived_text}),
        )
        .unwrap();
        assert!(reply.starts_with("Updated memory"), "{reply}");
        let reply = run(
            &mut conn,
            &WRITER,
            &json!({"action": "merge", "ids": [a, b], "content": archived_text}),
        )
        .unwrap();
        assert!(reply.starts_with("Merged"), "{reply}");
        assert_eq!(
            memory_writes::get_memory(&conn, archived)
                .unwrap()
                .unwrap()
                .status,
            "archived"
        );
        assert_eq!(
            memory_writes::get_memory(&conn, a)
                .unwrap()
                .unwrap()
                .content,
            archived_text
        );
    }

    #[test]
    fn accepts_required_placeholder_arguments_for_write_get_and_archive() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let who = Writer {
            harness: "mode3",
            session: "placeholder-session",
            project: "dir:placeholder-project",
            authority: None,
            line: None,
        };
        // Get and archive ignore the category argument, so any of the
        // profile's tags must pass through them unchanged.
        let tags: Vec<String> = who.categories().facts().map(|c| c.tag.clone()).collect();
        assert!(!tags.is_empty());
        for category in &tags {
            let content = format!("Placeholder arguments preserve the Rust fact for {category}.");
            let write = run(
                &mut conn,
                &who,
                &json!({"action": "write", "content": content, "category": "PROJECT_RULES", "ids": []}),
            )
            .unwrap();
            assert!(write.starts_with("Saved memory [ID:"), "{write}");
            let id: i64 = conn
                .query_row(
                    "SELECT id FROM memories WHERE content=?",
                    [&content],
                    |row| row.get(0),
                )
                .unwrap();
            let before = memory_writes::get_memory(&conn, id).unwrap().unwrap();
            let get = run(
                &mut conn,
                &who,
                &json!({"action": "get", "content": "", "category": category, "ids": [id]}),
            )
            .unwrap();
            assert!(get.contains(&content), "{get}");
            let after_get = memory_writes::get_memory(&conn, id).unwrap().unwrap();
            assert_eq!(after_get.content, before.content);
            assert_eq!(after_get.category, before.category);
            let archive = run(
                &mut conn,
                &who,
                &json!({"action": "archive", "content": "", "category": category, "ids": [id]}),
            )
            .unwrap();
            assert!(archive.starts_with("Archived memory [ID:"), "{archive}");
            let archived = memory_writes::get_memory(&conn, id).unwrap().unwrap();
            assert_eq!(archived.status, "archived");
            assert_eq!(archived.content, before.content);
            assert_eq!(archived.category, before.category);
        }
    }

    #[test]
    fn dates_print_as_utc_calendar_dates() {
        assert_eq!(utc_date(-1), "1969-12-31");
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(1_790_789_964_781), "2026-09-30");
    }

    #[test]
    fn table_shows_each_memorys_own_dates() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let first = write_memory(&mut conn, "Retries are disabled.", "ARCHITECTURE");
        let second = write_memory(&mut conn, "Ask before every push.", "PROJECT_RULES");
        let third = write_memory(&mut conn, "Use exact names.", "NAMING");
        set_created(&conn, first, 0);
        set_created(&conn, second, DAY);
        set_created(&conn, third, DAY * 2);
        edit_text(&mut conn, first, "Retries are mandatory.");
        set_latest_applied(&conn, first, DAY * 3);
        edit_text(&mut conn, third, "Use names from the glossary.");
        set_latest_applied(&conn, third, DAY * 4);

        let table = run(
            &mut conn,
            &WRITER,
            &json!({"action": "get", "ids": [third, second, first]}),
        )
        .unwrap();
        assert_eq!(table, concat!(
            "Found 3 active memories:\n\n",
            "ID | CATEGORY      | STATUS | VERIFY     | CREATED    | CHANGED    | CONTENT\n",
            "---+---------------+--------+------------+------------+------------+--------\n",
            "3  | NAMING        | active | unverified | 1970-01-03 | 1970-01-05 | Use names from the glossary.\n",
            "2  | PROJECT_RULES | active | unverified | 1970-01-02 | -          | Ask before every push.\n",
            "1  | ARCHITECTURE  | active | unverified | 1970-01-01 | 1970-01-04 | Retries are mandatory."
        ));
    }

    #[test]
    fn a_row_ends_with_the_memorys_end_condition() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let ids = [
            (
                r#"{"until":{"condition":"The release\nships","date":"2026-12-31"}}"#,
                "until: The release ships",
            ),
            (r#"{"until":{"condition":"  "}}"#, "ends."),
            (r#"{"until":{"condition":7}}"#, "ends."),
            ("{}", "ends."),
        ]
        .map(|(metadata, end)| {
            let text = format!("Memory with {metadata} ends.");
            let id = write_memory(&mut conn, &text, "ARCHITECTURE");
            conn.execute(
                "UPDATE memories SET metadata_json = ?2 WHERE id = ?1",
                rusqlite::params![id, metadata],
            )
            .unwrap();
            (id, end)
        });
        for action in ["get", "list"] {
            let input = json!({"action": action, "ids": ids.map(|(id, _)| id)});
            let reply = run(&mut conn, &WRITER, &input).unwrap();
            for (id, end) in ids {
                let row = reply
                    .lines()
                    .find(|line| line.starts_with(&format!("{id} ")))
                    .unwrap();
                assert!(row.ends_with(end), "{action}: {row}");
            }
        }
    }

    #[test]
    fn retrieval_touches_updated_at_but_neither_table_date() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let id = write_memory(&mut conn, "Retries are disabled.", "ARCHITECTURE");
        set_created(&conn, id, 0);
        assert_eq!(
            dates_shown(&mut conn, id),
            ("1970-01-01".into(), "-".into())
        );

        edit_text(&mut conn, id, "Retries are mandatory.");
        set_latest_applied(&conn, id, DAY);
        conn.execute(
            "UPDATE memories SET updated_at = ?2 WHERE id = ?1",
            [id, DAY],
        )
        .unwrap();
        let expected = ("1970-01-01".into(), "1970-01-02".into());
        assert_eq!(dates_shown(&mut conn, id), expected);

        crate::search::sources::count_retrievals(&mut conn, &[id]).unwrap();
        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        assert_eq!(row.retrieval_count, 1);
        assert!(row.updated_at > DAY);
        assert_eq!(dates_shown(&mut conn, id), expected);
    }

    #[test]
    fn metadata_changes_and_archive_leave_the_text_date_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let id = write_memory(&mut conn, "Retries are disabled.", "ARCHITECTURE");
        set_created(&conn, id, 0);
        edit_text(&mut conn, id, "Retries are mandatory.");
        set_latest_applied(&conn, id, DAY);
        let expected = ("1970-01-01".into(), "1970-01-02".into());

        run(&mut conn, &WRITER, &json!({"action": "update", "ids": [id], "content": "Retries are mandatory.", "category": "PROJECT_RULES"})).unwrap();
        set_latest_applied(&conn, id, DAY * 2);
        assert_eq!(dates_shown(&mut conn, id), expected, "category-only edit");

        run(
            &mut conn,
            &WRITER,
            &json!({"action": "archive", "ids": [id]}),
        )
        .unwrap();
        set_latest_applied(&conn, id, DAY * 3);
        assert_eq!(dates_shown(&mut conn, id), expected, "archive");

        let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
        let entry = person::entry(&conn, id, row.revision).unwrap().unwrap();
        let owner = OwnerRef {
            level: "project".into(),
            owner_id: WRITER.project.into(),
        };
        person::undo(
            &mut conn,
            &owner,
            Target {
                id,
                revision: row.revision,
            },
            &entry,
        )
        .unwrap();
        set_latest_applied(&conn, id, DAY * 4);
        assert_eq!(dates_shown(&mut conn, id), expected, "status-only restore");
    }

    #[test]
    fn a_rewritten_merge_survivor_and_its_undo_each_move_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let original = "Retries are mandatory.";
        let rewritten = "Retries are Mandatory.";
        let a = write_memory(&mut conn, original, "ARCHITECTURE");
        let b = write_memory(&mut conn, "Always retry.", "ARCHITECTURE");
        set_created(&conn, a, 0);
        set_created(&conn, b, 0);
        // The text has the same normalized hash, so merge reuses `a` but
        // still changes its stored text.
        run(
            &mut conn,
            &WRITER,
            &json!({"action": "merge", "ids": [a, b], "content": rewritten}),
        )
        .unwrap();
        set_latest_applied(&conn, a, DAY);
        set_latest_applied(&conn, b, DAY);
        let row = memory_writes::get_memory(&conn, a).unwrap().unwrap();
        assert_eq!(row.content, rewritten);
        assert_eq!(
            dates_shown(&mut conn, a),
            ("1970-01-01".into(), "1970-01-02".into())
        );
        assert_eq!(dates_shown(&mut conn, b), ("1970-01-01".into(), "-".into()));

        let entry = person::entry(&conn, a, row.revision).unwrap().unwrap();
        let owner = OwnerRef {
            level: "project".into(),
            owner_id: WRITER.project.into(),
        };
        person::undo(
            &mut conn,
            &owner,
            Target {
                id: a,
                revision: row.revision,
            },
            &entry,
        )
        .unwrap();
        set_latest_applied(&conn, a, DAY * 2);
        assert_eq!(
            memory_writes::get_memory(&conn, a)
                .unwrap()
                .unwrap()
                .content,
            original
        );
        assert_eq!(
            dates_shown(&mut conn, a),
            ("1970-01-01".into(), "1970-01-03".into())
        );
    }

    #[test]
    fn a_merge_creation_and_legacy_unknown_after_text_do_not_count_as_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let a = write_memory(&mut conn, "The cache expires by time.", "ARCHITECTURE");
        let b = write_memory(&mut conn, "The cache expires by size.", "ARCHITECTURE");
        let merged = "The cache expires by time or size.";
        run(
            &mut conn,
            &WRITER,
            &json!({"action": "merge", "ids": [a, b], "content": merged}),
        )
        .unwrap();
        let id: i64 = conn
            .query_row(
                "SELECT id FROM memories WHERE content = ?1",
                [merged],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(id, a);
        assert_ne!(id, b);
        set_created(&conn, id, 0);
        set_latest_applied(&conn, id, 0);
        assert_eq!(
            dates_shown(&mut conn, id),
            ("1970-01-01".into(), "-".into())
        );

        conn.execute(
            "INSERT INTO memory_history(memory_id, revision, previous_text, applied_at, reason, evidence_json, source_ids_json, decision_key)
              VALUES (?1, 1, ?2, ?3, 'legacy', '[]', '[]', 'legacy')",
            rusqlite::params![id, merged, DAY],
        ).unwrap();
        assert_eq!(
            dates_shown(&mut conn, id),
            ("1970-01-01".into(), "-".into())
        );
    }

    /// A confirmation recorded without the lines it rests on shows as
    /// unverified, as verify treats it.
    #[test]
    fn a_confirmation_without_cited_lines_shows_as_unverified() {
        use crate::dreamer::tasks::verify::spans::{Cited, Confirmation};

        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let who = Writer {
            harness: "mode3",
            session: "verify-session",
            project: "dir:verify-project",
            authority: None,
            line: None,
        };
        let content = "The batch cap is set in one place.";
        run(
            &mut conn,
            &who,
            &json!({"action": "write", "content": content, "category": "PROJECT_RULES", "ids": []}),
        )
        .unwrap();
        let id: i64 = conn
            .query_row(
                "SELECT id FROM memories WHERE content=?",
                [content],
                |row| row.get(0),
            )
            .unwrap();
        let mut shown = |metadata: serde_json::Value| -> String {
            conn.execute(
                "UPDATE memories SET verification_status = 'verified', metadata_json = ?2 WHERE id = ?1",
                rusqlite::params![id, metadata.to_string()],
            )
            .unwrap();
            run(
                &mut conn,
                &who,
                &json!({"action": "get", "content": "", "category": "PROJECT_RULES", "ids": [id]}),
            )
            .unwrap()
        };
        let old = shown(json!({"dreamerVerifiedAt": 5}));
        assert!(old.contains("| unverified |"), "{old}");
        let spans = Confirmation {
            commit: "a".repeat(40),
            spans: vec![Cited {
                path: "src/cap.rs".into(),
                start: 1,
                end: 1,
                text: "const CAP: usize = 5;".into(),
            }],
            derive: None,
        }
        .json(5);
        let cited = shown(json!({"dreamerVerifiedAt": 5, "dreamerVerifiedSpans": spans}));
        assert!(cited.contains("| verified |"), "{cited}");
    }
}
