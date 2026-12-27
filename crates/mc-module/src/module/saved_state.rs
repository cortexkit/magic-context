//! What the stores hold of a chat when its worker starts it.
//!
//! A chat whose saved state or summaries can't be read is not a chat without
//! any. Nothing starts from such a read: the job that needed it waits, in
//! order, with those behind it, or is refused, and nothing is saved.
//!
//! The wait has an end, or the jobs of a chat whose store never answers again
//! would pile up in memory: a damaged file ends it at once, any other fault
//! after [`LONGEST_WAIT`]. The chat is then as after a crash that lost its
//! queued jobs. Its next notice is answered `setup_required`, and the Setup
//! the runner sends reads the stores afresh.

use super::*;
use crate::{
    context_db::ReadableSummaries,
    store::{Durable, StoreFault},
};

/// How long a chat waits before its stores are read again, when no job asks
/// earlier: this long after the first failure, then twice as long each time,
/// up to [`LONGEST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// How long jobs wait for stores that may answer again.
const LONGEST_WAIT: Duration = Duration::from_secs(10 * 60);

/// What a chat starts from, once every part of it could be read.
pub(super) struct Stored {
    /// `None` for a chat the store has no row of.
    pub(super) state: Option<Durable>,
    /// Every summary of the chat; `None` when its start needs none of them,
    /// or without `mc.db`.
    pub(super) summaries: Option<ReadableSummaries>,
}

/// The stores gave no answer to a chat's start.
pub(super) struct Unreadable {
    pub(super) fault: StoreFault,
    /// It was the saved state that could not be read, not the summaries.
    state: bool,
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
        | Job::ResumeWrapup { .. }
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
) -> Result<Stored, Unreadable> {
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
) -> Result<Stored, Unreadable> {
    let read = || -> Result<Stored, Unreadable> {
        let state = match &inner.store {
            Some(store) => store
                .restore_state(key)
                .map_err(|fault| Unreadable { fault, state: true })?,
            None => None,
        };
        let summaries = match &inner.db {
            Some(db) if with_summaries(&state) => Some(
                db.readable_summaries(&key.harness, &key.session)
                    .map_err(|fault| Unreadable {
                        fault,
                        state: false,
                    })?,
            ),
            _ => None,
        };
        Ok(Stored { state, summaries })
    };
    match read() {
        Ok(stored) => {
            inner.given_up.lock().expect("chats given up").remove(key);
            Ok(stored)
        }
        Err(unreadable) => {
            tracing::warn!(
                runner = %key.runner,
                harness = %key.harness,
                session = %key.session,
                error = %unreadable.fault,
                "ck-mc: session: its saved state or summaries can't be read; nothing runs on it and nothing is saved until a read succeeds"
            );
            Err(unreadable)
        }
    }
}

/// Whether the jobs waiting for the stores can run now.
pub(super) fn readable<C>(
    inner: &Inner<C>,
    key: &SessionRef,
    held: Option<&mut Session>,
) -> Result<(), StoreFault> {
    match held.filter(|session| session.compacting()) {
        Some(session) => session.ready_summaries(),
        None => read(inner, key, |_| true)
            .map(drop)
            .map_err(|unreadable| unreadable.fault),
    }
}

/// Whether `job` is served although the chat's saved state can't be read.
/// `ctx_search` and `ctx_memory` work on what the project stores, and a chat
/// that only calls tools has no saved state to wait for. The store can't say
/// now which kind of chat this is, so only one that this process never set up
/// is taken for one that only calls tools.
pub(super) fn needs_no_state<C>(
    inner: &Inner<C>,
    key: &SessionRef,
    job: &Job,
    unreadable: &Unreadable,
    waiting: bool,
) -> bool {
    unreadable.state
        && !waiting
        && matches!(job, Job::Tool { name, .. } if matches!(name.as_str(), "ctx_search" | "ctx_memory"))
        && !inner
            .set_up
            .lock()
            .expect("setup sessions")
            .contains_key(key)
        && !inner.given_up.lock().expect("chats given up").contains(key)
}

/// End the jobs that wait for stores no longer waited for; how many ended. A
/// person's stop is the exception: it goes on waiting while the store may
/// still answer, or the "Summarize history" it stopped would start again. One
/// is enough, and the newest holds the mark that counts.
pub(super) fn end_waiting(unread: &mut VecDeque<Job>, damaged: bool) -> usize {
    let waited = unread.len();
    let stop = unread
        .iter()
        .rposition(|job| matches!(job, Job::WrapupStop(..)))
        .filter(|_| !damaged)
        .and_then(|at| unread.remove(at));
    unread.clear();
    unread.extend(stop);
    waited - unread.len()
}

