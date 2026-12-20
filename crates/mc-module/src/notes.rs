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

use serde_json::{Map, Value};

use crate::context_db::{ContextDb, NoteScope, StoredNote};

#[cfg(test)]
use crate::{
    tool_facts::items::{ItemObservation, NoteRow, Page},
    tool_views::summary::NoteAction,
};

const GLANCE_TITLE_MAX: usize = 80;
/// A note untouched for this long is marked stale in the glance.
const STALE_AFTER_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const DEFAULT_READ_LIMIT: usize = 25;
pub const EMPTY_READ_REPLY: &str = "## Notes\n\nNo session notes or smart notes.";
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

/// Ready notes first, then pending, then the rest, each newest first.
fn order(mut notes: Vec<StoredNote>) -> Vec<StoredNote> {
    notes.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then(right.id.cmp(&left.id))
    });
    let rank = |note: &StoredNote| match note.status.as_str() {
        "ready" => 0,
        "pending" => 1,
        _ => 2,
    };
    notes.sort_by_key(rank);
    notes
}

fn render_glance(
    notes: Vec<StoredNote>,
    limit: usize,
    offset: usize,
    now_ms: i64,
    filter: Option<&str>,
    #[cfg(test)] facts: Option<&mut Page<NoteRow>>,
) -> String {
    let ordered = order(notes);
    let total = ordered.len();
    let page: Vec<&StoredNote> = ordered.iter().skip(offset).take(limit).collect();
    if page.is_empty() {
        return EMPTY_READ_REPLY.to_owned();
    }
    let rows: Vec<String> = page.iter().map(|note| glance_row(note, now_ms)).collect();
    #[cfg(test)]
    let observe = |facts: &mut Page<NoteRow>, count: usize, end: usize| {
        let mut start = "## Notes\n\n".len();
        for (note, row) in page.iter().zip(&rows).take(count) {
            let span = start..start + row.len();
            start = span.end + 1;
            if span.end <= end {
                observe_read(facts, note, now_ms, span);
            } else {
                facts.lose_item();
            }
        }
    };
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
        #[cfg(test)]
        if let Some(facts) = facts {
            observe(facts, page.len(), whole.len());
        }
        return whole;
    }
    if !crate::tool_output::fits(&render(1)) {
        let body = format!("## Notes\n\n{}", rows[0]);
        let guidance = format!(
            "\n\nRead the note with ctx_note(action=\"read\", note_ids=[{}]).{}{}",
            page[0].id,
            footer(1),
            read_guidance(&body)
        );
        let (reply, end) = crate::tool_output::read_preview_with_end(body, &guidance);
        #[cfg(test)]
        if let Some(facts) = facts {
            observe(facts, 1, end);
        }
        #[cfg(not(test))]
        let _ = end;
        return reply;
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
    let reply = render(low);
    #[cfg(test)]
    if let Some(facts) = facts {
        observe(facts, low, reply.len());
    }
    reply
}

