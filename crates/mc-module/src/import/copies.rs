//! The one prepared copy of the old store, shared by the operations of an
//! import.
//!
//! Preparing a copy ([`snapshot::take`]) copies the whole old store, checks it
//! for damage and upgrades it, which takes minutes on a large one, and an
//! import asks once per project and once per chat. So the module keeps the
//! last copy for the next operation. Nobody writes to it once it is prepared:
//! every operation reads it through an immutable connection of its own, and
//! they can run at the same time.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use rusqlite::Connection;
use tempfile::NamedTempFile;
use tokio::runtime::Handle;
use tokio::time::Instant;

use super::old_store::{self, OldStoreState};
use super::snapshot;
use super::wire::Refusal;
use crate::context_db::ContextDb;

/// How long one import keeps reading a copy although the old store changes.
/// An old plugin that is still running writes all the time, and would make
/// every operation of a long import prepare a copy of its own.
const SAME_IMPORT: Duration = Duration::from_secs(15 * 60);
/// How long a copy is kept after its last use. It is as large as the old
/// store, and it holds the person's private history.
const IDLE: Duration = Duration::from_secs(5 * 60);

/// Owns the prepared copy. Clones share it; it goes with the last of them.
#[derive(Clone, Default)]
pub struct Copies(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    #[cfg(test)]
    probe: tests::Probe,
}

