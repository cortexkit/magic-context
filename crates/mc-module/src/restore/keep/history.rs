use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::{evidence, memories::Numbers, records, Result};

#[derive(Default)]
struct Carried {
    memories: Numbers,
    history: Vec<i64>,
}

/// Carry newly copied memories' journal provenance, including replica edits
/// that did not have a history row. Existing backup memories keep their history.
pub(super) fn carry(
    conn: &Connection,
    run: &str,
    copied: &Numbers,
) -> Result<BTreeMap<String, String>> {
    let mut decisions = BTreeMap::<String, Carried>::new();
    let mut history =
        conn.prepare_cached("SELECT decision_key, id FROM memory_history WHERE memory_id=?1")?;
    for (&old, &here) in copied {
        mc_db::keeper_protect::carry_replica_edit(conn, old, here)?;
        let mut rows = history.query([here])?;
        while let Some(row) = rows.next()? {
            let info = decisions.entry(row.get(0)?).or_default();
            info.memories.insert(old, here);
            info.history.push(row.get(1)?);
        }
    }
    if decisions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let prefix = format!("carried:{run}:");
    let mut taken: BTreeSet<String> = conn.prepare_cached(
        "SELECT decision_key FROM main.memory_history WHERE instr(decision_key, ?1)=1
         UNION SELECT decision_key FROM main.memory_journal WHERE instr(decision_key, ?1)=1
         UNION SELECT decision_key FROM main.memory_decision_receipts WHERE instr(decision_key, ?1)=1",
    )?.query_map([&prefix], |row| row.get(0))?.filter_map(records::lookup).collect::<rusqlite::Result<_>>()?;
    let mut candidates = (1..).map(|id| format!("{prefix}{id}"));
    let mut renamed = BTreeMap::new();
    for (key, info) in decisions {
        let journal = Journal::read(conn, &key)?;
        let backup_journal: bool = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM main.memory_journal WHERE decision_key=?1)",
            )?
            .query_row([&key], |r| r.get(0))?;
        let new_key = if journal.is_some() || backup_journal {
            candidates
                .find(|candidate| taken.insert(candidate.clone()))
                .expect("decision keys remain available")
        } else {
            key.clone()
        };
        let alias = rewrite_history(conn, &info, &key, &new_key, journal.is_some())?;
        if let Some(journal) = journal {
            journal.insert(conn, &info.memories, &key, &new_key, alias.as_deref())?;
        }
        if key != new_key {
            renamed.insert(key, new_key);
        }
    }
    Ok(renamed)
}

fn rewrite_history(
    conn: &Connection,
    info: &Carried,
    old_key: &str,
    new_key: &str,
    will_journal: bool,
) -> Result<Option<String>> {
    let mut read = conn.prepare_cached(
        "SELECT evidence_json, source_ids_json, before_json, after_json FROM memory_history WHERE id=?1",
    )?;
    let mut update = conn.prepare_cached(
        "UPDATE memory_history SET decision_key=?2, evidence_json=?3, source_ids_json=?4,
             before_json=?5, after_json=?6 WHERE id=?1",
    )?;
    let mut alias = None;
    for id in &info.history {
        let (mut text, sources, before, after): (String, String, Option<String>, Option<String>) =
            read.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        if text != "[]" {
            let linked = match parse(Some(&text)) {
                Some(value) => evidence::retained_key(conn, old_key, &value)?,
                None => None,
            };
            let keep = linked.as_ref().is_some_and(|linked| {
                old_key == new_key
                    || (will_journal && alias.as_ref().is_none_or(|alias| alias == linked))
            });
            if keep {
                alias = linked;
            } else {
                text = "[]".into();
            }
        }
        let mut sources = parse(Some(&sources)).unwrap_or_default();
        remap_list(&mut sources, &info.memories);
        let rewrite = |text: Option<&str>| {
            let mut value = parse(text)?;
            if let Some(snapshot) = value.get_mut("snapshot") {
                remap_snapshot(snapshot, &info.memories);
            }
            Some(value.to_string())
        };
        update.execute(params![
            id,
            new_key,
            text,
            sources.to_string(),
            rewrite(before.as_deref()),
            rewrite(after.as_deref())
        ])?;
    }
    Ok(alias)
}

fn parse(text: Option<&str>) -> Option<Value> {
    serde_json::from_str(text?).ok()
}

fn remap_id(value: &Value, ids: &Numbers) -> Option<i64> {
    ids.get(&value.as_i64()?).copied()
}

