//! `ctx_note`: session notes, the pending intentions an agent wants to come
//! back to. The argument rules and reply bytes are the TypeScript tool's
//! (`packages/plugin/src/tools/ctx-note`), so an agent reads the same in both.
//!
//! Notes live in `mc.db`, keyed by the session's harness and host
//! session id, so a session moved in from a standalone host keeps its notes
//! without any copy. Smart notes are not created here: their conditions are
//! checked by the standalone dreamer, which module-only ck-mc replaces with
//! other wake sources. A smart note a standalone session already holds is
//! still shown, dismissed and updated.

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use crate::context_db::{self, ContextDb, NoteScope, StoredNote, WriteBegin};
use crate::moved_numbers;
use crate::tool_write;

const GLANCE_TITLE_MAX: usize = 80;
/// A note untouched for this long is marked stale in the glance.
const STALE_AFTER_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const DEFAULT_READ_LIMIT: usize = 25;
pub const EMPTY_READ_REPLY: &str = "## Notes\n\nNo session notes or smart notes.";
const NOTHING_TO_UPDATE: &str = "Error: Provide 'content' and/or 'surface_condition' to update.";
const SMART_NOTE_REPLY: &str =
    "Smart notes are not available in this session; stored as a plain session note.";

fn touched_at(note: &StoredNote) -> i64 {
    if note.updated_at > 0 {
        note.updated_at
    } else {
        note.created_at
    }
}

/// Compact age: `5m`, `3h`, `2d`, `6w`.
pub fn age(touched: i64, now_ms: i64) -> String {
    let elapsed = (now_ms - touched).max(0);
    let minutes = elapsed / 60_000;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = elapsed / 3_600_000;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = elapsed / 86_400_000;
    if days < 7 {
        return format!("{days}d");
    }
    format!("{}w", days / 7)
}

/// First line of the note, clipped to `max` characters with `…`.
fn clip_title(content: &str, max: usize) -> String {
    let first = content.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max {
        return first.to_owned();
    }
    format!("{}…", first.chars().take(max).collect::<String>())
}

/// `#id · age · title`, plus `· status` when not active and `· stale` after
/// 30 days untouched.
fn glance_row(note: &StoredNote, now_ms: i64) -> String {
    let touched = touched_at(note);
    let mut markers: Vec<String> = Vec::new();
    if note.status != "active" {
        markers.push(note.status.clone());
    }
    if note.kind == "smart"
        && note.status == "pending"
        && note.check_status.as_deref() == Some("parked")
    {
        markers.push(format!(
            "parked: {}",
            note.ready_reason
                .as_deref()
                .unwrap_or("Condition can't be checked")
        ));
    }
    if now_ms - touched >= STALE_AFTER_MS {
        markers.push("stale".into());
    }
    let suffix = if markers.is_empty() {
        String::new()
    } else {
        format!(" · {}", markers.join(" · "))
    };
    format!(
        "#{} · {} · {}{suffix}",
        note.id,
        age(touched, now_ms),
        clip_title(&note.content, GLANCE_TITLE_MAX)
    )
}

