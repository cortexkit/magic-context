//! Clear copies of retired chat text in closed second-turn records.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

/// The states of a second-turn stage that may still be sent or consumed.
pub const OPEN: &str = "('reserved', 'sending', 'replied')";

pub(super) fn source_closed(column: &str) -> String {
    format!(
        "({} OR EXISTS (SELECT 1 FROM project_removal_chats gone
                WHERE gone.session = {column} AND gone.state = 'started'))",
        mc_db::closed_chats::closed_sql(column)
    )
}

const SCRUB_STAGE: &str = "UPDATE memory_stage_attempts
    SET request_json = CASE WHEN json_valid(request_json)
                            THEN json_replace(request_json, '$.prompt', NULL) ELSE request_json END,
        reply_json = CASE WHEN json_valid(reply_json)
                          THEN json_replace(reply_json, '$.text', NULL) ELSE reply_json END";

/// The fact ids and classification item ids a stage's request carried.
pub fn carried(
    fact_attempts: Option<&str>,
    items: Option<&str>,
    held: Option<&str>,
) -> (Vec<i64>, Vec<i64>) {
    let parse = |text: Option<&str>| text.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let facts = parse(fact_attempts)
        .and_then(|value| {
            value
                .as_object()
                .map(|map| map.keys().filter_map(|key| key.parse().ok()).collect())
        })
        .unwrap_or_default();
    let items = [items, held]
        .into_iter()
        .filter_map(parse)
        .filter_map(|value| value.as_array().cloned())
        .flatten()
        .filter_map(|item| item.as_i64())
        .collect();
    (facts, items)
}

/// Clear one closed stage's prompt and reply text. Returns whether it
/// changed; a stage that opened again in between is left alone.
pub fn scrub_stage(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    conn.prepare_cached(&format!(
        "{SCRUB_STAGE} WHERE rowid = ?1 AND state NOT IN {OPEN}"
    ))?
    .execute([rowid])
}

/// Clear one closed decision check's copies of chat text: its prompt, and
/// every member of its reply's verdicts but the two the decision reads (the
/// id judged and the verdict). The check stays a valid cached decision.
/// Returns whether it changed; an open check is left alone.
pub fn scrub_check(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT request_json, reply_json FROM memory_check_attempts
              WHERE rowid = ?1 AND state <> 'in_flight'",
            [rowid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((request, reply)) = row else {
        return Ok(0);
    };
    let (request, reply) = (scrubbed_request(request), scrubbed_reply(reply));
    conn.prepare_cached(
        "UPDATE memory_check_attempts SET request_json = ?2, reply_json = ?3
          WHERE rowid = ?1 AND (request_json IS NOT ?2 OR reply_json IS NOT ?3)",
    )?
    .execute(params![rowid, request, reply])
}

fn scrubbed_request(request: Option<String>) -> Option<String> {
    let text = request?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(mut object)) => {
            if object.contains_key("prompt") {
                object.insert("prompt".into(), Value::Null);
            }
            Some(Value::Object(object).to_string())
        }
        _ => Some(text),
    }
}

/// A check's reply as the decision reads it: each verdict's `id` and
/// `verdict`, and the reply's own flags; free text in a verdict (a reason,
/// a quote) goes.
fn scrubbed_reply(reply: Option<String>) -> Option<String> {
    let text = reply?;
    let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(&text) else {
        return Some(text);
    };
    if let Some(Value::Array(verdicts)) = object.get_mut("verdicts") {
        for verdict in verdicts.iter_mut() {
            *verdict = match verdict {
                Value::Object(entry) => Value::Object(
                    entry
                        .iter()
                        .filter(|(key, _)| matches!(key.as_str(), "id" | "verdict"))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                ),
                _ => Value::Null,
            };
        }
    }
    Some(Value::Object(object).to_string())
}

