//! What the stores hold of a chat when its worker starts it.
//!
//! A chat whose saved state or summaries can't be read is not a chat without
//! any. Nothing starts from such a read: the job that needed it waits, in
//! order, with those behind it, or is refused, and nothing is saved.

use super::*;
use crate::{context_db::StoredCompartment, store::Durable};

/// How long a chat waits before its stores are read again, when no job asks
/// earlier: this long after the first failure, then twice as long each time,
/// up to [`LONGEST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// What a chat starts from, once every part of it could be read.
pub(super) struct Stored {
    /// `None` for a chat the store has no row of.
    pub(super) state: Option<Durable>,
    /// Every summary of the chat; `None` when its start needs none of them,
    /// or without `mc.db`.
    pub(super) summaries: Option<Vec<StoredCompartment>>,
}

/// Whether `job` starts the chat from the stores, or has to wait behind a
/// job that does. `held` is the session the worker has, `waiting` whether
/// earlier jobs wait for the stores.
pub(super) fn needs(job: &Job, held: Option<&Session>, waiting: bool) -> bool {
    if held.is_some_and(Session::compacting) {
        return false;
    }
    match job {
        // A session that so far only called tools has no state yet.
        Job::Setup(..) => true,
        Job::Tool { .. }
        | Job::Command { .. }
        | Job::Recent { .. }
        | Job::SwitchWrapup(_)
        | Job::ResumeWrapup
        | Job::WrapupStop(..) => held.is_none() || waiting,
        Job::Notice(_) | Job::Ride(..) | Job::SummaryFinished(..) | Job::AccountWait(_) => waiting,
        _ => false,
    }
}

/// Read what `job` starts the chat from. With jobs waiting all of it is read,
/// because once this succeeds they run before `job`.
pub(super) fn read_for<C>(
    inner: &Inner<C>,
    key: &SessionRef,
    job: &Job,
    waiting: bool,
) -> Option<Stored> {
    read(inner, key, |state| match job {
        _ if waiting => true,
        // A first Setup shows the summaries of a chat that came without its
        // state.
        Job::Setup(..) => true,
        Job::WrapupStop(..) => false,
        _ => state.is_some(),
    })
}

fn read<C>(
    inner: &Inner<C>,
    key: &SessionRef,
    with_summaries: impl FnOnce(&Option<Durable>) -> bool,
) -> Option<Stored> {
    let read = || -> Result<Stored, String> {
        let state = match &inner.store {
            Some(store) => store.restore_state(key)?,
            None => None,
        };
        let summaries = match &inner.db {
            Some(db) if with_summaries(&state) => {
                Some(db.compartments(&key.harness, &key.session)?)
            }
            _ => None,
        };
        Ok(Stored { state, summaries })
    };
    read()
        .inspect_err(|error| {
            tracing::warn!(
                runner = %key.runner,
                harness = %key.harness,
                session = %key.session,
                %error,
                "ck-mc: session: its saved state or summaries can't be read; nothing runs on it and nothing is saved until a read succeeds"
            );
        })
        .ok()
}

/// Whether the jobs waiting for the stores can run now.
pub(super) fn readable<C>(inner: &Inner<C>, key: &SessionRef, held: Option<&mut Session>) -> bool {
    match held.filter(|session| session.compacting()) {
        Some(session) => session.summaries_ready(),
        None => read(inner, key, |_| true).is_some(),
    }
}

/// When the stores are read again for the jobs that wait for them. A chat
/// whose Setup waits may get no other job, so waiting for the next one could
/// take for ever.
#[derive(Default)]
pub(super) struct Again {
    at: Option<tokio::time::Instant>,
    pause: Duration,
}

impl Again {
    /// The next try, while jobs wait. Once none does, the pause starts over.
    pub(super) fn due(&mut self, waiting: bool) -> Option<tokio::time::Instant> {
        if !waiting {
            *self = Self::default();
        } else if self.at.is_none() {
            self.pause = (self.pause * 2).clamp(FIRST_PAUSE, LONGEST_PAUSE);
            self.at = Some(tokio::time::Instant::now() + self.pause);
        }
        self.at
    }

    pub(super) fn tried(&mut self) {
        self.at = None;
    }
}

/// The refusal of a person's command on a chat whose stores can't be read.
pub(super) fn unreadable_command() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "store_unavailable",
        "The session's history can't be read right now; try again shortly.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_chat_that_cannot_be_read_is_tried_less_and_less_often() {
        let mut again = Again::default();
        let mut pauses = Vec::new();
        for _ in 0..8 {
            let now = tokio::time::Instant::now();
            let due = again.due(true).expect("a waiting job is tried again");
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(again.due(true), Some(due), "other jobs do not put it off");
            pauses.push((due - now).as_secs());
            again.tried();
        }
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(again.due(false), None, "nothing waits");
        let now = tokio::time::Instant::now();
        assert_eq!(again.due(true), Some(now + FIRST_PAUSE));
    }
}