#[derive(Default)]
struct State {
    kept: Option<Kept>,
    preparing: Option<Arc<Attempt>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Stores {
    old: PathBuf,
    module: PathBuf,
    move_sources: bool,
}

struct Kept {
    file: Arc<NamedTempFile>,
    stores: Stores,
    /// The import the copy was prepared for.
    import_id: String,
    prepared: Instant,
    /// The old store before it was copied. `None` when it could not be read:
    /// the copy then serves only its own import.
    source: Option<OldStoreState>,
    users: usize,
    /// Set while nobody uses the copy.
    idle: Option<Idle>,
    /// Runs the idle timer. Without one the copy goes with its last user.
    runtime: Option<Handle>,
}

/// The timer that removes an unused copy. The next use stops it.
struct Idle {
    timer: tokio::task::JoinHandle<()>,
}

impl Drop for Idle {
    fn drop(&mut self) {
        self.timer.abort();
    }
}

/// One operation's work on the copy, which the others wait for.
struct Attempt {
    stores: Stores,
    outcome: Mutex<Option<Outcome>>,
    settled: Condvar,
}

#[derive(Clone)]
enum Outcome {
    /// A copy is kept. Whether it serves a waiting operation too is for that
    /// operation to decide.
    Ready,
    NoStore,
    Failed(Refusal),
}

impl Attempt {
    fn wait(&self) -> Outcome {
        let mut outcome = lock(&self.outcome);
        loop {
            if let Some(outcome) = &*outcome {
                return outcome.clone();
            }
            outcome = self
                .settled
                .wait(outcome)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Ends the attempt whatever happens to the operation that leads it, so the
/// waiting ones never hang.
struct Lead<'a> {
    shared: &'a Shared,
    attempt: Arc<Attempt>,
    outcome: Outcome,
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        self.shared.lock().preparing = None;
        *lock(&self.attempt.outcome) = Some(self.outcome.clone());
        self.attempt.settled.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Copies {
    /// A copy of the old store as it is now, or as it was when a copy was
    /// prepared for this import at most [`SAME_IMPORT`] ago. `None` when there
    /// is no old store. Blocks while a copy is prepared, by this call or by
    /// another one, and gives every waiting caller the refusal of a
    /// preparation that failed; the next call tries again.
    pub fn take(
        &self,
        import_id: &str,
        old_store_path: &Path,
        module_store: &ContextDb,
    ) -> Result<Option<PreparedCopy>, Refusal> {
        self.take_with_currentness(import_id, old_store_path, module_store, false)
    }

    /// A move's second look must not use the same-import grace period: there
    /// may have been writes since the copy it is comparing against.
    pub(crate) fn take_current(
        &self,
        import_id: &str,
        old_store_path: &Path,
        module_store: &ContextDb,
    ) -> Result<Option<PreparedCopy>, Refusal> {
        self.take_with_currentness(import_id, old_store_path, module_store, true)
    }

    fn take_with_currentness(
        &self,
        import_id: &str,
        old_store_path: &Path,
        module_store: &ContextDb,
        current: bool,
    ) -> Result<Option<PreparedCopy>, Refusal> {
        let stores = Stores {
            old: old_store_path.to_owned(),
            module: module_store.path.clone(),
            move_sources: current,
        };
        loop {
            let attempt = {
                let mut state = self.0.lock();
                if let Some(kept) = state.kept.as_mut().filter(|kept| {
                    !current
                        && kept.stores == stores
                        && kept.import_id == import_id
                        && kept.prepared.elapsed() <= SAME_IMPORT
                }) {
                    return Ok(Some(self.hand_out(kept)));
                }
                if let Some(attempt) = &state.preparing {
                    Arc::clone(attempt)
                } else {
                    let attempt = Arc::new(Attempt {
                        stores: stores.clone(),
                        outcome: Mutex::default(),
                        settled: Condvar::new(),
                    });
                    state.preparing = Some(Arc::clone(&attempt));
                    drop(state);
                    return self.lead(attempt, import_id, old_store_path, module_store);
                }
            };
            match attempt.wait() {
                _ if attempt.stores != stores => (),
                Outcome::Ready => (),
                Outcome::NoStore => return Ok(None),
                Outcome::Failed(refusal) => return Err(refusal),
            }
        }
    }

    /// Reuse the kept copy if the old store has not changed since, or prepare
    /// a new one. Both read files, so neither holds the state's lock.
    fn lead(
        &self,
        attempt: Arc<Attempt>,
        import_id: &str,
        old_store_path: &Path,
        module_store: &ContextDb,
    ) -> Result<Option<PreparedCopy>, Refusal> {
        let stores = attempt.stores.clone();
        let mut lead = Lead {
            shared: &self.0,
            attempt,
            outcome: Outcome::Failed(snapshot::snapshot_failed(
                "the preparation stopped before the copy was complete",
            )),
        };
        // An error here is not an answer: the preparation below reads the
        // same file and refuses with the cause.
        let source = old_store::store_state(old_store_path).unwrap_or(None);
        if let Some(kept) =
            self.0.lock().kept.as_mut().filter(|kept| {
                kept.stores == stores && kept.source.is_some() && kept.source == source
            })
        {
            lead.outcome = Outcome::Ready;
            return Ok(Some(self.hand_out(kept)));
        }
        // The outdated copy goes first, or at least with its last user: two
        // copies of a large store may not fit on the disk.
        let outdated = self.0.lock().kept.take();
        drop(outdated);

        #[cfg(test)]
        self.0.probe.preparing();
        let prepared = snapshot::take_for(old_store_path, module_store, stores.move_sources)
            .and_then(|copy| copy.map(snapshot::Snapshot::into_file).transpose());
        let file = match prepared {
            Ok(Some(file)) => file,
            Ok(None) => {
                lead.outcome = Outcome::NoStore;
                return Ok(None);
            }
            Err(refusal) => {
                lead.outcome = Outcome::Failed(refusal.clone());
                return Err(refusal);
            }
        };
        let mut state = self.0.lock();
        let copy = self.hand_out(state.kept.insert(Kept {
            file: Arc::new(file),
            stores,
            import_id: import_id.to_owned(),
            prepared: Instant::now(),
            source,
            users: 0,
            idle: None,
            runtime: None,
        }));
        drop(state);
        lead.outcome = Outcome::Ready;
        Ok(Some(copy))
    }

    fn hand_out(&self, kept: &mut Kept) -> PreparedCopy {
        kept.users += 1;
        kept.idle = None;
        kept.runtime = Handle::try_current().ok().or(kept.runtime.take());
        PreparedCopy {
            file: Arc::clone(&kept.file),
            owner: Arc::downgrade(&self.0),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn release(self: &Arc<Self>, file: &Arc<NamedTempFile>) {
        let mut state = self.lock();
        let Some(kept) = state
            .kept
            .as_mut()
            .filter(|kept| Arc::ptr_eq(&kept.file, file))
        else {
            // A newer copy has replaced this one.
            return;
        };
        kept.users -= 1;
        if kept.users > 0 {
            return;
        }
        // A ready move needs its room back for the installer's second look.
        // An ordinary import still keeps its grace period between requests.
        if kept.stores.move_sources {
            state.kept = None;
            return;
        }
        let Some(runtime) = &kept.runtime else {
            state.kept = None;
            return;
        };
        let expires = Instant::now() + IDLE;
        let owner = Arc::downgrade(self);
        let timer = runtime.spawn(async move {
            tokio::time::sleep_until(expires).await;
            let Some(shared) = owner.upgrade() else {
                return;
            };
            let mut state = shared.lock();
            if state.kept.as_ref().is_some_and(|kept| kept.idle.is_some()) {
                let kept = state.kept.take();
                // Removing a file of several gigabytes can take a while.
                tokio::task::spawn_blocking(move || drop(kept));
            }
        });
        kept.idle = Some(Idle { timer });
    }
}

/// One operation's use of the copy. The file stays at least as long as this
/// does, so close every connection to it first.
#[derive(Debug)]
pub struct PreparedCopy {
    file: Arc<NamedTempFile>,
    owner: Weak<Shared>,
}

impl PreparedCopy {
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    /// A read-only connection of the caller's own.
    pub fn open(&self) -> Result<Connection, Refusal> {
        crate::sqlite_checkpoint::immutable(self.path())
            .and_then(|conn| crate::cjk::register(&conn).map(|()| conn))
            .map_err(snapshot::snapshot_failed)
    }

    /// The name to attach the copy under. It opens the file as [`Self::open`]
    /// does, even on a connection that can write to its own database.
    pub fn read_only_uri(&self) -> rusqlite::Result<String> {
        Ok(crate::sqlite_checkpoint::immutable_uri(self.path())? + "&mode=ro")
    }
}

impl Drop for PreparedCopy {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.release(&self.file);
        }
    }
}

#[cfg(test)]
#[path = "copies_tests.rs"]
mod tests;