#[cfg(test)]
fn observe_read(
    facts: &mut Page<NoteRow>,
    note: &StoredNote,
    now_ms: i64,
    span: std::ops::Range<usize>,
) {
    facts.push(
        span,
        note.id,
        NoteRow::new(Some(&note.status), Some(age(touched_at(note), now_ms))),
        note.kind == "session",
    );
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

fn write_reply(id: i64, active: &[StoredNote], now_ms: i64) -> String {
    let base = format!("Saved session note #{id}.");
    match active.iter().map(touched_at).min() {
        Some(oldest) => format!(
            "{base} {} active, oldest {}.",
            active.len(),
            age(oldest, now_ms)
        ),
        None => base,
    }
}

fn save_note(
    insert: impl FnOnce() -> Result<i64, String>,
    read_active: impl FnOnce() -> Result<Vec<StoredNote>, String>,
    now_ms: i64,
) -> Result<(i64, String), String> {
    let id = insert()?;
    // The note is committed; failing to read the receipt's counts must not
    // tell the caller to retry the write.
    let active = read_active().unwrap_or_else(|error| {
        tracing::warn!(
            note_id = %id,
            %error,
            "ck-mc: could not read active notes after saving a note"
        );
        Vec::new()
    });
    Ok((id, write_reply(id, &active, now_ms)))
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

/// Run one `ctx_note` call. `anchor` is the number of the newest message, if
/// any, which a written note records as the conversation tail it came from.
pub fn run(
    db: &ContextDb,
    scope: &NoteScope,
    input: &Value,
    anchor: Option<u64>,
    now_ms: i64,
) -> Result<String, String> {
    run_observed(
        db,
        scope,
        input,
        anchor,
        now_ms,
        #[cfg(test)]
        None,
    )
}

pub(crate) fn run_observed(
    db: &ContextDb,
    scope: &NoteScope,
    input: &Value,
    anchor: Option<u64>,
    now_ms: i64,
    #[cfg(test)] observed: Option<&mut Option<ItemObservation>>,
) -> Result<String, String> {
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
    match action {
        "write" => {
            let content = text(args, "content")
                .ok_or("Error: 'content' is required when action is 'write'.")?;
            let (_id, reply) = save_note(
                || db.add_session_note(scope, content, anchor, now_ms),
                || db.session_notes(scope, &["active"]),
                now_ms,
            )?;
            #[cfg(test)]
            if let Some(observed) = observed {
                let mut facts = Page::applied(1, 1);
                facts.push(0..reply.len(), _id, NoteRow::new(None, None), true);
                *observed = Some(ItemObservation::Note(NoteAction::Write, facts));
            }
            Ok(if text(args, "surface_condition").is_some() {
                format!("{reply}\n{SMART_NOTE_REPLY}")
            } else {
                reply
            })
        }
        "dismiss" => {
            let ids = targeted.expect("checked");
            #[cfg(test)]
            let mut ownership = Vec::new();
            let outcomes = db.dismiss_notes_observed(
                &ids,
                scope,
                now_ms,
                #[cfg(test)]
                observed.as_ref().map(|_| &mut ownership),
            )?;
            if let [(id, done)] = outcomes[..] {
                let reply = if done {
                    format!("Note #{id} dismissed.")
                } else {
                    format!(
                        "Error: Note #{id} not found in your session/project or already dismissed."
                    )
                };
                #[cfg(test)]
                if let Some(observed) = observed {
                    let mut facts = Page::applied(usize::from(done), 1);
                    if done {
                        facts.push(
                            0..reply.len(),
                            id,
                            NoteRow::new(Some("dismissed"), None),
                            ownership[0],
                        );
                    }
                    *observed = Some(ItemObservation::Note(NoteAction::Dismiss, facts));
                }
                return Ok(reply);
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
            let heading = format!("Dismissed {dismissed} of {} notes.\n", outcomes.len());
            #[cfg(test)]
            if let Some(observed) = observed {
                let mut facts = Page::applied(dismissed, outcomes.len());
                let mut start = heading.len();
                for (((id, done), local), line) in outcomes.iter().zip(ownership).zip(&lines) {
                    let span = start..start + line.len();
                    start = span.end + 1;
                    if *done {
                        facts.push(span, *id, NoteRow::new(Some("dismissed"), None), local);
                    }
                }
                *observed = Some(ItemObservation::Note(NoteAction::Dismiss, facts));
            }
            Ok(format!("{heading}{}", lines.join("\n")))
        }
        "update" => {
            let id = targeted.expect("checked")[0];
            if text(args, "surface_condition").is_some()
                && db
                    .note_in_scope(id, scope)?
                    .is_some_and(|note| note.kind == "session")
            {
                #[cfg(test)]
                if let Some(observed) = observed {
                    *observed = Some(ItemObservation::Note(NoteAction::Update, Page::error()));
                }
                return Ok("Error: Only a note created with a condition can have one. Write a new note with surface_condition, and dismiss this one.".into());
            }
            let Some(content) = text(args, "content") else {
                return Err(
                    "Error: Provide 'content' and/or 'surface_condition' to update.".into(),
                );
            };
            #[cfg(test)]
            let mut local = false;
            if db.update_note_content_observed(
                id,
                scope,
                content,
                now_ms,
                #[cfg(test)]
                observed.as_ref().map(|_| &mut local),
            )? {
                let body = format!("Updated note #{id}:\nContent: {content}");
                #[cfg(test)]
                if let Some(observed) = observed {
                    let mut facts = Page::applied(1, 1);
                    let len = body.len();
                    let (reply, end) = crate::tool_output::read_preview_with_end(body, "");
                    if local && len <= end {
                        facts.push(0..len, id, NoteRow::new(None, None), true);
                    }
                    *observed = Some(ItemObservation::Note(NoteAction::Update, facts));
                    return Ok(reply);
                }
                Ok(crate::tool_output::read_preview(body, ""))
            } else {
                Err(format!(
                    "Error: Note #{id} not found in your session/project or has no compatible fields to update."
                ))
            }
        }
        "read" => {
            #[cfg(test)]
            let mut facts = observed.as_ref().map(|_| Page::read());
            let body = match targeted {
                Some(ids) => {
                    let mut body = String::from("## Notes by ID\n\n");
                    for (at, id) in ids.into_iter().enumerate() {
                        if at > 0 {
                            body.push_str("\n\n");
                        }
                        match db.note_in_scope(id, scope)? {
                            Some(note) => {
                                let start = body.len();
                                body.push_str(&note_body(&note, now_ms));
                                #[cfg(test)]
                                if let Some(facts) = &mut facts {
                                    observe_read(facts, &note, now_ms, start..body.len());
                                }
                                #[cfg(not(test))]
                                let _ = start;
                            }
                            None => body.push_str(&format!("- Note #{id}: not_found")),
                        }
                    }
                    let hint = read_guidance(&body);
                    let (reply, end) = crate::tool_output::read_preview_with_end(body, hint);
                    #[cfg(test)]
                    if let Some(facts) = &mut facts {
                        facts.retain_prefix(end);
                    }
                    #[cfg(not(test))]
                    let _ = end;
                    reply
                }
                None => {
                    let filter = args.get("filter").and_then(Value::as_str);
                    let notes = match filter {
                        None | Some("") => {
                            let mut notes = db.session_notes(scope, &["active"])?;
                            notes.extend(db.project_smart_notes(scope, &["ready", "pending"])?);
                            notes
                        }
                        Some(filter) => {
                            let statuses: &[&str] = match filter {
                                "all" => &["active", "pending", "ready", "dismissed"],
                                "active" => &["active"],
                                "pending" => &["pending"],
                                "ready" => &["ready"],
                                "dismissed" => &["dismissed"],
                                _ => &["active", "ready", "pending"],
                            };
                            let mut notes = db.session_notes(scope, statuses)?;
                            notes.extend(db.project_smart_notes(scope, statuses)?);
                            notes
                        }
                    };
                    let positive = |key: &str| {
                        args.get(key)
                            .and_then(Value::as_f64)
                            .filter(|value| *value > 0.0)
                            .map(|value| value.floor() as usize)
                    };
                    render_glance(
                        notes,
                        positive("limit").unwrap_or(DEFAULT_READ_LIMIT),
                        positive("offset").unwrap_or(0),
                        now_ms,
                        filter.filter(|value| {
                            matches!(*value, "all" | "active" | "pending" | "ready" | "dismissed")
                        }),
                        #[cfg(test)]
                        facts.as_mut(),
                    )
                }
            };
            #[cfg(test)]
            if let (Some(observed), Some(facts)) = (observed, facts) {
                *observed = Some(ItemObservation::Note(NoteAction::Read, facts));
            }
            Ok(body)
        }
        other => Err(format!("Error: unknown action '{other}'.")),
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
                Err("injected confirmation read error".into())
            },
            10,
        );
        assert_eq!(reply, Ok((1, "Saved session note #1.".into())));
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
    fn the_glance_orders_clips_marks_and_pages() {
        let day = 86_400_000;
        let notes = vec![
            note(1, "active", "Old note\nwith detail", 0),
            note(2, "dismissed", &"t".repeat(90), 40 * day),
            note(3, "active", "Newest", 40 * day + 1),
        ];
        let glance = render_glance(notes, 2, 0, 41 * day, Some("all"), None);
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
