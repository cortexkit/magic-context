use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use mc_share::{
    store::{
        CarriedTotals, MailboxLog, RememberedMessage, Snapshot, SnapshotReader, State, Store,
        Unavailable, Update,
    },
    wire::Part,
    Rank, Version,
};

use super::{checkpoint::Checkpoint, export::Export};

/// Time the local store calls, not the await on the hub or the vault. Even a
/// slow request must not be followed by an unnecessary chat-writer pause.
pub(super) struct DbTime(Cell<Duration>);

impl DbTime {
    pub(super) fn new() -> Self {
        Self(Cell::new(Duration::ZERO))
    }

    pub(super) fn measure<T>(&self, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let out = work();
        self.0.set(self.0.get() + start.elapsed());
        out
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.0.get()
    }
}

pub(super) struct TimedStore<'a, S> {
    pub(super) store: &'a mut S,
    pub(super) time: &'a DbTime,
    pub(super) export: &'a Export,
    pub(super) checkpoint: &'a Checkpoint,
}

pub(super) struct TimedSnapshot<'a, S> {
    snapshot: S,
    time: &'a DbTime,
    export: &'a Export,
    checkpoint: &'a Checkpoint,
}

macro_rules! time_method {
    ($name:ident($($arg:ident: $type:ty),*) -> $out:ty) => {
        fn $name(&mut self, $($arg: $type),*) -> Result<$out, Unavailable> {
            self.time.measure(|| self.store.$name($($arg),*))
        }
    };
}

impl<S: Store> Store for TimedStore<'_, S> {
    type ReadSnapshot<'a>
        = TimedSnapshot<'a, S::ReadSnapshot<'a>>
    where
        Self: 'a;

    time_method!(commit_local(expected: Option<Rank>, version: Version, may_leave: bool) -> bool);
    time_method!(state() -> State);
    time_method!(has_pending() -> bool);
    time_method!(opened(digest: &str) -> bool);
    time_method!(file_has_opened(file: &str) -> bool);
    time_method!(unopened(after: Option<&str>, count: usize) -> Vec<(String, RememberedMessage)>);
    time_method!(carried_ids(after: Option<&str>, count: usize) -> Vec<String>);
    time_method!(carried_totals() -> CarriedTotals);
    time_method!(mailbox_log(first: u64, at: u64, retain: usize) -> MailboxLog);
    time_method!(private_count() -> usize);
    time_method!(row_ids(after: Option<&str>, count: usize) -> Vec<String>);
    time_method!(apply(update: Update) -> ());

    fn pending(&mut self, count: usize) -> Result<Vec<Version>, Unavailable> {
        self.export.begin_mail()?;
        let rows = self.time.measure(|| self.store.pending(count))?;
        self.export.prepare_mail(&rows);
        Ok(rows)
    }

    fn next_carried(&mut self) -> Result<Option<RememberedMessage>, Unavailable> {
        let mail = self.time.measure(|| self.store.next_carried())?;
        if mail.is_some() {
            self.export.prepare_mail(&[]);
        }
        Ok(mail)
    }

    fn snapshot(&mut self) -> Result<Self::ReadSnapshot<'_>, Unavailable> {
        self.export.prepare_file()?;
        // Taking a full set also settles local notes. Bound that drain by
        // the same post-commit checkpoints as any other SQLite writer.
        let snapshot = self.time.measure(|| self.store.snapshot())?;
        Ok(TimedSnapshot {
            snapshot,
            time: self.time,
            export: self.export,
            checkpoint: self.checkpoint,
        })
    }
}

impl<S: SnapshotReader> SnapshotReader for TimedSnapshot<'_, S> {
    fn metadata(&self) -> Snapshot {
        self.time.measure(|| self.snapshot.metadata())
    }

    fn next_part(&mut self) -> Result<Option<Part>, Unavailable> {
        self.checkpoint.after_write(Duration::ZERO)?;
        let part = self.time.measure(|| self.snapshot.next_part())?;
        if let Some(part) = &part {
            self.export.prepare_part(part);
        }
        Ok(part)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mc_db::shared_store::SqliteStore;
    use mc_share::wire::Carried;

    use super::*;
    use crate::{context_db::ContextDb, sharing_live::tests::project_version};

    #[test]
    fn carried_mail_does_not_inherit_the_last_local_mails_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let export = Export::new(db.clone(), Arc::new(|_, _| Ok(false)));
        let mut store = SqliteStore::new(db);
        let carried = RememberedMessage {
            message: Carried {
                number: 1,
                id: "old-mail".into(),
                since: 0,
                bytes: b"opaque".to_vec(),
                extra: Default::default(),
            },
            source: None,
            opened: false,
        };
        store
            .apply(Update::Merge {
                source: None,
                versions: vec![],
                carried: vec![carried.clone()],
            })
            .unwrap();
        export.prepare_mail(&[project_version()]);
        assert!(!export.mail());
        assert!(export.take_refusal());
        let mut timed = TimedStore {
            store: &mut store,
            time: &DbTime::new(),
            export: &export,
            checkpoint: &Checkpoint::default(),
        };
        assert_eq!(timed.next_carried().unwrap(), Some(carried));
        assert!(export.mail());
        assert!(!export.take_refusal());
    }

    #[test]
    fn a_new_snapshot_does_not_inherit_the_last_files_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let export = Export::new(db.clone(), Arc::new(|_, _| Ok(false)));
        let mut store = SqliteStore::new(db);
        export.prepare_part(&Part {
            versions: vec![project_version()],
            carried: vec![],
        });
        assert!(!export.file(None));
        assert!(export.take_refusal());
        let mut timed = TimedStore {
            store: &mut store,
            time: &DbTime::new(),
            export: &export,
            checkpoint: &Checkpoint::default(),
        };
        assert!(timed.snapshot().unwrap().next_part().unwrap().is_none());
        assert!(export.file(None));
        assert!(!export.take_refusal());
    }
}
