//! The list of every finished fleet join, read from Entorhinal (the module
//! that owns project and agent ids), and the local record of a list that
//! disagrees with the joins already applied here.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::join_status::{management_read, Entry, IdChange};
use crate::{context_db::ContextDb, legacy_projects::joins, transport::SharedConsumer};

const OP: &str = "hub.join_history";
pub(crate) use crate::context_db::join_history::{last_observed, Divergence, Form};

#[async_trait]
pub(crate) trait JoinHistoryReader: Send + Sync {
    /// Unknown is not an empty history.
    async fn read(&self) -> Option<Vec<FinishedJoin>>;
}

pub(crate) struct EntorhinalJoinHistory(pub SharedConsumer);

#[async_trait]
impl JoinHistoryReader for EntorhinalJoinHistory {
    async fn read(&self) -> Option<Vec<FinishedJoin>> {
        management_read(&self.0, OP, "hub-join-history", decode).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinishedJoin {
    pub seq: i64,
    pub hub_id: String,
    pub done_at_ms: i64,
    #[serde(deserialize_with = "strict_changes")]
    pub id_changes: Vec<IdChange>,
}

impl FinishedJoin {
    pub(crate) fn same_stamp(&self, other: &Self) -> bool {
        self.seq == other.seq && self.hub_id == other.hub_id && self.done_at_ms == other.done_at_ms
    }
}

fn strict_changes<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<IdChange>, D::Error> {
    // History can direct writes, so unlike status it cannot ignore new
    // fields. Give the same entry type a strict Serde definition here.
    #[derive(Deserialize)]
    #[serde(
        remote = "Entry",
        tag = "kind",
        rename_all = "snake_case",
        deny_unknown_fields
    )]
    enum StrictEntry {
        Project {
            old_id: String,
            new_id: String,
        },
        Agent {
            old_id: String,
            new_id: String,
        },
        AgentName {
            agent_id: String,
            old_name: String,
            new_name: String,
        },
    }
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Change(#[serde(with = "StrictEntry")] Entry);

    Vec::<Change>::deserialize(input)?
        .into_iter()
        .filter_map(|Change(entry)| entry.into_id_change().transpose())
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    result: History,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    // Required on the wire, but a process restart says nothing about the list.
    #[serde(rename = "incarnation")]
    _incarnation: String,
    joins: Vec<FinishedJoin>,
}

pub(crate) fn decode(bytes: &[u8]) -> Option<Vec<FinishedJoin>> {
    let joins = serde_json::from_slice::<Reply>(bytes).ok()?.result.joins;
    let mut previous = 0;
    for join in &joins {
        if join.seq <= previous
            || join.hub_id.is_empty()
            || join.id_changes.iter().any(|pair| {
                pair.old_id.is_empty() || pair.new_id.is_empty() || pair.old_id == pair.new_id
            })
        {
            return None;
        }
        previous = join.seq;
    }
    Some(joins)
}

fn divergence(history: &[FinishedJoin], recorded: &[FinishedJoin]) -> Option<Divergence> {
    recorded.iter().find_map(|applied| {
        let form = match history.binary_search_by_key(&applied.seq, |join| join.seq) {
            Ok(index) if history[index].same_stamp(applied) => return None,
            Ok(_) => Form::DifferentStamp,
            Err(_) => Form::Missing,
        };
        Some(Divergence {
            seq: applied.seq,
            form,
        })
    })
}

pub(crate) struct Checked {
    pub history: Vec<FinishedJoin>,
    pub recorded: Vec<FinishedJoin>,
    pub conflict: Option<Divergence>,
}

pub(crate) async fn checked(
    reader: &dyn JoinHistoryReader,
    db: &Arc<ContextDb>,
) -> Option<Checked> {
    let _reading = db.join_history.reading.lock().await;
    let history = reader.read().await?;
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        db.with_connection(|conn| {
            let recorded = joins::recorded(conn)?;
            let conflict = divergence(&history, &recorded);
            db.join_history.update(conn, conflict);
            Ok::<_, rusqlite::Error>(Checked {
                history,
                recorded,
                conflict,
            })
        })
    })
    .await
    .ok()?
    .ok()
}

#[cfg(test)]
mod tests;
