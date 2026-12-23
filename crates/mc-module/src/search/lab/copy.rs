//! What the searches of one review keep between them.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Instant;

use rusqlite::Connection;

use super::people::{PersonCopy, PersonCopyStats};
use super::words::SummaryWords;
use super::History;

/// When a step of a search must give up, and what it says then.
#[derive(Clone, Copy)]
pub(crate) struct Stop<'a> {
    pub(crate) deadline: Instant,
    pub(crate) message: &'a str,
}

impl Stop<'_> {
    pub(super) fn check(&self) -> Result<(), String> {
        if Instant::now() >= self.deadline {
            Err(self.message.to_owned())
        } else {
            Ok(())
        }
    }
}

/// The prepared parts of a history search: the person's messages with an index
/// of their own, and the words of the summaries.
///
/// A search first makes it level with the snapshot it reads
/// ([`HistoryCopy::sync`]), and takes every text it shows of a summary from
/// that snapshot. So it finds what it would find without the copy: a chat
/// erased since the last search is gone from this one.
#[derive(Default)]
pub(crate) struct HistoryCopy {
    people: Option<PersonCopy>,
    words: SummaryWords,
    /// The store never changes, so being level once is enough.
    frozen: bool,
    level: bool,
}

/// A [`HistoryCopy`] that is level, for the search that made it so.
#[derive(Clone, Copy)]
pub(crate) struct Prepared<'a> {
    pub(super) people: &'a Connection,
    pub(super) words: &'a SummaryWords,
    /// Search without the copy, for comparing the two.
    #[cfg(test)]
    pub(super) direct: bool,
}

impl HistoryCopy {
    pub(crate) fn of_frozen_store() -> Self {
        Self {
            frozen: true,
            ..Self::default()
        }
    }

    /// Bring the copy level with what `conn` reads now, and say what it holds
    /// of the person's messages if this was the first time.
    pub(crate) fn sync(
        &mut self,
        conn: &Connection,
        history: &History,
        stop: Stop<'_>,
    ) -> Result<Option<PersonCopyStats>, String> {
        if self.frozen && self.level {
            return Ok(None);
        }
        // An error leaves the person's messages half changed, so they go back
        // only after the last step.
        let (mut people, first) = match self.people.take() {
            Some(people) => (people, false),
            None => (PersonCopy::new()?, true),
        };
        people.sync(conn, history, stop)?;
        let people = self.people.insert(people);
        self.words.sync(
            conn,
            &history.project,
            history.sessions.iter().map(|session| session.id.as_str()),
            stop,
        )?;
        self.level = true;
        Ok(first.then_some(people.stats))
    }

    /// Run a search on the copy. SQL on it stops at the deadline too.
    pub(crate) fn search<T>(
        &mut self,
        stop: Stop<'_>,
        work: impl FnOnce(Prepared<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let people = self.people.as_mut().ok_or("the history copy isn't ready")?;
        let words = &self.words;
        crate::dreamer::lab::frozen::search_until(
            &mut people.index,
            stop.deadline,
            stop.message,
            |people| {
                work(Prepared {
                    people,
                    words,
                    #[cfg(test)]
                    direct: false,
                })
            },
        )
    }

    /// The bytes the copy holds: the person's messages, the summaries' words.
    pub(crate) fn bytes(&self) -> (usize, usize) {
        (
            self.people.as_ref().map_or(0, PersonCopy::bytes),
            self.words.bytes(),
        )
    }

    /// How many of the person's messages and of the summaries were read from
    /// the store since the copy began.
    #[cfg(test)]
    pub(crate) fn rows_read(&self) -> (usize, usize) {
        (
            self.people.as_ref().map_or(0, |people| people.read),
            self.words.read,
        )
    }
}

/// The copy of one review. One search uses it at a time.
pub(crate) struct SharedCopy {
    state: Mutex<State>,
    returned: Condvar,
}

enum State {
    Idle(Box<HistoryCopy>),
    InUse,
    Closed,
}

impl SharedCopy {
    pub(crate) fn new(copy: HistoryCopy) -> Self {
        Self {
            state: Mutex::new(State::Idle(Box::new(copy))),
            returned: Condvar::new(),
        }
    }

    /// Run `work` with the copy, waiting for another search to give it back
    /// until `stop`. A search that gives up while it makes the copy gives back
    /// the part it finished.
    pub(crate) fn with<T>(
        &self,
        stop: Stop<'_>,
        work: impl FnOnce(&mut HistoryCopy) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self.lock();
        let copy = loop {
            match std::mem::replace(&mut *state, State::InUse) {
                State::Idle(copy) => break copy,
                State::Closed => {
                    *state = State::Closed;
                    return Err("this review has ended".into());
                }
                State::InUse => {
                    stop.check()?;
                    state = self
                        .returned
                        .wait_timeout(
                            state,
                            stop.deadline.saturating_duration_since(Instant::now()),
                        )
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
        };
        drop(state);
        let mut used = Used {
            shared: self,
            copy: Some(copy),
        };
        work(used.copy.as_mut().expect("the copy is in use"))
    }

    /// Free the copy: at once, or when the search that uses it ends.
    pub(crate) fn close(&self) {
        let closed = std::mem::replace(&mut *self.lock(), State::Closed);
        self.returned.notify_all();
        drop(closed);
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        matches!(*self.lock(), State::Closed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Gives the copy back however the search ends.
struct Used<'a> {
    shared: &'a SharedCopy,
    copy: Option<Box<HistoryCopy>>,
}

impl Drop for Used<'_> {
    fn drop(&mut self) {
        let mut copy = self.copy.take().expect("the copy is in use");
        if std::thread::panicking() {
            // The panic can have left it half changed.
            *copy = HistoryCopy {
                frozen: copy.frozen,
                ..HistoryCopy::default()
            };
        }
        let mut state = self.shared.lock();
        if matches!(*state, State::InUse) {
            *state = State::Idle(copy);
        }
        drop(state);
        self.shared.returned.notify_one();
    }
}