/// Forget the chat's Setup, so the runner sends another: the jobs that ended
/// with it are ones the runner believes ck-mc holds. A newer Setup may be in
/// the queue already, and then stands.
pub(super) fn forget_setup<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Inner<C>,
    key: &SessionRef,
    receiver: &mut mpsc::UnboundedReceiver<Job>,
    ready: &mut VecDeque<Job>,
) {
    inner
        .given_up
        .lock()
        .expect("chats given up")
        .insert(key.clone());
    // A Setup is recorded and queued under this lock.
    let mut set_up = inner.set_up.lock().expect("setup sessions");
    while let Ok(job) = receiver.try_recv() {
        ready.push_back(job);
    }
    if !ready.iter().any(|job| matches!(job, Job::Setup(..))) {
        Module::<C>::forget_setup(inner, &mut set_up, key, SessionDrop::Idle);
    }
}

/// When the stores are read again for the jobs that wait for them. A chat
/// whose Setup waits may get no other job, so waiting for the next one could
/// take for ever.
#[derive(Default)]
pub(super) struct Again {
    at: Option<tokio::time::Instant>,
    pause: Duration,
    /// The first read that failed since jobs wait.
    since: Option<tokio::time::Instant>,
    given_up: Option<GivenUp>,
}

/// The jobs have waited long enough.
#[derive(Clone, Copy)]
pub(super) struct GivenUp {
    /// The file is damaged, so the store will not answer later either.
    pub(super) damaged: bool,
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

    pub(super) fn failed(&mut self, damaged: bool) {
        let now = tokio::time::Instant::now();
        let since = *self.since.get_or_insert(now);
        self.given_up = (damaged || now - since >= LONGEST_WAIT).then_some(GivenUp { damaged });
    }

    /// Whether the last failed read ended the wait. The next one starts anew.
    pub(super) fn take_given_up(&mut self) -> Option<GivenUp> {
        let given_up = self.given_up?;
        *self = Self::default();
        Some(given_up)
    }
}

/// What a tool call or a person's command on a chat whose stores can't be
/// read is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// The store may answer again any moment.
    ForNow,
    /// It has not answered for [`LONGEST_WAIT`].
    Unreadable,
    Damaged,
}

impl Refused {
    pub(super) fn of<C>(inner: &Inner<C>, key: &SessionRef, damaged: bool) -> Self {
        if damaged {
            Self::Damaged
        } else if inner.given_up.lock().expect("chats given up").contains(key) {
            Self::Unreadable
        } else {
            Self::ForNow
        }
    }

    pub(super) fn tool(self) -> ModuleError {
        ModuleError::Tool(
            match self {
                Self::ForNow => "Magic Context can't read this session's history right now; try again shortly.",
                Self::Unreadable => "Magic Context can't read this session's stored history. It has failed for more than ten minutes, so another call now will most likely fail too.",
                Self::Damaged => "Magic Context can't read this session's stored history: the file it is in is damaged. Another call will fail too.",
            }
            .into(),
        )
    }

    pub(super) fn command(self) -> subc_protocol::ErrorBody {
        subc_protocol::ErrorBody::new(
            "store_unavailable",
            match self {
                Self::ForNow => "The session's history can't be read right now; try again shortly.",
                Self::Unreadable => "The session's stored history can't be read.",
                Self::Damaged => "The session's stored history is damaged and can't be read.",
            },
        )
    }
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

    #[tokio::test(start_paused = true)]
    async fn a_wait_ends_after_ten_minutes_or_at_once_for_a_damaged_file() {
        let mut again = Again::default();
        again.failed(false);
        assert!(again.take_given_up().is_none());
        tokio::time::sleep(LONGEST_WAIT - Duration::from_secs(1)).await;
        again.failed(false);
        assert!(again.take_given_up().is_none());
        tokio::time::sleep(Duration::from_secs(1)).await;
        again.failed(false);
        assert!(again.take_given_up().is_some_and(|end| !end.damaged));
        assert!(again.take_given_up().is_none(), "the next wait starts anew");
        again.failed(false);
        assert!(again.take_given_up().is_none());
        again.failed(true);
        assert!(again.take_given_up().is_some_and(|end| end.damaged));
    }
}
