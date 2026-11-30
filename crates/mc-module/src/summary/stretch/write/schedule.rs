use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{Connection, OpenFlags};
use tokio::time::Instant;

use crate::context_db::{ContextDb, StoredCompartment, CONTEXT_BUSY_TIMEOUT};
use crate::count::Counter;
use crate::summary::index::Summaries;
use crate::summary::line::effective_budget;

use super::super::{cut_history_stretches, fingerprint, history_run, writer_input, HistoryStretch};
use super::store::{oldest_owed, Selection};

/// Anchor the in-process clock to an epoch time so timers and persisted
/// deadlines advance together. A new process anchors to its own wall clock.
pub(crate) struct Clock {
    epoch_ms: i64,
    anchor: Instant,
}

impl Clock {
    pub(crate) fn new(epoch_ms: i64) -> Self {
        Self {
            epoch_ms,
            anchor: Instant::now(),
        }
    }

    pub(crate) fn now(&self) -> i64 {
        self.epoch_ms
            .saturating_add(self.anchor.elapsed().as_millis() as i64)
    }

    pub(crate) fn deadline(&self, epoch_ms: i64) -> Instant {
        self.anchor + Duration::from_millis(epoch_ms.saturating_sub(self.epoch_ms).max(0) as u64)
    }
}

pub(crate) struct Plan {
    pub(crate) model: String,
    pub(crate) budget: u64,
    pub(crate) summaries: Summaries,
}

pub(crate) enum Checked {
    Empty,
    Wait(i64),
    Due {
        stretch: Box<HistoryStretch>,
        input: String,
    },
}

pub(crate) fn check(
    db: &ContextDb,
    owner: &SessionRef,
    plan: &Plan,
    now: i64,
) -> Result<Checked, String> {
    let (harness, session) = (&owner.harness, &owner.session);
    db.guard_history_stretch_fingerprints(harness, session)?;
    cut_history_stretches(db, harness, session, now)?;
    let stretches = db.history_stretches(harness, session)?;
    if stretches.is_empty() {
        return Ok(Checked::Empty);
    }
    // Do not hold the module's writer connection while reading the entire
    // history, or while counting it for the undated run.
    let reader = Connection::open_with_flags(&db.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    reader
        .busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(|error| error.to_string())?;
    let summaries = ContextDb::read_compartments(&reader, harness, session)?;
    // The same budget the renderer uses, so a session whose window is
    // unknown (budget 0) writes the run it would print.
    let run = history_run(
        &stretches,
        &summaries,
        effective_budget(plan.budget as f64),
        Counter::for_model(Some(&plan.model)),
        plan.summaries.undated_counts(),
    );
    Ok(match oldest_owed(run, now, db.stretch_rewrites_allowed()) {
        Selection::Empty => Checked::Empty,
        Selection::Wait(at) => Checked::Wait(at),
        Selection::Due(stretch) => match current_input(stretch, &summaries) {
            Some(input) => Checked::Due {
                stretch: Box::new(stretch.clone()),
                input,
            },
            // History changed between the guard and this read. Never send
            // text that no longer describes the cut we selected.
            None => Checked::Empty,
        },
    })
}

/// The writer input for `stretch` from `summaries`, or `None` when it no
/// longer matches the input the stretch was cut from.
fn current_input(stretch: &HistoryStretch, summaries: &[StoredCompartment]) -> Option<String> {
    let first = summaries.partition_point(|row| row.sequence < stretch.first_sequence);
    let end = summaries.partition_point(|row| row.sequence <= stretch.last_sequence);
    let input = writer_input(&summaries[first..end]);
    (fingerprint(&input) == stretch.input_fingerprint).then_some(input)
}

pub(crate) struct ChildOptions {
    pub(crate) harness: Option<String>,
    pub(crate) project_root: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) agent_id: Option<String>,
    pub(crate) keep_subagents: bool,
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