fn glance_page(
    conn: &Connection,
    scope: &NoteScope,
    filter: Option<&str>,
    limit: usize,
    offset: usize,
) -> rusqlite::Result<(Vec<StoredNote>, usize)> {
    // A row always takes at least one line, even with an empty title.
    let limit = limit.min(cortexkit_role_tool_provider::result::MAX_MODEL_VISIBLE_LINES);
    let session: &[&str] = match filter {
        Some("all") => &["active", "pending", "ready", "dismissed"],
        Some("active") => &["active"],
        Some("pending") => &["pending"],
        Some("ready") => &["ready"],
        Some("dismissed") => &["dismissed"],
        None | Some("") => &["active"],
        Some(_) => &["active", "ready", "pending"],
    };
    let mut smart: Vec<_> = if matches!(filter, None | Some("")) {
        vec!["ready", "pending"]
    } else {
        session.to_vec()
    };
    if smart.contains(&"ready") {
        smart.extend(["surfacing", "surfaced"]);
    }
    let statuses = |values: &[&str]| serde_json::to_string(values).expect("statuses serialize");
    // Sort only ids and ordering keys. Read the title and markers by id
    // after limiting the page; the rest of the notes need no text at all.
    let mut statement = conn.prepare_cached(
        "WITH wanted AS (
            SELECT id, updated_at, CASE status
                     WHEN 'ready' THEN 0 WHEN 'surfacing' THEN 0 WHEN 'surfaced' THEN 0
                     WHEN 'pending' THEN 1 ELSE 2 END AS priority
              FROM notes
             WHERE type = 'session' AND session_id = ?1 AND harness = ?2
               AND status IN (SELECT value FROM json_each(?4))
            UNION ALL
            SELECT id, updated_at, CASE status
                     WHEN 'ready' THEN 0 WHEN 'surfacing' THEN 0 WHEN 'surfaced' THEN 0
                     WHEN 'pending' THEN 1 ELSE 2 END AS priority
              FROM notes
             WHERE type = 'smart' AND project_path = ?3
               AND status IN (SELECT value FROM json_each(?5))
        ), page AS MATERIALIZED (
            SELECT id, priority, updated_at, COUNT(*) OVER () AS total FROM wanted
             ORDER BY priority, updated_at DESC, id DESC LIMIT ?6 OFFSET ?7
        )
        SELECT n.id, n.type,
               CASE WHEN n.status IN ('surfacing', 'surfaced') THEN 'ready' ELSE n.status END,
               CASE WHEN instr(CAST(n.content AS BLOB), x'0A') = 0 THEN n.content
                    ELSE CAST(substr(CAST(n.content AS BLOB), 1,
                             instr(CAST(n.content AS BLOB), x'0A') - 1) AS TEXT) END,
               n.created_at, n.updated_at, n.ready_reason, n.check_status, page.total
          FROM page CROSS JOIN notes n ON n.id = page.id
         ORDER BY page.priority, page.updated_at DESC, page.id DESC",
    )?;
    let bound = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let mut rows = statement.query(params![
        scope.session,
        scope.harness,
        scope.project,
        statuses(session),
        statuses(&smart),
        bound(limit),
        bound(offset),
    ])?;
    let mut page = Vec::new();
    let mut total = 0;
    while let Some(row) = rows.next()? {
        total = usize::try_from(row.get::<_, i64>(8)?).unwrap_or(usize::MAX);
        page.push(StoredNote {
            id: row.get(0)?,
            kind: row.get(1)?,
            status: row.get(2)?,
            content: row.get(3)?,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
            ready_reason: row.get(6)?,
            check_status: row.get(7)?,
            ..StoredNote::default()
        });
    }
    Ok((page, total))
}

/// A page of notes, and the numbers of those on it.
fn render_glance(
    page: &[StoredNote],
    total: usize,
    offset: usize,
    now_ms: i64,
    filter: Option<&str>,
) -> (String, Vec<i64>) {
    if page.is_empty() {
        return (EMPTY_READ_REPLY.to_owned(), Vec::new());
    }
    let shown = |count: usize| page[..count].iter().map(|note| note.id).collect();
    let rows: Vec<String> = page.iter().map(|note| glance_row(note, now_ms)).collect();
    let footer = |count| {
        let next = offset + count;
        let remaining = total - next;
        if remaining > 0 {
            let filter = filter.map_or_else(String::new, |value| format!(", filter={value:?}"));
            format!("\n\nShowing {count} of {total} — {remaining} older: ctx_note(action=\"read\", offset={next}{filter})")
        } else {
            String::new()
        }
    };
    let render = |count| {
        let body = format!("## Notes\n\n{}{}", rows[..count].join("\n"), footer(count));
        let hint = read_guidance(&body);
        format!("{body}{hint}")
    };
    let whole = render(page.len());
    if crate::tool_output::fits(&whole) {
        return (whole, shown(page.len()));
    }
    if !crate::tool_output::fits(&render(1)) {
        let body = format!("## Notes\n\n{}", rows[0]);
        let guidance = format!(
            "\n\nRead the note with ctx_note(action=\"read\", note_ids=[{}]).{}{}",
            page[0].id,
            footer(1),
            read_guidance(&body)
        );
        return (crate::tool_output::read_preview(body, &guidance), shown(1));
    }
    let mut low = 1;
    let mut high = page.len() - 1;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if crate::tool_output::fits(&render(mid)) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    (render(low), shown(low))
}

