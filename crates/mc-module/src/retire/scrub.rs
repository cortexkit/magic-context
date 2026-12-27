//! Removing copies of a retired session's text from other sessions' records
//! of the summarizer's second turn.
//!
//! A second turn sends one prompt that can carry facts from several
//! sessions of a project (a session's own and the project's backlog) and
//! the chat excerpts of classification items, and the carrying session
//! keeps that prompt and the model's reply in its `memory_stage_attempts`
//! row (`request_json.prompt`, `reply_json.text`) while the stage is open, and
//! some days longer when it failed (`summary/two_pass/stored_text.rs`). A
//! decision check keeps its prompt in `memory_check_attempts`
//! (`request_json.prompt`) in the same way. When a
//! retired session's facts and excerpts are deleted, those copies are
//! cleared too; every other member of the rows stays.
//!
//! The order closes every gap: the session's fact and item ids are
//! collected and saved first ([`Material`]), then the facts are deleted and
//! the excerpts cleared, and only then are the closed records found by the
//! saved ids and cleared ([`closed`]). A stage that closed before the
//! delete is found by that pass; a stage still open then loses a fact or an
//! excerpt, and its own closing transaction clears it ([`after_close`]).
//! The ids are saved in the store's metadata, not held in memory, because
//! a delete cut off after the facts went must still find their copies when
//! it runs again.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The states of a second-turn stage that may still be sent or consumed.
const OPEN: &str = "('reserved', 'sending', 'replied')";

/// The tables whose rows of other chats the scrub edits, to remove copies
/// of a retired chat's text: the stage and check records of the
/// summarizer's second turn (the run that turns a chat's facts into
/// project memory, whose prompts can carry several chats' facts), and the
/// history and journal of decisions on the chat's facts. Such a table is
/// never one whose rows all go with a chat ([`super::tables::ChatRows`]): an
/// unknown column of a row the scrub edits could keep a copy it cannot
/// clear. A test reads this file's statements and fails when one writes a
/// table missing here.
#[cfg(test)]
pub(crate) const EDITED: &[&str] = &[
    "memory_stage_attempts",
    "memory_check_attempts",
    "memory_history",
    "memory_journal",
];

const SCRUB_STAGE: &str = "UPDATE memory_stage_attempts
    SET request_json = CASE WHEN json_valid(request_json)
                            THEN json_replace(request_json, '$.prompt', NULL) ELSE request_json END,
        reply_json = CASE WHEN json_valid(reply_json)
                          THEN json_replace(reply_json, '$.text', NULL) ELSE reply_json END";

/// A retired session's material that other records may hold copies of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Material {
    pub facts: BTreeSet<i64>,
    pub items: BTreeSet<i64>,
    pub projects: BTreeSet<String>,
    /// The memory-sharing ids of the chat's observations the delete
    /// removes, whose copies held for sharing are cleared after
    /// ([`replica_copies`]).
    #[serde(default)]
    pub observations: BTreeSet<String>,
}

impl Material {
    /// Whether no fact or classification item is the chat's.
    pub(crate) fn is_empty(&self) -> bool {
        self.facts.is_empty() && self.items.is_empty()
    }

    /// Whether there is nothing at all to look for copies of.
    pub(crate) fn nothing(&self) -> bool {
        self.is_empty() && self.observations.is_empty()
    }
}

/// The memory-sharing ids of the chat's observations, which the delete
/// removes.
pub(crate) fn observations(conn: &Connection, session: &str) -> rusqlite::Result<BTreeSet<String>> {
    // A store without memory sharing has no sharing ids.
    let shared: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('memory_observations') WHERE name = 'global_id')
            AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'replica_passed')",
        [],
        |row| row.get(0),
    )?;
    if !shared {
        return Ok(BTreeSet::new());
    }
    conn.prepare(
        "SELECT global_id FROM memory_observations
          WHERE session_id = ?1 AND global_id IS NOT NULL",
    )?
    .query_map([session], |row| row.get(0))?
    .collect()
}

