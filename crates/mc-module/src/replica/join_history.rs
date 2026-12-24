//! The list of every finished fleet join, read from Entorhinal (the module
//! that owns project and agent ids), and the local record of a list that
//! disagrees with the joins already applied here.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::join_status::{management_read, Entry, IdChange};
use crate::{context_db::ContextDb, legacy_projects::joins, transport::SharedConsumer};

const OP: &str = "hub.join_history";
const DIVERGENCE_KEY: &str = "hub_join_history_divergence";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Form {
    Missing,
    DifferentStamp,
}

impl Form {
    /// The form as the doctor's evidence names it.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::DifferentStamp => "different_stamp",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Missing => "an applied sequence is missing",
            Self::DifferentStamp => "the applied hub or finish time differs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Divergence {
    pub seq: i64,
    pub form: Form,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct DivergenceReport {
    #[serde(flatten)]
    pub conflict: Divergence,
    pub observed_at_ms: i64,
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

#[derive(Default)]
pub(crate) struct Observation {
    // A gate read cannot look older than an applied record from a concurrent
    // mover read. Serialize reading and comparing, not the move itself.
    reading: tokio::sync::Mutex<()>,
    state: Mutex<Observed>,
}

#[derive(Default)]
struct Observed {
    last: Option<Option<Divergence>>,
    warned: bool,
    write_warned: bool,
}

impl Observation {
    pub(crate) fn conflict(&self) -> Option<Divergence> {
        self.state
            .lock()
            .expect("join history observation")
            .last
            .flatten()
    }

    fn update(&self, conn: &Connection, observed: Option<Divergence>) {
        let mut state = self.state.lock().expect("join history observation");
        if state.last == Some(observed) {
            return;
        }
        if let Some(Divergence { seq, form }) = observed.filter(|_| !state.warned) {
            state.warned = true;
            tracing::warn!(seq, form = form.description(), "ck-mc: Entorhinal's fleet join history disagrees with applied joins; its store may have been restored");
        }
        let persist = persist(conn, observed);
        state.last = Some(observed);
        if let Err(error) = persist {
            if !state.write_warned {
                state.write_warned = true;
                tracing::warn!(%error, "ck-mc: recording the last fleet join divergence for doctor failed");
            }
        }
    }
}

fn persist(conn: &Connection, observed: Option<Divergence>) -> rusqlite::Result<()> {
    let previous = last_observed(conn)?.map(|record| record.conflict);
    if observed == previous {
        return Ok(());
    }
    if let Some(conflict) = observed {
        let report = DivergenceReport {
            conflict,
            observed_at_ms: crate::memory_writes::now_ms(),
        };
        conn.execute(
            "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                DIVERGENCE_KEY,
                serde_json::to_string(&report).expect("divergence serializes")
            ],
        )?;
    } else {
        conn.execute(
            "DELETE FROM context_store_meta WHERE key = ?1",
            [DIVERGENCE_KEY],
        )?;
    }
    Ok(())
}

pub(crate) fn last_observed(conn: &Connection) -> rusqlite::Result<Option<DivergenceReport>> {
    conn.query_row(
        "SELECT value FROM context_store_meta WHERE key = ?1",
        [DIVERGENCE_KEY],
        |row| {
            let text: String = row.get(0)?;
            serde_json::from_str(&text).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        },
    )
    .optional()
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