fn note_body(note: &StoredNote, now_ms: i64) -> String {
    let anchor = note
        .anchor_ordinal
        .map(|ordinal| format!(" ↳ @msg {ordinal}"))
        .unwrap_or_default();
    let head = format!(
        "- **#{}** · {} · {}: {}{anchor}",
        note.id,
        age(touched_at(note), now_ms),
        note.status,
        note.content
    );
    if note.kind != "smart" {
        return head;
    }
    let ready = note.status == "ready";
    let condition = if ready {
        note.ready_reason
            .as_deref()
            .or(note.surface_condition.as_deref())
            .unwrap_or("Condition satisfied")
    } else {
        note.surface_condition
            .as_deref()
            .unwrap_or("No condition recorded")
    };
    let failure = match &note.ready_reason {
        Some(reason)
            if note.status == "pending" && reason.starts_with("Condition can't be checked:") =>
        {
            format!("\n  {reason}")
        }
        _ => String::new(),
    };
    format!(
        "{head}\n  {}: {condition}{failure}",
        if ready { "Condition met" } else { "Condition" }
    )
}

/// Every read reply ends with the anchor hint (when a note carries an
/// anchor) and the dismiss footer.
fn read_guidance(body: &str) -> &'static str {
    const DISMISS: &str = "\n\nTo dismiss a stale note: ctx_note(action=\"dismiss\", note_ids=[N])";
    if body.contains("↳ @msg ") {
        concat!("\n\n↳ @msg N marks the conversation tail when a note was written. To see what led to it: ctx_expand(start=N-x, end=N) (pick x for how far back to look).", "\n\nTo dismiss a stale note: ctx_note(action=\"dismiss\", note_ids=[N])")
    } else {
        DISMISS
    }
}

fn active_note_stats(conn: &Connection, scope: &NoteScope) -> rusqlite::Result<(i64, Option<i64>)> {
    conn.prepare_cached(
        "SELECT COUNT(*), MIN(CASE WHEN updated_at > 0 THEN updated_at ELSE created_at END)
           FROM notes WHERE type = 'session' AND session_id = ?1 AND harness = ?2 AND status = 'active'",
    )?
    .query_row(params![scope.session, scope.harness], |row| Ok((row.get(0)?, row.get(1)?)))
}

fn write_reply(id: i64, (active, oldest): (i64, Option<i64>), now_ms: i64) -> String {
    let base = format!("Saved session note #{id}.");
    match oldest {
        Some(oldest) => format!("{base} {} active, oldest {}.", active, age(oldest, now_ms)),
        None => base,
    }
}

fn save_note<E>(
    insert: impl FnOnce() -> Result<i64, E>,
    read_active: impl FnOnce() -> rusqlite::Result<(i64, Option<i64>)>,
    now_ms: i64,
) -> Result<String, E> {
    let id = insert()?;
    // The note is committed; failing to read the receipt's counts must not
    // tell the caller to retry the write.
    let active = read_active().unwrap_or_else(|error| {
        tracing::warn!(
            note_id = %id,
            %error,
            "ck-mc: could not read active notes after saving a note"
        );
        (0, None)
    });
    Ok(write_reply(id, active, now_ms))
}