/// The copies of the retired chat's shared observations that memory sharing
/// holds: outbox rows whose message was sent (their snapshot is cleared),
/// outbox rows whose fixed message is not yet confirmed sent, `pending` or
/// `sending` (removed whole), and other computers' changes this computer
/// passed over (removed).
///
/// An unconfirmed row is removed rather than sent: its observation is gone,
/// and every such row was claimed or sent once before, so the stream subject
/// of its observation is recorded and the observation's delete record, which
/// the delete queued, is sent to it. A send already on the wire for it finds
/// no row to settle when it returns.
pub(crate) struct ReplicaCopies {
    pub published: Vec<i64>,
    pub unsent: Vec<i64>,
    pub passed: Vec<i64>,
}

pub(crate) fn replica_copies(
    conn: &Connection,
    observations: &BTreeSet<String>,
) -> rusqlite::Result<ReplicaCopies> {
    if observations.is_empty() {
        return Ok(ReplicaCopies {
            published: Vec::new(),
            unsent: Vec::new(),
            passed: Vec::new(),
        });
    }
    let ids = serde_json::to_string(observations).expect("ids are JSON");
    let outbox = |states: &str| -> rusqlite::Result<Vec<i64>> {
        conn.prepare(&format!(
            "SELECT rowid FROM replica_outbox
              WHERE global_id IN (SELECT value FROM json_each(?1))
                AND state IN ({states}) AND change <> 'delete'
                AND frozen IS NOT NULL AND frozen <> 'null'"
        ))?
        .query_map([&ids], |row| row.get(0))?
        .collect()
    };
    let passed = conn
        .prepare(
            "SELECT rowid FROM replica_passed WHERE global_id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([&ids], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ReplicaCopies {
        published: outbox("'published'")?,
        unsent: outbox("'pending', 'sending'")?,
        passed,
    })
}

fn key(session: &str) -> String {
    format!("retire_scrub:{}", serde_json::json!([session]))
}

/// The session's facts (of its publications, in any state) and
/// classification items as they are now, joined with what an earlier,
/// cut-off run saved.
pub(crate) fn collect(conn: &Connection, session: &str) -> rusqlite::Result<Material> {
    let mut material = saved(conn, session)?.unwrap_or_default();
    let mut facts = conn.prepare(
        "SELECT f.id, f.project_path FROM memory_pending_facts f WHERE f.publication_id IN
            (SELECT publication_id FROM memory_publications WHERE source_session_id = ?1)",
    )?;
    let mut rows = facts.query([session])?;
    while let Some(row) = rows.next()? {
        material.facts.insert(row.get(0)?);
        material.projects.insert(row.get(1)?);
    }
    let mut items = conn.prepare(
        "SELECT enqueue_sequence, project_path FROM memory_classification_items WHERE source_session_id = ?1",
    )?;
    let mut rows = items.query([session])?;
    while let Some(row) = rows.next()? {
        material.items.insert(row.get(0)?);
        material.projects.insert(row.get(1)?);
    }
    Ok(material)
}

/// What an earlier run saved for the session, if it did.
pub(crate) fn saved(conn: &Connection, session: &str) -> rusqlite::Result<Option<Material>> {
    let text: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [key(session)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

/// Save the material before any of it is deleted.
pub(crate) fn save(conn: &Connection, session: &str, material: &Material) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![
            key(session),
            serde_json::to_string(material).expect("material is JSON")
        ],
    )
    .map(|_| ())
}

/// Forget the saved material once every copy is cleared.
pub(crate) fn forget(conn: &Connection, session: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM schema_migrations_meta WHERE key = ?1",
        [key(session)],
    )
    .map(|_| ())
}

