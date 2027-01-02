use std::{cell::OnceCell, collections::BTreeMap, fs, path::Path};

use mc_share::{
    store::{Credit, MemoryStore, Row, SnapshotReader},
    test_support::{run_generated, run_generated_mixed, ModelStore},
};
use tempfile::TempDir;

use super::*;

mod busy;
mod differential;
mod faults;
#[cfg(target_os = "linux")]
mod measure;

#[test]
fn a_post_commit_checkpoint_releases_the_shared_connection_before_it_can_stop() {
    use std::{sync::mpsc, thread, time::Duration};

    let dir = TempDir::new().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&database(&dir)).unwrap());
    let (begin, start) = mpsc::channel();
    let (finish, done) = mpsc::channel();
    thread::scope(|scope| {
        let writer_db = db.clone();
        scope.spawn(move || {
            start.recv().unwrap();
            writer_db.with_connection(|conn| {
                assert!(conn.is_autocommit());
                conn.execute(
                    "INSERT INTO context_store_meta(key,value) VALUES ('chat','done')",
                    [],
                )
                .unwrap();
            });
            finish.send(()).unwrap();
        });
        let mut store = SqliteStore::new(db.clone()).with_write_checkpoint(move |_| {
            begin.send(()).unwrap();
            done.recv_timeout(Duration::from_secs(120))
                .expect("chat writer gets the shared connection while replication is paused");
            Err(Unavailable)
        });
        let first = version("row", 1);
        assert_eq!(
            store.commit_local(None, first.clone(), true),
            Err(Unavailable)
        );
        assert_eq!(
            store.pending(1).unwrap(),
            [first],
            "stopping at a checkpoint does not undo its commit"
        );
    });
}

#[test]
fn receive_spends_at_least_one_row_even_when_setup_has_spent_its_budget() {
    let dir = TempDir::new().unwrap();
    let mut store = fresh(&database(&dir)).with_write_checkpoint(|_| Ok(()));
    // At the first row the setup budget is already over without using a
    // wall-clock sleep or depending on the machine's speed.
    store.receive_work = Some(std::time::Duration::ZERO);
    store
        .apply(Update::Merge {
            source: Some(Credit::File("proved".into())),
            versions: vec![version("first", 1), version("second", 2)],
            carried: vec![],
        })
        .unwrap();
    assert_eq!(*store.incoming_sizes.borrow(), [1, 1]);
    assert_eq!(
        store
            .db
            .with_connection(|conn| conn.query_row(
                "SELECT count(*) FROM shared_rows WHERE credit_file = 'proved'",
                [],
                |row| row.get::<_, i64>(0),
            ))
            .unwrap(),
        2
    );
}

fn database(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("mc.db")
}

fn fresh(path: &Path) -> SqliteStore {
    SqliteStore::new(Arc::new(ContextDb::create_for_tests(path).unwrap()))
}

fn open(path: &Path) -> SqliteStore {
    SqliteStore::new(Arc::new(ContextDb::open(path).unwrap()))
}

fn version(id: &str, tie: u64) -> Version {
    Version::new(
        id.into(),
        Rank {
            tie,
            ..Rank::default()
        },
        mc_share::Content::Body {
            fields: Default::default(),
        },
    )
    .unwrap()
}

struct Disk {
    // Drop connections before the temporary directory.
    store: Option<SqliteStore>,
    dir: TempDir,
    cut: Option<Cut>,
    model: bool,
}

#[derive(Clone, Copy)]
struct Cut {
    remaining: usize,
    before_commit: bool,
}

struct Backup {
    dir: TempDir,
    cut: Option<Cut>,
}

impl Disk {
    fn new() -> Self {
        Self::template_copy(false)
    }

    fn for_model() -> Self {
        Self::template_copy(true)
    }

    fn template_copy(model: bool) -> Self {
        thread_local! { static TEMPLATE: OnceCell<TempDir> = const { OnceCell::new() }; }
        TEMPLATE.with(|template| {
            let template = template.get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                drop(fresh(&database(&dir)));
                dir
            });
            Self::copy(&database(template), model)
        })
    }

    fn copy(path: &Path, model: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let copy = database(&dir);
        fs::copy(path, &copy).unwrap();
        Self {
            store: Some(Self::open(&copy, model)),
            dir,
            cut: None,
            model,
        }
    }

    fn open(path: &Path, model: bool) -> SqliteStore {
        let store = open(path);
        // The schedule cuts connections, not power. Keep real WAL transactions
        // and file copies, but skip forcing each fixture's pages to the disk.
        // Focused durability and timing tests use ContextDb's normal setting.
        if model {
            store
                .db
                .with_connection(|conn| conn.execute_batch("PRAGMA synchronous=OFF"))
                .unwrap();
        }
        store
    }

    fn get(&self) -> &SqliteStore {
        self.store.as_ref().unwrap()
    }

    fn get_mut(&mut self) -> &mut SqliteStore {
        self.store.as_mut().unwrap()
    }

    fn checkpoint(&self) {
        self.get().db.with_connection(|conn| {
            let busy = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(
                busy, 0,
                "all snapshot parts must have been read before copying"
            );
        });
    }
}