fn remap_list(value: &mut Value, ids: &Numbers) {
    *value = Value::Array(
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|old| remap_id(old, ids).map(Value::from))
            .collect(),
    );
}

fn remap_snapshot(snapshot: &mut Value, ids: &Numbers) {
    for field in ["id", "supersededByMemoryId", "overridesMemoryId"] {
        if let Some(value) = snapshot.get_mut(field) {
            *value = json!(remap_id(value, ids));
        }
    }
    if let Some(merged) = snapshot.get_mut("mergedFrom") {
        let mut list = parse(merged.as_str()).unwrap_or_default();
        remap_list(&mut list, ids);
        *merged = if list == json!([]) {
            Value::Null
        } else {
            json!(list.to_string())
        };
    }
}

struct Journal {
    project: String,
    operation: String,
    receipt: String,
    at: i64,
    before: Option<String>,
    after: Option<String>,
}

impl Journal {
    fn read(conn: &Connection, key: &str) -> rusqlite::Result<Option<Self>> {
        conn.prepare_cached(
            "SELECT project_path, operation, receipt_json, applied_at,
                    CASE WHEN typeof(before_json)='text' THEN before_json END,
                    CASE WHEN typeof(after_json)='text' THEN after_json END
             FROM import_source.memory_journal WHERE decision_key=?1
               AND typeof(project_path)='text' AND typeof(operation)='text'
               AND typeof(receipt_json)='text' AND typeof(applied_at)='integer'",
        )?
        .query_row([key], |r| {
            Ok(Self {
                project: r.get(0)?,
                operation: r.get(1)?,
                receipt: r.get(2)?,
                at: r.get(3)?,
                before: r.get(4)?,
                after: r.get(5)?,
            })
        })
        .optional()
    }

    fn insert(
        self,
        conn: &Connection,
        ids: &Numbers,
        old_key: &str,
        new_key: &str,
        alias: Option<&str>,
    ) -> Result<()> {
        let mut alias = alias.map(str::to_owned);
        let mut decision = |text| -> Result<Option<String>> {
            let Some(mut value) = parse(text).filter(Value::is_object) else {
                return Ok(None);
            };
            value["decisionKey"] = json!(new_key);
            remap_fields(&mut value, ids);
            for field in ["rows", "mappings"] {
                if let Some(rows) = value.get_mut(field).and_then(Value::as_array_mut) {
                    rows.retain_mut(|row| {
                        let Some(id) = remap_id(&row["memoryId"], ids) else {
                            return false;
                        };
                        row["memoryId"] = json!(id);
                        if field == "rows" {
                            for side in ["before", "after"] {
                                if let Some(snapshot) = row.get_mut(side) {
                                    remap_snapshot(snapshot, ids);
                                }
                            }
                        }
                        true
                    });
                }
            }
            if let Some(evidence) = value.get_mut("evidence").filter(|e| **e != json!([])) {
                let linked = evidence::retained_key(conn, old_key, evidence)?;
                if linked
                    .as_ref()
                    .is_some_and(|linked| alias.as_ref().is_none_or(|alias| alias == linked))
                {
                    alias = linked;
                } else {
                    *evidence = json!([]);
                }
            }
            Ok(Some(value.to_string()))
        };
        let before = decision(self.before.as_deref())?;
        let after = decision(self.after.as_deref())?;
        let mut receipt = parse(Some(&self.receipt))
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        remap_fields(&mut receipt, ids);
        let fields = receipt.as_object_mut().expect("the receipt is an object");
        for field in ["evidence", "originalEvidence", "restoredDecisionKey"] {
            fields.remove(field);
        }
        if let Some(alias) = alias {
            // Retirement follows this link to find the carried quote when the
            // backup chat is deleted. This receipt never authorizes an undo.
            fields.insert("restoredDecisionKey".into(), json!(alias));
        }
        conn.prepare_cached(
            "INSERT INTO main.memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json, after_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?.execute(params![self.project, new_key, self.operation, receipt.to_string(), self.at, before, after])?;
        Ok(())
    }
}

fn remap_fields(value: &mut Value, ids: &Numbers) {
    for field in ["memoryId", "survivorId"] {
        if let Some(id) = value.get_mut(field) {
            *id = json!(remap_id(id, ids));
        }
    }
    for field in ["memoryIds", "sourceIds", "supersededIds"] {
        if let Some(value) = value.get_mut(field) {
            remap_list(value, ids);
        }
    }
}
