//! Keeper merges preserve the survivor's identity and leave a restorable source.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Transaction};
use serde_json::Value;

use super::gate::{Kind, Verdict};
use crate::memory_levels::Expiry;
use crate::memory_writes::{archive, normalized_hash, update_content, MemoryRow};

pub(super) struct Group {
    pub(super) ids: Vec<i64>,
    pub(super) graph_conflict: bool,
}

/// Determine conflicts from all final verdicts, including receipted ones on
/// restart. Removing a rejected edge before checking its neighbours would
/// let cycles and chains break differently depending on which id came first.
pub(super) fn groups(verdicts: &BTreeMap<i64, &Verdict>) -> Vec<Group> {
    let targets: BTreeSet<_> = verdicts.values().filter_map(|v| v.into).collect();
    let mut groups = BTreeMap::<i64, Group>::new();
    let mut conflicts = Vec::new();
    for (&id, verdict) in verdicts {
        let conflict = if let Some(target) = verdict.into {
            verdicts
                .get(&target)
                .is_some_and(|v| matches!(v.kind, Kind::Merge | Kind::Retire))
        } else {
            verdict.kind == Kind::Retire && targets.contains(&id)
        };
        if conflict {
            conflicts.push(Group {
                ids: vec![id],
                graph_conflict: true,
            });
            continue;
        }
        let group = groups.entry(verdict.into.unwrap_or(id)).or_insert(Group {
            ids: Vec::new(),
            graph_conflict: false,
        });
        if verdict.into.is_none() {
            group.ids.insert(0, id);
        } else {
            group.ids.push(id);
        }
    }
    conflicts.extend(groups.into_values());
    conflicts
}

/// Write a merge after its gate has passed. The caller records both rows in
/// history and advances their revisions in this same transaction. An accepted
/// merge can supply text that already passed the hard text rules. With or
/// without a new text, the survivor ends when the later of the two would.
pub(crate) fn apply(
    tx: &Transaction<'_>,
    source: &MemoryRow,
    survivor: &MemoryRow,
    decision_key: &str,
    reason: &str,
    new_text: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    archive(tx, source, Some(reason))?;
    tx.execute(
        "UPDATE memories SET superseded_by_memory_id=?2, updated_at=?3 WHERE id=?1",
        params![source.id, survivor.id, now],
    )?;
    tx.execute(
        "INSERT INTO memory_successor_links(source_id, successor_id, decision_key) VALUES (?1,?2,?3)",
        params![source.id, survivor.id, decision_key],
    )?;
    if let Some(text) = new_text {
        update_content(tx, survivor.id, text, &normalized_hash(text))?;
    }
    Expiry::replacing_rows(tx, &[source.id, survivor.id])?.write(tx, survivor.id)?;
    let mut merged_from = BTreeSet::from([source.id]);
    for memory in [source, survivor] {
        if let Some(prior) = memory
            .merged_from
            .as_deref()
            .and_then(|json| serde_json::from_str::<Vec<Value>>(json).ok())
        {
            merged_from.extend(prior.iter().filter_map(Value::as_i64));
        }
    }
    tx.execute(
        "UPDATE memories SET merged_from=?2, updated_at=?3 WHERE id=?1",
        params![survivor.id, serde_json::json!(merged_from).to_string(), now],
    )?;
    Ok(())
}