macro_rules! forward {
    ($name:ident($($arg:ident: $ty:ty),*) -> $value:ty) => {
        fn $name(&mut self, $($arg: $ty),*) -> Result<$value, Unavailable> {
            self.get_mut().$name($($arg),*)
        }
    };
}

impl Store for Disk {
    type ReadSnapshot<'a> = SqliteSnapshot<'a>;

    forward!(commit_local(expected: Option<Rank>, version: Version, may_leave: bool) -> bool);
    forward!(state() -> State);
    forward!(pending(limit: usize) -> Vec<Version>);
    forward!(has_pending() -> bool);
    forward!(next_carried() -> Option<RememberedMessage>);
    forward!(opened(digest: &str) -> bool);
    forward!(file_has_opened(file: &str) -> bool);
    forward!(unopened(after: Option<&str>, limit: usize) -> Vec<(String, RememberedMessage)>);
    forward!(carried_ids(after: Option<&str>, limit: usize) -> Vec<String>);
    forward!(carried_totals() -> CarriedTotals);
    forward!(mailbox_log(first: u64, at: u64, retain: usize) -> MailboxLog);
    forward!(private_count() -> usize);
    forward!(row_ids(after: Option<&str>, limit: usize) -> Vec<String>);
    forward!(snapshot() -> SqliteSnapshot<'_>);

    fn apply(&mut self, update: Update) -> Result<(), Unavailable> {
        if let Some(cut) = self.cut.as_mut() {
            cut.remaining -= 1;
            if cut.remaining == 0 {
                let before_commit = cut.before_commit;
                self.cut = None;
                self.get_mut().cut_before_commit = before_commit;
                let expected = if before_commit {
                    Err(Unavailable)
                } else {
                    Ok(())
                };
                assert_eq!(self.get_mut().apply(update), expected);
                drop(self.store.take());
                self.store = Some(Self::open(&database(&self.dir), self.model));
                return Err(Unavailable);
            }
        }
        self.get_mut().apply(update)
    }
}

impl ModelStore for Disk {
    type Backup = Backup;

    fn rows(&self) -> BTreeMap<String, Row> {
        self.get().db.with_connection(|conn| {
            ids(conn, "shared_rows", "id", None, usize::MAX)
                .unwrap()
                .into_iter()
                .map(|id| {
                    let row = get_row(conn, &id).unwrap();
                    (id, row)
                })
                .collect()
        })
    }

    fn carried(&self) -> Vec<RememberedMessage> {
        self.get().db.with_connection(|conn| {
            conn.prepare(&format!(
                "SELECT {CARRIED_COLUMNS} FROM shared_carried ORDER BY digest"
            ))
            .unwrap()
            .query_map([], carried)
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        })
    }

    fn winner_rank(&self, id: &str) -> Option<Rank> {
        self.get()
            .db
            .with_connection(|conn| get_row(conn, id).unwrap().winner().map(Version::rank))
    }

    fn backup(&self) -> Backup {
        self.checkpoint();
        let dir = tempfile::tempdir().unwrap();
        fs::copy(database(&self.dir), database(&dir)).unwrap();
        Backup { dir, cut: self.cut }
    }

    fn restore(&mut self, backup: &Backup) {
        drop(self.store.take());
        // Replace the whole SQLite file family. A reader can keep the old
        // WAL after the writer closes; it must never replay over the backup.
        *self = Self::copy(&database(&backup.dir), self.model);
        self.cut = backup.cut;
    }

    fn fork(&self) -> Self {
        self.checkpoint();
        let mut copy = Self::copy(&database(&self.dir), self.model);
        copy.cut = self.cut;
        copy
    }

    fn cut_after(&mut self, updates: usize, before_commit: bool) {
        self.cut = Some(Cut {
            remaining: updates,
            before_commit,
        });
    }
}

#[test]
fn generated_sqlite_courses() {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get() as u64)
        .min(8);
    run_generated(0, 200, workers, Disk::for_model);
}

#[test]
#[ignore = "long reproducible file-backed run"]
fn long_generated_sqlite_courses() {
    run_from_env(run_generated, 20_000);
}

#[test]
#[ignore = "manual exploration of both transaction cut boundaries"]
fn mixed_sqlite_transaction_cut_courses() {
    run_from_env(run_generated_mixed, 8_000);
}

fn run_from_env(run: impl FnOnce(u64, u64, u64, fn() -> Disk), default_count: u64) {
    let param =
        |name, default| std::env::var(name).map_or(default, |v| v.parse::<u64>().expect(name));
    run(
        param("MC_SHARE_SEED", 0),
        param("MC_SHARE_RUNS", default_count),
        param(
            "MC_SHARE_WORKERS",
            std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
        ),
        Disk::for_model,
    );
}
