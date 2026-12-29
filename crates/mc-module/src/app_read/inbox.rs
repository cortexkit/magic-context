//! The order in which the reader's thread works off what it is sent.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use super::Command;

/// The commands sent to the reader's thread. A chat's worker waits here
/// before its first job, so what the workers and the module's writers send
/// goes ahead of the apps' reads, which can each take long: a worker then
/// waits for the one read that is running, not for all that were asked for.
/// Within each of the two kinds the order stays as sent, so a chat's own
/// commands never overtake each other, and a read still sees everything
/// sent before it.
pub(super) struct Inbox {
    arrived: Receiver<Command>,
    first: VecDeque<Command>,
    reads: VecDeque<Command>,
}

impl Inbox {
    pub(super) fn new(arrived: Receiver<Command>) -> Self {
        Self {
            arrived,
            first: VecDeque::new(),
            reads: VecDeque::new(),
        }
    }

    /// The next command; one that arrives within `wait` when none is there.
    pub(super) fn next(&mut self, wait: Duration) -> Result<Command, RecvTimeoutError> {
        self.sort_arrived();
        if self.first.is_empty() && self.reads.is_empty() {
            let command = self.arrived.recv_timeout(wait)?;
            self.sort(command);
            self.sort_arrived();
        }
        self.first
            .pop_front()
            .or_else(|| self.reads.pop_front())
            .ok_or(RecvTimeoutError::Timeout)
    }

    fn sort_arrived(&mut self) {
        while let Ok(command) = self.arrived.try_recv() {
            self.sort(command);
        }
    }

    fn sort(&mut self, command: Command) {
        if command.is_read() {
            self.reads.push_back(command);
        } else {
            self.first.push_back(command);
        }
    }
}

impl Command {
    /// Whether an app, or whoever else only looks, waits for this command. A
    /// test's probe counts as one, so it finds everything sent before it done.
    pub(super) fn is_read(&self) -> bool {
        match self {
            Self::Read(..)
            | Self::ChatStatus(..)
            | Self::Fit(..)
            | Self::PackChangePreview(..)
            | Self::RunnerHead(..)
            | Self::Watch(..) => true,
            #[cfg(test)]
            Self::FitProbe(..)
            | Self::FitStats(_)
            | Self::CacheStats(_)
            | Self::ThreadGate(..)
            | Self::SummarizerReadAt(..)
            | Self::FreezeClock(..) => true,
            _ => false,
        }
    }

    /// Whether nobody waits any more for what this read would answer.
    pub(super) fn caller_left(&self) -> bool {
        match self {
            Self::Read(_, _, reply)
            | Self::ChatStatus(_, reply)
            | Self::PackChangePreview(_, reply)
            | Self::RunnerHead(_, _, _, reply) => reply.is_closed(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AppRead, ForgetScope};
    use super::*;
    use cortexkit_role_compaction::read::SessionRef;
    use std::pin::pin;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn a_chats_worker_is_served_before_the_reads_that_wait() {
        let app = AppRead::new(None, None);
        let running = app.gate_thread().await;
        // The reader is inside one read; a second gate stands for a slow
        // read an app asked for before the chat's worker started.
        let mut slow = pin!(app.gate_thread());
        assert!(futures_util::poll!(&mut slow).is_pending());
        let key = SessionRef::new("runner", "mock", "s1");
        let mut worker = pin!(app.activate(&key));
        assert!(futures_util::poll!(&mut worker).is_pending());
        drop(running);
        let _inside_slow = slow.await;
        assert!(
            futures_util::poll!(&mut worker).is_ready(),
            "the worker waits for a read that had not started"
        );
    }

    #[test]
    fn commands_and_reads_each_keep_their_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let key = SessionRef::new("runner", "mock", "s1");
        let read = |method: &str| {
            Command::Read(method.into(), serde_json::Value::Null, oneshot::channel().0)
        };
        for command in [
            read("one"),
            Command::Release(key.clone()),
            read("two"),
            Command::Activate(key.clone(), oneshot::channel().0),
            Command::ForgetSession(key.clone(), ForgetScope::Runner),
        ] {
            tx.send(command).unwrap();
        }
        let mut inbox = Inbox::new(rx);
        let mut order = Vec::new();
        while let Ok(command) = inbox.next(Duration::ZERO) {
            order.push(match command {
                Command::Read(method, ..) => method,
                Command::Release(_) => "release".into(),
                Command::Activate(..) => "activate".into(),
                Command::ForgetSession(..) => "forget".into(),
                _ => unreachable!(),
            });
        }
        assert_eq!(order, ["release", "activate", "forget", "one", "two"]);
    }
}