/// `note_ids` for the actions that take them: one for update, 1–50 for
/// dismiss and a targeted read.
fn note_ids(action: &str, value: Option<&Value>) -> Result<Vec<i64>, String> {
    let max = if action == "update" { 1 } else { 50 };
    let ids: Option<Vec<i64>> = value.and_then(Value::as_array).and_then(|items| {
        items
            .iter()
            .map(|item| item.as_i64().filter(|id| *id > 0))
            .collect()
    });
    match ids {
        Some(ids) if !ids.is_empty() && ids.len() <= max => Ok(ids),
        _ if action == "update" => {
            Err("Error: 'note_ids' must contain exactly one positive integer id when action is 'update'.".into())
        }
        _ => Err(format!(
            "Error: 'note_ids' must contain 1 to 50 positive integer ids when action is '{action}'."
        )),
    }
}

fn text<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The action a `ctx_note` call asks for.
pub(crate) fn action(input: &Value) -> &str {
    match input.get("action").and_then(Value::as_str) {
        Some(action @ ("write" | "read" | "update" | "dismiss")) => action,
        Some(_) => "read",
        // Models that fill every field send an empty content on a read.
        None if input
            .as_object()
            .and_then(|args| text(args, "content"))
            .is_some() =>
        {
            "write"
        }
        None => "read",
    }
}

/// Whether a `ctx_note` call asks to change notes, not only read them.
pub(crate) fn writes(input: &Value) -> bool {
    action(input) != "read"
}

/// Run `change` on the notes the numbers of a call name, in the transaction
/// that looked the numbers up, and say which of them were another number
/// before the chat moved here. A number that could be two notes changes
/// nothing: the call is refused with both texts.
fn change<T>(
    db: &ContextDb,
    begin: WriteBegin,
    scope: &NoteScope,
    ids: &[i64],
    change: impl FnOnce(&Connection, &[i64]) -> rusqlite::Result<T>,
) -> Result<(T, String), tool_write::Error> {
    let store = |error: rusqlite::Error| error.to_string();
    let (harness, session) = (&scope.harness, &scope.session);
    db.with_connection(|conn| {
        let tx = begin.immediate(conn)?;
        let Some(old) = moved_numbers::load(&tx, harness, session).map_err(store)? else {
            let done = change(&tx, ids).map_err(store)?;
            tx.commit().map_err(store)?;
            return Ok((done, String::new()));
        };
        let resolved = match moved_numbers::notes(&tx, &old, scope, ids).map_err(store)? {
            Ok(resolved) => resolved,
            Err(refusal) => {
                moved_numbers::shown(&tx, harness, session, &[], &refusal.shown).map_err(store)?;
                tx.commit().map_err(store)?;
                return Err(refusal.text.into());
            }
        };
        moved_numbers::shown(&tx, harness, session, &[], &resolved.ids).map_err(store)?;
        let done = change(&tx, &resolved.ids).map_err(store)?;
        tx.commit().map_err(store)?;
        let mut renamed = moved_numbers::renamed(&resolved.renamed, moved_numbers::NOTE);
        if !renamed.is_empty() {
            renamed.insert(0, '\n');
        }
        Ok((done, renamed))
    })
}

/// The notes with these numbers, one paragraph each. A number that meant
/// another note before the chat moved here shows every note it can mean.
fn read_numbered(
    conn: &Connection,
    scope: &NoteScope,
    ids: &[i64],
    now_ms: i64,
) -> rusqlite::Result<String> {
    let old = moved_numbers::load(conn, &scope.harness, &scope.session)?;
    let mut paragraphs = Vec::new();
    let mut shown = Vec::new();
    for id in ids {
        let (rows, sentence) = match &old {
            Some(old) => moved_numbers::note_read(conn, old, scope, *id)?,
            None => (vec![*id], None),
        };
        for row in rows {
            paragraphs.push(match context_db::note_in_scope_on(conn, row, scope)? {
                Some(note) => {
                    shown.push(row);
                    note_body(&note, now_ms)
                }
                None => format!("- Note #{row}: not_found"),
            });
        }
        paragraphs.extend(sentence);
    }
    let body = format!("## Notes by ID\n\n{}", paragraphs.join("\n\n"));
    let hint = read_guidance(&body);
    // An answer cut off at the size limit may lack some of the notes.
    if old.is_some() && crate::tool_output::fits(&format!("{body}{hint}")) {
        moved_numbers::shown_in_answer(conn, &scope.harness, &scope.session, &[], &shown);
    }
    Ok(crate::tool_output::read_preview(body, hint))
}

