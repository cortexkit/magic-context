//! Waiting for an agent write to acquire the context store's write lock.

use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use tokio::time::{sleep_until, Instant};

use crate::context_db::WriteBeginError;

const BUDGET: Duration = Duration::from_secs(3);
const BUSY_REPLY: &str = "The context store is busy right now; nothing was saved. You can try the same call again shortly.";

#[cfg(test)]
thread_local! {
    /// A current-thread test can tell when a tool has released the connection
    /// and is about to pause, without guessing how long the first try took.
    pub(crate) static AT_PAUSE: std::cell::RefCell<Option<tokio::sync::oneshot::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug)]
pub(crate) enum Error {
    BeginBusy(rusqlite::Error),
    Other(String),
}

impl From<WriteBeginError> for Error {
    fn from(error: WriteBeginError) -> Self {
        match error {
            WriteBeginError::Busy(error) => Self::BeginBusy(error),
            WriteBeginError::Other(error) => error.to_string().into(),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        error.to_string().into()
    }
}

impl From<String> for Error {
    fn from(text: String) -> Self {
        Self::Other(text)
    }
}

impl From<&str> for Error {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Error {
    pub(crate) fn text(self) -> String {
        match self {
            Self::BeginBusy(error) => error.to_string(),
            Self::Other(text) => text,
        }
    }
}

/// One tool call's wait budget. A call with separate write transactions runs
/// each of them separately: only the step that has not started can be retried.
#[derive(Default)]
pub(crate) struct Wait {
    waited: Duration,
    tries: u32,
    was_busy: bool,
}

impl Wait {
    /// `attempt` takes and releases the connection each time, and reports
    /// `BeginBusy` only before its one write transaction has started.
    pub(crate) async fn transaction<T>(
        &mut self,
        mut attempt: impl FnMut() -> Result<T, Error>,
    ) -> Result<T, String> {
        let start = Instant::now();
        let deadline = start + BUDGET.saturating_sub(self.waited);
        let mut pauses = [5, 10, 25].into_iter().chain(std::iter::repeat(50));
        let mut busy = false;
        loop {
            let now = Instant::now();
            if busy && now >= deadline {
                self.waited += (now - start).min(deadline - start);
                return Err(BUSY_REPLY.into());
            }
            self.tries += 1;
            match attempt() {
                Err(Error::BeginBusy(_)) => {
                    busy = true;
                    self.was_busy = true;
                    #[cfg(test)]
                    if let Some(reached) = AT_PAUSE.take() {
                        let _ = reached.send(());
                    }
                    let pause = Duration::from_millis(pauses.next().expect("infinite pauses"));
                    sleep_until(deadline.min(Instant::now() + pause)).await;
                }
                result => {
                    if busy {
                        self.waited += now - start;
                    }
                    return result.map_err(Error::text);
                }
            }
        }
    }

    pub(crate) fn log(self, tool: &str, key: &SessionRef, saved: bool) {
        if self.was_busy {
            tracing::info!(
                tool,
                session = %key.session,
                waited_ms = self.waited.as_millis() as u64,
                tries = self.tries,
                saved,
                "ck-mc: tool write waited for the context store"
            );
        }
    }
}
