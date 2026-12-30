use std::sync::atomic::{AtomicBool, Ordering};

use mc_share::hub::{
    FileSpace, Hub, Mailbox, Message, PartName, Published, Session, SessionId, StoredHead,
    Unavailable,
};

use super::export::Export;

/// An engine may bind this session, but cannot open another one itself.
/// Returning to the task provides a new login and gate decision on every dial.
pub(super) struct BoundHub<'a, H> {
    pub(super) transport: &'a mut H,
    pub(super) id: SessionId,
    pub(super) ended: &'a AtomicBool,
    pub(super) export: &'a Export,
}

impl<H: Hub + Send> Hub for BoundHub<'_, H> {
    type Connection<'a>
        = BoundSession<'a, H::Connection<'a>>
    where
        Self: 'a;

    async fn connect(&mut self) -> Result<SessionId, Unavailable> {
        if self.ended.load(Ordering::Relaxed) {
            Err(Unavailable::SessionOver)
        } else {
            Ok(self.id)
        }
    }

    fn session(&mut self, id: SessionId) -> Self::Connection<'_> {
        BoundSession {
            transport: self.transport.session(id),
            ended: self.ended,
            export: self.export,
        }
    }
}

pub(super) struct BoundSession<'a, S> {
    transport: S,
    ended: &'a AtomicBool,
    export: &'a Export,
}

macro_rules! forward {
    ($name:ident($($arg:ident: $type:ty),*) -> $out:ty) => {
        fn $name(&mut self, $($arg: $type),*) -> impl Future<Output = Result<$out, Unavailable>> + Send {
            let ended = self.ended;
            let request = self.transport.$name($($arg),*);
            async move { track(ended, request.await) }
        }
    };
}

use std::future::Future;

macro_rules! guarded {
    ($name:ident($($arg:ident: $type:ty),*) -> $out:ty, $this:ident => $allowed:expr) => {
        fn $name(&mut self, $($arg: $type),*) -> impl Future<Output = Result<$out, Unavailable>> + Send {
            let $this = &*self;
            let allowed = $allowed;
            let ended = self.ended;
            let request = allowed.then(|| self.transport.$name($($arg),*));
            async move { track(ended, request.ok_or(Unavailable::NoAnswer)?.await) }
        }
    };
}

impl<S: Session> Session for BoundSession<'_, S> {
    guarded!(publish(box_id: &str, id: &str, bytes: &[u8]) -> Published, this => this.export.mail());
    forward!(next(box_id: &str, from: u64, restart: bool) -> Option<Message>);
    forward!(message(number: u64) -> Option<Message>);
    forward!(mailbox() -> Mailbox);
    forward!(purge_mailbox(through: u64) -> ());
    forward!(head() -> Option<StoredHead>);
    guarded!(replace_head(expected: Option<u64>, bytes: &[u8]) -> Published, this => this.export.file(None));
    forward!(file_space() -> FileSpace);
    guarded!(upload(name: &PartName, bytes: &[u8]) -> Published, this => this.export.file(Some(name.index)));
    forward!(part(name: &PartName) -> Option<Vec<u8>>);
    forward!(list_parts() -> Vec<PartName>);
    forward!(purge_part(name: &PartName) -> ());
}

fn track<T>(ended: &AtomicBool, result: Result<T, Unavailable>) -> Result<T, Unavailable> {
    if matches!(result, Err(Unavailable::SessionOver)) {
        ended.store(true, Ordering::Relaxed);
    }
    result
}