/// Run one `ctx_note` call. `anchor` is the number of the newest message, if
/// any, which a written note records as the conversation tail it came from.
pub fn run(
    db: &ContextDb,
    scope: &NoteScope,
    input: &Value,
    anchor: Option<u64>,
    now_ms: i64,
) -> Result<String, String> {
    run_with_begin(db, scope, input, anchor, now_ms, WriteBegin::Wait)
        .map(|(text, _)| text)
        .map_err(tool_write::Error::text)
}

/// Each writing arm makes one transaction for the requested note change.
/// Its receipt and moved-number accounting do not report a refused BEGIN.
pub(crate) fn run_with_begin(
    db: &ContextDb,
    scope: &NoteScope,
    input: &Value,
    anchor: Option<u64>,
    now_ms: i64,
    begin: WriteBegin,
) -> Result<(String, bool), tool_write::Error> {
    let empty = Map::new();
    let args = input.as_object().unwrap_or(&empty);
    let action = action(input);
    let listed = args.get("note_ids").and_then(Value::as_array).map(Vec::len);
    let targeted = match action {
        "dismiss" | "update" => Some(note_ids(action, args.get("note_ids"))?),
        "read" if listed.is_some_and(|count| count > 0) => {
            Some(note_ids(action, args.get("note_ids"))?)
        }
        _ => None,
    };
    // The numbers an answer shows with their text mean these notes from now on.
    let shown = |notes: &[i64]| {
        db.with_connection(|conn| {
            moved_numbers::shown_in_answer(conn, &scope.harness, &scope.session, &[], notes);
        });
    };
    match action {
        "write" => {
            let content = text(args, "content")
                .ok_or("Error: 'content' is required when action is 'write'.")?;
            let reply = save_note(
                || -> Result<_, tool_write::Error> {
                    let id = db.with_connection(|conn| {
                        let tx = begin.immediate(conn)?;
                        let id =
                            context_db::add_session_note_on(&tx, scope, content, anchor, now_ms)?;
                        tx.commit()?;
                        Ok::<_, tool_write::Error>(id)
                    })?;
                    shown(&[id]);
                    Ok(id)
                },
                || db.with_connection(|conn| active_note_stats(conn, scope)),
                now_ms,
            )?;
            let text = if text(args, "surface_condition").is_some() {
                format!("{reply}\n{SMART_NOTE_REPLY}")
            } else {
                reply
            };
            Ok((text, true))
        }
        "dismiss" => {
            let ids = targeted.expect("checked");
            let (outcomes, renamed) = change(db, begin, scope, &ids, |tx, ids| {
                context_db::dismiss_notes_on(tx, ids, scope, now_ms)
            })?;
            if let [(id, done)] = outcomes[..] {
                let text = if done {
                    format!("Note #{id} dismissed.{renamed}")
                } else {
                    format!(
                        "Error: Note #{id} not found in your session/project or already dismissed.{renamed}"
                    )
                };
                return Ok((text, done));
            }
            let dismissed = outcomes.iter().filter(|(_, done)| *done).count();
            let lines: Vec<String> = outcomes
                .iter()
                .map(|(id, done)| {
                    format!(
                        "- Note #{id}: {}",
                        if *done { "dismissed" } else { "not_found" }
                    )
                })
                .collect();
            Ok((
                format!(
                    "Dismissed {dismissed} of {} notes.\n{}{renamed}",
                    outcomes.len(),
                    lines.join("\n")
                ),
                dismissed > 0,
            ))
        }
        "update" => {
            let ids = targeted.expect("checked");
            let content = text(args, "content");
            let condition = text(args, "surface_condition").is_some();
            if content.is_none() && !condition {
                return Err(NOTHING_TO_UPDATE.into());
            }
            // `None` when a note without a condition was given one.
            let ((id, updated), renamed) = change(db, begin, scope, &ids, |tx, ids| {
                let id = ids[0];
                if condition
                    && context_db::note_in_scope_on(tx, id, scope)?
                        .is_some_and(|note| note.kind == "session")
                {
                    return Ok((id, None));
                }
                Ok((
                    id,
                    Some(match content {
                        Some(content) => {
                            context_db::update_note_on(tx, id, scope, content, now_ms)?
                        }
                        None => false,
                    }),
                ))
            })?;
            match (updated, content) {
                (None, _) => Ok(("Error: Only a note created with a condition can have one. Write a new note with surface_condition, and dismiss this one.".into(), false)),
                (_, None) => Err(NOTHING_TO_UPDATE.into()),
                (Some(true), Some(content)) => Ok((crate::tool_output::read_preview(
                    format!("Updated note #{id}:{renamed}\nContent: {content}"),
                    "",
                ), true)),
                (Some(false), Some(_)) => Err(format!(
                    "Error: Note #{id} not found in your session/project or has no compatible fields to update.{renamed}"
                ).into()),
            }
        }
        "read" => {
            let body = match targeted {
                Some(ids) => db
                    .with_connection(|conn| read_numbered(conn, scope, &ids, now_ms))
                    .map_err(|error| error.to_string())?,
                None => {
                    let filter = args.get("filter").and_then(Value::as_str);
                    let positive = |key: &str| {
                        args.get(key)
                            .and_then(Value::as_f64)
                            .filter(|value| *value > 0.0)
                            .map(|value| value.floor() as usize)
                    };
                    let limit = positive("limit").unwrap_or(DEFAULT_READ_LIMIT);
                    let offset = positive("offset").unwrap_or(0);
                    let (rows, total) = db
                        .with_connection(|conn| glance_page(conn, scope, filter, limit, offset))
                        .map_err(|error| error.to_string())?;
                    let (page, notes) = render_glance(
                        &rows,
                        total,
                        offset,
                        now_ms,
                        filter.filter(|value| {
                            matches!(*value, "all" | "active" | "pending" | "ready" | "dismissed")
                        }),
                    );
                    shown(&notes);
                    page
                }
            };
            Ok((body, false))
        }
        other => Err(format!("Error: unknown action '{other}'.").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_confirmation_read_still_acknowledges_the_committed_note() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let scope = NoteScope {
            harness: "mock".into(),
            session: "s1".into(),
            project: None,
        };
        let reply = save_note(
            || db.add_session_note(&scope, "Review the tests", Some(2), 10),
            || {
                let saved = db.session_notes(&scope, &["active"]).unwrap();
                assert_eq!(saved.len(), 1);
                assert_eq!(saved[0].content, "Review the tests");
                Err(rusqlite::Error::InvalidQuery)
            },
            10,
        );
        assert_eq!(reply, Ok("Saved session note #1.".into()));
    }

    #[test]
    fn the_dismissed_filter_lists_only_dismissed_session_and_project_notes() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let scope = NoteScope {
            harness: "mock".into(),
            session: "s1".into(),
            project: Some("project".into()),
        };
        db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO notes (id,type,status,content,session_id,harness,created_at,updated_at)
                 VALUES (11,'session','dismissed','Discarded session lead','s1','mock',7,7),
                        (12,'session','active','Active session lead','s1','mock',8,8);
                 INSERT INTO notes (id,type,status,content,project_path,created_at,updated_at)
                 VALUES (21,'smart','dismissed','Discarded project lead','project',9,9),
                        (22,'smart','ready','Ready project lead','project',10,10),
                        (23,'smart','pending','Pending project lead','project',11,11);",
            ).unwrap();
        });
        let answer = run(
            &db,
            &scope,
            &serde_json::json!({"action":"read","filter":"dismissed"}),
            None,
            60_000,
        )
        .unwrap();
        let rows: Vec<_> = answer
            .lines()
            .filter(|line| line.starts_with('#') && !line.starts_with("##"))
            .collect();
        assert_eq!(
            rows,
            [
                "#21 · 0m · Discarded project lead · dismissed",
                "#11 · 0m · Discarded session lead · dismissed"
            ]
        );
    }

    #[test]
    fn receipts_and_single_note_pages_do_not_return_the_backlog_from_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let scope = NoteScope {
            harness: "mock".into(),
            session: "s1".into(),
            project: Some("project".into()),
        };
        let work = db.with_connection(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
                 INSERT INTO notes (type,status,content,session_id,harness,created_at,updated_at)
                 SELECT 'session','active',hex(zeroblob(2048)),'s1','mock',60000,0 FROM n;
                 INSERT INTO notes (type,status,content,project_path,created_at,updated_at)
                 VALUES ('smart','surfaced','Older id','project',0,60000),
                        ('smart','ready','First title' || char(10) || 'Body','project',0,60000);",
            )
            .unwrap();
            crate::sql_work::SqlWork::watch(conn)
        });
        let saved = run(
            &db,
            &scope,
            &serde_json::json!({"action":"write","content":"Saved"}),
            None,
            120_000,
        )
        .unwrap();
        let receipt = work.take();
        let listed = run(
            &db,
            &scope,
            &serde_json::json!({"action":"read","limit":1}),
            None,
            120_000,
        )
        .unwrap();
        let page = work.take();
        assert!(saved.contains("501 active, oldest 1m."), "{saved}");
        assert!(
            listed.contains("#502 · 1m · First title · ready"),
            "{listed}"
        );
        assert!(listed.contains("Showing 1 of 503"), "{listed}");
        assert!(!listed.contains("Body"));
        assert!(receipt.rows < 10, "receipt returned {} rows", receipt.rows);
        assert!(page.rows < 10, "listing returned {} rows", page.rows);
        let next = run(
            &db,
            &scope,
            &serde_json::json!({"action":"read","limit":1,"offset":1}),
            None,
            120_000,
        )
        .unwrap();
        assert!(next.contains("#501 · 1m · Older id · ready"), "{next}");
    }

    fn note(id: i64, status: &str, content: &str, updated_at: i64) -> StoredNote {
        StoredNote {
            id,
            kind: "session".into(),
            status: status.into(),
            content: content.into(),
            created_at: updated_at,
            updated_at,
            ..StoredNote::default()
        }
    }

    #[test]
    fn the_glance_clips_marks_and_pages_in_selected_order() {
        let day = 86_400_000;
        let notes = vec![
            note(3, "active", "Newest", 40 * day + 1),
            note(2, "dismissed", &"t".repeat(90), 40 * day),
        ];
        let (glance, shown) = render_glance(&notes, 3, 0, 41 * day, Some("all"));
        assert_eq!(shown, [3, 2]);
        assert_eq!(
            glance,
            format!(
                "## Notes\n\n#3 · 23h · Newest\n#2 · 1d · {}… · dismissed\n\nShowing 2 of 3 — 1 older: ctx_note(action=\"read\", offset=2, filter=\"all\")\n\nTo dismiss a stale note: ctx_note(action=\"dismiss\", note_ids=[N])",
                "t".repeat(80)
            )
        );
    }

    #[test]
    fn ids_follow_the_action() {
        assert!(note_ids("update", Some(&serde_json::json!([1, 2]))).is_err());
        assert_eq!(
            note_ids("dismiss", Some(&serde_json::json!([4, 5]))),
            Ok(vec![4, 5])
        );
        assert!(note_ids("dismiss", Some(&serde_json::json!([0]))).is_err());
    }
}
