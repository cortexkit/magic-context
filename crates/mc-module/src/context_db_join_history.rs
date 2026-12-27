//! The observed disagreement between the store and fleet join history.

use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

const DIVERGENCE_KEY: &str = "hub_join_history_divergence";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Form {
    Missing,
    DifferentStamp,
}

impl Form {
    /// The form as `ck doctor` names it in its evidence.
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

#[derive(Default)]
pub(crate) struct Observation {
    // A gate read cannot look older than an applied record from a concurrent
    // mover read. Serialize reading and comparing, not the move itself.
    pub(crate) reading: tokio::sync::Mutex<()>,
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

    pub(crate) fn update(&self, conn: &Connection, observed: Option<Divergence>) {
        let mut state = self.state.lock().expect("join history observation");
        if state.last == Some(observed) {
            return;
        }
        if let Some(Divergence { seq, form }) = observed.filter(|_| !state.warned) {
            state.warned = true;
            tracing::warn!(target: "mc_module::replica::join_history", seq, form = form.description(), "ck-mc: Entorhinal's fleet join history disagrees with applied joins; its store may have been restored");
        }
        let persist = persist(conn, observed);
        state.last = Some(observed);
        if let Err(error) = persist {
            if !state.write_warned {
                state.write_warned = true;
                tracing::warn!(target: "mc_module::replica::join_history", %error, "ck-mc: recording the last fleet join divergence for doctor failed");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_db::ContextDb;

    #[test]
    fn join_history_warns_once_per_observer_even_if_the_conflict_changes() {
        let conn = ContextDb::fresh_in_memory();
        let observer = Observation::default();
        let missing = Some(Divergence {
            seq: 1,
            form: Form::Missing,
        });
        let changed = Some(Divergence {
            seq: 2,
            form: Form::DifferentStamp,
        });
        let ((), text) = crate::test_log::logged(|| {
            observer.update(&conn, missing);
            observer.update(&conn, missing);
            observer.update(&conn, changed);
            observer.update(&conn, None);
            observer.update(&conn, changed);
            Observation::default().update(&conn, changed);
        });
        assert_eq!(
            text.matches("its store may have been restored").count(),
            2,
            "{text}"
        );
    }
}
