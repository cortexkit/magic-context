//! Persist the memory pack that gave a keeper child the facts it submitted.

use rusqlite::{params, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::session::{display, Key};
use crate::dreamer::lab::facts::{self, Fact};

#[derive(Default, Deserialize, Serialize)]
struct Bound {
    #[serde(default)]
    pack_digest: String,
    facts: Vec<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    discard_reported: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Bound(Bound),
    Legacy(Vec<Value>),
}

fn read(raw: &str) -> Result<Bound, String> {
    match serde_json::from_str(raw).map_err(display)? {
        Stored::Bound(bound) => Ok(bound),
        Stored::Legacy(facts) => Ok(Bound {
            facts,
            ..Bound::default()
        }),
    }
}

/// Replay only facts written under this digest. Clear rejected facts and
/// return the count for the pass's first discard notice, even after restart.
pub(super) fn load(
    tx: &Transaction<'_>,
    run: &str,
    digest: &str,
) -> Result<(Vec<Fact>, Option<usize>), String> {
    let rows = {
        let mut stmt = tx.prepare_cached(
            "SELECT session_index, facts_json FROM keeper_sessions WHERE run_id=?1 AND facts_json<>'[]' ORDER BY session_index",
        ).map_err(display)?;
        let rows = stmt
            .query_map([run], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(display)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(display)?
    };
    let mut found = Vec::new();
    let mut dropped = Vec::new();
    let mut count = 0;
    let mut reported = false;
    for (index, raw) in rows {
        let bound = read(&raw)?;
        reported |= bound.discard_reported;
        if bound.pack_digest == digest {
            for value in bound.facts {
                facts::replace(&mut found, Fact::parse(&value)?);
            }
        } else if !bound.facts.is_empty() {
            count += bound.facts.len();
            dropped.push((index, bound.discard_reported));
        }
    }
    let notice = (!reported && count > 0).then_some(count);
    for (offset, (index, had_marker)) in dropped.into_iter().enumerate() {
        let raw = if had_marker || (offset == 0 && notice.is_some()) {
            serde_json::to_string(&Bound {
                discard_reported: true,
                ..Bound::default()
            })
            .map_err(display)?
        } else {
            "[]".into()
        };
        tx.execute(
            "UPDATE keeper_sessions SET facts_json=?3 WHERE run_id=?1 AND session_index=?2",
            params![run, index, raw],
        )
        .map_err(display)?;
    }
    found.sort_by(|left, right| right.when.cmp(&left.when));
    Ok((found, notice))
}

pub(super) fn save(
    tx: &Transaction<'_>,
    key: &Key,
    digest: &str,
    fact: Fact,
) -> Result<(), String> {
    let raw: String = tx.query_row(
        "SELECT facts_json FROM keeper_sessions WHERE run_id=?1 AND session_index=?2 AND status='started'",
        params![key.run, key.index], |r| r.get(0),
    ).map_err(display)?;
    let bound = read(&raw)?;
    if bound.pack_digest != digest && !bound.facts.is_empty() {
        return Err("the keeper's memory pack changed".into());
    }
    let mut list = bound
        .facts
        .into_iter()
        .map(|value| Fact::parse(&value))
        .collect::<Result<Vec<_>, _>>()?;
    facts::replace(&mut list, fact);
    list.sort_by(|left, right| right.when.cmp(&left.when));
    list.truncate(facts::MAX_CARRIED);
    let raw = serde_json::to_string(&Bound {
        pack_digest: digest.into(),
        facts: list
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(display)?,
        discard_reported: bound.discard_reported,
    })
    .map_err(display)?;
    tx.execute(
        "UPDATE keeper_sessions SET facts_json=?3 WHERE run_id=?1 AND session_index=?2",
        params![key.run, key.index, raw],
    )
    .map_err(display)?;
    Ok(())
}
