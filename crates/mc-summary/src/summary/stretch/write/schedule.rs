use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{Connection, OpenFlags};

use crate::context_db::{ContextDb, StoredCompartment, CONTEXT_BUSY_TIMEOUT};
use crate::count::Counter;
use crate::summary::index::Summaries;
use crate::summary::line::effective_budget;

use super::super::{cut_history_stretches, fingerprint, history_run, writer_input, HistoryStretch};
use super::store::{oldest_owed, Selection};

/// The longest [`Clock::reach`] sleeps before it reads the clock again.
const CLOCK_CHECK: Duration = Duration::from_secs(60);

/// The wall clock. Stored times and retries are in its milliseconds. A count
/// from the module's start would not do: the clocks that measure passed time
/// stand still while the computer sleeps, so after some nights it would be
/// days behind.
#[derive(Clone)]
pub(crate) struct Clock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl Clock {
    pub(crate) fn new(wall: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(wall))
    }

    /// A clock that starts at `epoch_ms` and passes as tokio's does, so a test
    /// that moves tokio's paused clock moves stored times with it.
    #[cfg(test)]
    pub(crate) fn with_tokio(epoch_ms: i64) -> Self {
        let start = tokio::time::Instant::now();
        Self::new(move || epoch_ms.saturating_add(start.elapsed().as_millis() as i64))
    }

    pub(crate) fn now(&self) -> i64 {
        (self.0)()
    }

    /// Wait until the clock reads `epoch_ms`. Tokio's clock stands still while
    /// the computer sleeps, so one sleep over the whole wait would end late by
    /// as long as the computer slept.
    pub(crate) async fn reach(&self, epoch_ms: i64) {
        loop {
            let left = epoch_ms.saturating_sub(self.now());
            if left <= 0 {
                return;
            }
            tokio::time::sleep(CLOCK_CHECK.min(Duration::from_millis(left as u64))).await;
        }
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
    crate::summary::stretch::guard_history_stretch_fingerprints(db, harness, session)?;
    cut_history_stretches(db, harness, session, now)?;
    let stretches = crate::summary::stretch::history_stretches(db, harness, session)?;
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