/// The rows to clear: closed second-turn stages of other sessions that
/// carried one of the material's facts or items, and closed decision checks
/// of other sessions about one of its facts. Read without the write lock;
/// `session` names the retired chat.
pub(crate) fn closed(
    conn: &Connection,
    session: &str,
    material: &Material,
) -> rusqlite::Result<(Vec<i64>, Vec<i64>)> {
    if material.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let stages = carriers(
        conn,
        "s.rowid",
        &format!("s.state NOT IN {OPEN}"),
        session,
        material,
    )?;
    let checks = if material.facts.is_empty() {
        Vec::new()
    } else {
        let facts = serde_json::to_string(&material.facts).expect("ids are JSON");
        conn.prepare(
            "SELECT rowid FROM memory_check_attempts
              WHERE state <> 'in_flight' AND session_id <> ?1
                AND json_valid(decision_key)
                AND json_extract(decision_key, '$[1]') IN (SELECT value FROM json_each(?2))",
        )?
        .query_map(params![session, facts], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?
    };
    Ok((stages, checks))
}

/// The replies an earlier module process saved for other sessions, which
/// nobody has taken up and which carried one of the material's facts or
/// items. A reply can carry a session's excerpt and hold none of its facts,
/// or carry a fact that was settled long ago.
pub(crate) fn unclaimed(
    conn: &Connection,
    session: &str,
    material: &Material,
) -> rusqlite::Result<Vec<String>> {
    if material.is_empty() {
        return Ok(Vec::new());
    }
    carriers(
        conn,
        "s.stage_key",
        &crate::summary::two_pass::turn_two::unclaimed_reply("s"),
        session,
        material,
    )
}

/// `column` of the second-turn stages `s` of other sessions that `which`
/// selects, that still have their text, and that carried one of the
/// material's facts or items.
fn carriers<T: rusqlite::types::FromSql>(
    conn: &Connection,
    column: &str,
    which: &str,
    session: &str,
    material: &Material,
) -> rusqlite::Result<Vec<T>> {
    // Only stages of the projects the material belongs to can carry it.
    // Each candidate's lists are read as small values; its prompt is never
    // copied out.
    let projects = serde_json::to_string(&material.projects).expect("projects are JSON");
    let mut stages = Vec::new();
    let mut statement = conn.prepare(&format!(
        "SELECT {column}, json_extract(request_json, '$.factAttempts'), json_extract(request_json, '$.items'),
                json_extract(request_json, '$.itemsHeldForAccount')
           FROM memory_stage_attempts s
          WHERE stage = 'turn_two' AND {which}
            AND session_id <> ?1
            AND project_path IN (SELECT value FROM json_each(?2))
            AND json_valid(request_json)
            AND (json_extract(request_json, '$.prompt') IS NOT NULL
                 OR (json_valid(reply_json) AND json_extract(reply_json, '$.text') IS NOT NULL))"
    ))?;
    let mut rows = statement.query(params![session, projects])?;
    while let Some(row) = rows.next()? {
        let carried = carried(
            row.get::<_, Option<String>>(1)?.as_deref(),
            row.get::<_, Option<String>>(2)?.as_deref(),
            row.get::<_, Option<String>>(3)?.as_deref(),
        );
        if carried.0.iter().any(|fact| material.facts.contains(fact))
            || carried.1.iter().any(|item| material.items.contains(item))
        {
            stages.push(row.get(0)?);
        }
    }
    Ok(stages)
}

/// The fact ids and classification item ids a stage's request carried.
fn carried(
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
pub(crate) fn scrub_stage(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    conn.prepare_cached(&format!(
        "{SCRUB_STAGE} WHERE rowid = ?1 AND state NOT IN {OPEN}"
    ))?
    .execute([rowid])
}

/// Clear one closed decision check's copies of chat text: its prompt, and
/// every member of its reply's verdicts but the two the decision reads (the
/// id judged and the verdict). The check stays a valid cached decision.
/// Returns whether it changed; an open check is left alone.
pub(crate) fn scrub_check(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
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
pub(crate) fn check_closed(conn: &Connection, check_key: &str) -> rusqlite::Result<bool> {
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
                super::rows::CLOSED_STATES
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
pub(crate) fn after_close(conn: &Connection, stage: &str) -> rusqlite::Result<bool> {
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
    let mut lost = false;
    for fact in facts {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_pending_facts WHERE id = ?1)",
            [fact],
            |row| row.get(0),
        )?;
        if !exists {
            lost = true;
            break;
        }
    }
    if !lost {
        for item in items {
            let cleared: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_classification_items
                                WHERE enqueue_sequence = ?1 AND excerpt IS NULL)",
                [item],
                |row| row.get(0),
            )?;
            if cleared {
                lost = true;
                break;
            }
        }
    }
    if !lost {
        return Ok(false);
    }
    conn.execute(&format!("{SCRUB_STAGE} WHERE stage_key = ?1"), [stage])?;
    Ok(true)
}

