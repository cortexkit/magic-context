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
    ($name:ident($($arg:ident: $type:ty),*), $commit:literal, $this:ident => $allowed:expr) => {
        fn $name(&mut self, $($arg: $type),*) -> impl Future<Output = Result<Published, Unavailable>> + Send {
            let $this = &*self;
            let allowed = $allowed;
            let ended = self.ended;
            let export = self.export;
            let request = allowed.then(|| self.transport.$name($($arg),*));
            async move {
                let result = track(ended, request.ok_or(Unavailable::NoAnswer)?.await);
                if $commit && matches!(result, Ok(Published::Accepted(_))) {
                    export.record_send();
                }
                result
            }
        }
    };
}

impl<S: Session> Session for BoundSession<'_, S> {
    guarded!(publish(box_id: &str, id: &str, bytes: &[u8]), true, this => this.export.mail());
    forward!(next(box_id: &str, from: u64, restart: bool) -> Option<Message>);
    forward!(message(number: u64) -> Option<Message>);
    forward!(mailbox() -> Mailbox);
    forward!(purge_mailbox(through: u64) -> ());
    forward!(head() -> Option<StoredHead>);
    guarded!(replace_head(expected: Option<u64>, bytes: &[u8]), true, this => this.export.file(None));
    forward!(file_space() -> FileSpace);
    // A temporary part is not visible to readers until the head is accepted.
    guarded!(upload(name: &PartName, bytes: &[u8]), false, this => this.export.file(Some(name.index)));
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mc_share::{test_support::FakeHub, wire::Part};

    use super::*;
    use crate::{context_db::ContextDb, sharing_live::tests::project_version};

    #[tokio::test]
    async fn a_part_can_be_uploaded_but_newly_held_rows_block_its_head() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let export = Export::new(db.clone(), Arc::new(|_, _| Ok(true)));
        export.prepare_part(&Part {
            versions: vec![project_version()],
            carried: vec![],
        });
        let mut transport = FakeHub::new(1, 2000, 4000);
        let id = transport.connect().await.unwrap();
        let ended = AtomicBool::new(false);
        let mut hub = BoundHub {
            transport: &mut transport,
            id,
            ended: &ended,
            export: &export,
        };
        let name = PartName {
            file: "file".into(),
            index: 0,
        };
        assert!(matches!(
            hub.session(id).upload(&name, b"part").await,
            Ok(Published::Accepted(_))
        ));
        assert!(
            !export.take_send(),
            "a part is not delivered without a head"
        );
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO context_store_meta(key,value) VALUES ('ck_mc_local_project:home','')",
                [],
            )
            .unwrap()
        });
        assert_eq!(
            hub.session(id).replace_head(None, b"any bytes").await,
            Err(Unavailable::NoAnswer)
        );
        assert!(transport.head().await.unwrap().is_none());
        assert!(export.take_refusal());
    }
}