/// Called in the transaction that closes a decision check (`check_key`):
/// when the fact it decides was deleted with a retired chat while the
/// check was open, clear its copies of that chat's text as a closed check's
/// are cleared ([`scrub_check`]).
pub fn check_closed(conn: &Connection, check_key: &str) -> rusqlite::Result<bool> {
    // Any closed chat counts, parked ones too: a parked delete may already
    // have removed the fact while its chat's text is still quoted here.
    let rowid: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT c.rowid FROM memory_check_attempts c
                  WHERE c.check_key = ?1 AND c.state <> 'in_flight' AND json_valid(c.decision_key)
                    AND NOT EXISTS (SELECT 1 FROM memory_pending_facts f
                                     WHERE f.id = json_extract(c.decision_key, '$[1]'))
                    AND EXISTS (SELECT 1 FROM retire_chats r WHERE r.state IN {})",
                mc_db::closed_chats::CLOSED_STATES
            ),
            [check_key],
            |row| row.get(0),
        )
        .optional()?;
    match rowid {
        Some(rowid) => Ok(scrub_check(conn, rowid)? > 0),
        None => Ok(false),
    }
}

/// Called in the transaction that closes a second-turn stage: when the
/// stage lost material of a retired session while it was open (a fact it
/// sent is gone, or a classification item it carried lost its excerpt),
/// clear its prompt and reply text, which hold copies of that material.
/// Nothing else clears a fact or an excerpt, so a stage that lost neither
/// is left as it is.
pub fn after_close(conn: &Connection, stage: &str) -> rusqlite::Result<bool> {
    if !material_unavailable(conn, stage, false)? {
        return Ok(false);
    }
    conn.execute(&format!("{SCRUB_STAGE} WHERE stage_key = ?1"), [stage])?;
    Ok(true)
}

/// A turn can lose its payer after a delete looked for resting sends. Do not
/// let it park with material that is gone or is still being erased.
pub(super) fn cannot_park(conn: &Connection, stage: &str) -> rusqlite::Result<bool> {
    material_unavailable(conn, stage, true)
}

fn material_unavailable(
    conn: &Connection,
    stage: &str,
    include_closed: bool,
) -> rusqlite::Result<bool> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT CASE WHEN json_valid(request_json) THEN json_extract(request_json, '$.factAttempts') END,
                    CASE WHEN json_valid(request_json) THEN json_extract(request_json, '$.items') END,
                    CASE WHEN json_valid(request_json) THEN json_extract(request_json, '$.itemsHeldForAccount') END
               FROM memory_stage_attempts WHERE stage_key = ?1 AND stage = 'turn_two'",
            [stage],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((facts, items, held)) = row else {
        return Ok(false);
    };
    let (facts, items) = carried(facts.as_deref(), items.as_deref(), held.as_deref());
    let fact_available = if include_closed {
        format!(
            "SELECT EXISTS(SELECT 1 FROM memory_pending_facts f
                 JOIN memory_publications p ON p.publication_id = f.publication_id
                 WHERE f.id = ?1 AND NOT {})",
            source_closed("p.source_session_id")
        )
    } else {
        "SELECT EXISTS(SELECT 1 FROM memory_pending_facts WHERE id = ?1)".to_owned()
    };
    for fact in facts {
        let available: bool = conn
            .prepare_cached(&fact_available)?
            .query_row([fact], |row| row.get(0))?;
        if !available {
            return Ok(true);
        }
    }
    let item_unavailable = if include_closed {
        format!(
            "SELECT NOT EXISTS(SELECT 1 FROM memory_classification_items i
                 WHERE i.enqueue_sequence = ?1 AND i.excerpt IS NOT NULL AND NOT {})",
            source_closed("i.source_session_id")
        )
    } else {
        "SELECT EXISTS(SELECT 1 FROM memory_classification_items
                       WHERE enqueue_sequence = ?1 AND excerpt IS NULL)"
            .to_owned()
    };
    for item in items {
        let unavailable: bool = conn
            .prepare_cached(&item_unavailable)?
            .query_row([item], |row| row.get(0))?;
        if unavailable {
            return Ok(true);
        }
    }
    Ok(false)
}