/// The history and journal rows of decisions taken on one of `material`'s
/// facts: a memory revision keeps the words it quoted from the chat as
/// evidence there. The row names no chat; its decision key's receipt names
/// the fact, and the fact the chat. Both writers of these rows record that
/// receipt with its fact id.
///
/// A restore of an earlier revision (by the dashboard or the 0.49 plugin)
/// copies that revision's evidence, quotes included, into a wrapper of its
/// own (`{"restoredDecisionKey": K, "originalEvidence": …}`) under a new
/// decision key whose receipt names no fact; a restore of a restore nests
/// the wrapper, and the module's own undo records the key it undid. So the
/// keys are followed from the chat's decisions through every row that
/// names one of them as restored, until no new key turns up. One read of
/// each table for its restore rows; nothing is indexed by the restored key.
///
/// Returns the rowids of `memory_history` and of `memory_journal`, and the
/// memories the history rows are of. Read without the write lock.
pub(crate) fn evidence_rows(
    conn: &Connection,
    material: &Material,
) -> rusqlite::Result<(Vec<i64>, Vec<i64>, BTreeSet<i64>)> {
    if material.facts.is_empty() {
        return Ok((Vec::new(), Vec::new(), BTreeSet::new()));
    }
    let facts = serde_json::to_string(&material.facts).expect("ids are JSON");
    let mut keys: BTreeSet<String> = conn
        .prepare(
            "SELECT decision_key FROM memory_decision_receipts
              WHERE fact_id IN (SELECT value FROM json_each(?1)) AND decision_key IS NOT NULL",
        )?
        .query_map([&facts], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Every restore row: its own decision key and the keys it restored.
    let mut restores: Vec<(String, BTreeSet<String>)> = Vec::new();
    for sql in [
        "SELECT decision_key, evidence_json FROM memory_history
          WHERE decision_key IS NOT NULL AND evidence_json LIKE '%restoredDecisionKey%'",
        "SELECT decision_key, before_json FROM memory_journal
          WHERE decision_key IS NOT NULL AND before_json LIKE '%restoredDecisionKey%'",
        "SELECT decision_key, after_json FROM memory_journal
          WHERE decision_key IS NOT NULL AND after_json LIKE '%restoredDecisionKey%'",
        "SELECT decision_key, receipt_json FROM memory_journal
          WHERE decision_key IS NOT NULL AND receipt_json LIKE '%restoredDecisionKey%'",
    ] {
        let mut statement = conn.prepare(sql)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let text: Option<String> = row.get(1)?;
            let Some(value) = text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
            else {
                continue;
            };
            let mut restored = BTreeSet::new();
            restored_keys(&value, &mut restored);
            if !restored.is_empty() {
                restores.push((key, restored));
            }
        }
    }
    loop {
        let more: Vec<String> = restores
            .iter()
            .filter(|(key, restored)| {
                !keys.contains(key) && restored.iter().any(|one| keys.contains(one))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        keys.extend(more);
    }
    let keys = serde_json::to_string(&keys).expect("keys are JSON");
    let mut history = Vec::new();
    let mut memories = BTreeSet::new();
    let mut statement = conn.prepare(
        "SELECT rowid, memory_id FROM memory_history
          WHERE decision_key IN (SELECT value FROM json_each(?1)) ORDER BY rowid",
    )?;
    let mut rows = statement.query([&keys])?;
    while let Some(row) = rows.next()? {
        history.push(row.get(0)?);
        if let Some(memory) = row.get::<_, Option<i64>>(1)? {
            memories.insert(memory);
        }
    }
    let journal = conn
        .prepare(
            "SELECT rowid FROM memory_journal
              WHERE decision_key IN (SELECT value FROM json_each(?1)) ORDER BY rowid",
        )?
        .query_map([&keys], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((history, journal, memories))
}

/// Every `restoredDecisionKey` anywhere in `value`.
fn restored_keys(value: &Value, into: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            for (name, member) in object {
                if name == "restoredDecisionKey" {
                    if let Some(key) = member.as_str() {
                        into.insert(key.to_owned());
                    }
                }
                restored_keys(member, into);
            }
        }
        Value::Array(items) => {
            for item in items {
                restored_keys(item, into);
            }
        }
        _ => {}
    }
}

/// Remove, from each piece of evidence in `value`, the quoted words (`text`)
/// and the message text around them (`window`). Evidence is an array of
/// spans, or a restore's wrapper whose `originalEvidence` is evidence in
/// turn (nested once per restore). The span's place in the chat (ordinals
/// and offsets) stays. Returns whether anything was removed.
fn strip_quotes(value: &mut Value) -> bool {
    match value {
        Value::Array(spans) => {
            let mut changed = false;
            for span in spans {
                if let Some(span) = span.as_object_mut() {
                    changed |= span.remove("text").is_some();
                    changed |= span.remove("window").is_some();
                }
            }
            changed
        }
        Value::Object(wrapper) => wrapper
            .get_mut("originalEvidence")
            .is_some_and(strip_quotes),
        _ => false,
    }
}

/// Remove the chat's quotes from one history row's evidence; the memory
/// texts, the revision and the decision stay.
pub(crate) fn scrub_history(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    let evidence: Option<String> = conn
        .query_row(
            "SELECT evidence_json FROM memory_history WHERE rowid = ?1",
            [rowid],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(mut value) = evidence.and_then(|text| serde_json::from_str(&text).ok()) else {
        return Ok(0);
    };
    if !strip_quotes(&mut value) {
        return Ok(0);
    }
    conn.execute(
        "UPDATE memory_history SET evidence_json = ?2 WHERE rowid = ?1",
        params![rowid, crate::memory_writes::history_json(&value)],
    )
}

/// Remove the chat's quotes from the `evidence` of one journal row's
/// decision, before and after.
pub(crate) fn scrub_journal(conn: &Connection, rowid: i64) -> rusqlite::Result<usize> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT before_json, after_json FROM memory_journal WHERE rowid = ?1",
            [rowid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((before, after)) = row else {
        return Ok(0);
    };
    let scrubbed = |text: Option<String>| -> Option<String> {
        let mut value: serde_json::Value = serde_json::from_str(text.as_deref()?).ok()?;
        strip_quotes(value.get_mut("evidence")?).then(|| crate::memory_writes::history_json(&value))
    };
    let (before, after) = (scrubbed(before), scrubbed(after));
    if before.is_none() && after.is_none() {
        return Ok(0);
    }
    conn.execute(
        "UPDATE memory_journal SET before_json = COALESCE(?2, before_json),
                                   after_json = COALESCE(?3, after_json)
          WHERE rowid = ?1",
        params![rowid, before, after],
    )
}

/// How many clause evidence rows the memories in `memories` have. No writer
/// creates such a row from a decision's evidence or from chat text, only by
/// copying earlier ones, so real stores hold none; a retire leaves any it
/// finds and reports how many there were.
pub(crate) fn clause_rows(conn: &Connection, memories: &BTreeSet<i64>) -> rusqlite::Result<i64> {
    let mut count = 0;
    let mut statement =
        conn.prepare_cached("SELECT count(*) FROM memory_clause_evidence WHERE memory_id = ?1")?;
    for memory in memories {
        count += statement.query_row([memory], |row| row.get::<_, i64>(0))?;
    }
    Ok(count)
}
