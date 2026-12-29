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
//! excerpt, and its own closing transaction clears it
//! ([`crate::summary::two_pass::closed_material::after_close`]).
//! The ids are saved in the store's metadata, not held in memory, because
//! a delete cut off after the facts went must still find their copies when
//! it runs again.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
pub(crate) use crate::summary::two_pass::closed_material::{after_close, check_closed};
use crate::summary::two_pass::closed_material::{carried, OPEN};
pub(crate) use crate::summary::two_pass::closed_material::{scrub_check, scrub_stage};

/// The tables whose rows of other chats the scrub edits, to remove copies
/// of a retired chat's text: the stage and check records of the
/// summarizer's second turn (the run that turns a chat's facts into
/// project memory, whose prompts can carry several chats' facts), and the
/// history and journal of decisions on the chat's facts. Such a table is
/// never one whose rows all go with a chat ([`super::tables::ChatRows`]): an
/// unknown column of a row the scrub edits could keep a copy it cannot
/// clear. A test reads the scrub statements and fails when one writes a
/// table missing here.
#[cfg(test)]
pub(crate) const EDITED: &[&str] = &[
    "memory_stage_attempts",
    "memory_check_attempts",
    "memory_history",
    "memory_journal",
];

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
/// names one of them as restored, until no new key turns up.
///
/// Returns the rowids of `memory_history` and of `memory_journal`, and the
/// memories the history rows are of. Read without the write lock.
pub(crate) fn evidence_rows(
    conn: &Connection,
    material: &Material,
    restores: &mut RestoreEdges,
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
    restores.refresh(conn)?;
    restores.follow(&mut keys);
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

/// Restore links for one round, with the highest row id already read in
/// each table. A restore appends history and its journal decision in the
/// same transaction. Read the new rows before each chat so a restore made
/// while the round is running is also found, without rereading older rows.
#[derive(Default)]
pub(crate) struct RestoreEdges {
    history: i64,
    journal: i64,
    by_original: BTreeMap<String, BTreeSet<String>>,
}

impl RestoreEdges {
    fn refresh(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        for (table, after, fields) in [
            ("memory_history", &mut self.history, &["evidence_json"][..]),
            (
                "memory_journal",
                &mut self.journal,
                &["before_json", "after_json", "receipt_json"][..],
            ),
        ] {
            let end: i64 = conn
                .prepare_cached(&format!("SELECT COALESCE(max(id), 0) FROM {table}"))?
                .query_row([], |row| row.get(0))?;
            if end <= *after {
                continue;
            }
            let filter = fields
                .iter()
                .map(|field| format!("{field} LIKE '%restoredDecisionKey%'"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let mut statement = conn.prepare_cached(&format!(
                "SELECT decision_key, {} FROM {table}
                  WHERE id > ?1 AND id <= ?2 AND ({filter})",
                fields.join(", "),
            ))?;
            let mut rows = statement.query([*after, end])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let mut originals = BTreeSet::new();
                for column in 1..=fields.len() {
                    let text: Option<String> = row.get(column)?;
                    if let Some(value) =
                        text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    {
                        restored_keys(&value, &mut originals);
                    }
                }
                for original in originals {
                    self.by_original
                        .entry(original)
                        .or_default()
                        .insert(key.clone());
                }
            }
            *after = end;
        }
        Ok(())
    }

    fn follow(&self, keys: &mut BTreeSet<String>) {
        let mut pending: Vec<_> = keys.iter().cloned().collect();
        while let Some(key) = pending.pop() {
            for restore in self.by_original.get(&key).into_iter().flatten() {
                if keys.insert(restore.clone()) {
                    pending.push(restore.clone());
                }
            }
        }
    }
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
