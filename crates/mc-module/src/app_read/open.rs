//! Opening the two stores the app reads answer from. A store that can't be
//! opened when the module starts is tried again by later reads, so one bad
//! moment doesn't keep the apps empty until the module restarts.
use super::*;
use std::time::{Duration, Instant};

const TRY_AGAIN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Stores {
    pub store: Option<PathBuf>,
    pub context: Option<PathBuf>,
    /// When a closed store was last tried.
    pub tried: Option<Instant>,
    /// Whether the log says that a store is closed. Once is enough: the
    /// reads try for as long as it stays closed.
    pub logged: bool,
}

impl Replica {
    /// Open the stores that aren't open yet, at most once a minute.
    pub(super) fn open_stores(&mut self, now: Instant) {
        let store = self
            .stores
            .store
            .clone()
            .filter(|_| self.store.is_none() || self.load_failed);
        let context = self
            .stores
            .context
            .clone()
            .filter(|_| self.context.is_none());
        let waits = self
            .stores
            .tried
            .is_some_and(|tried| now.saturating_duration_since(tried) < TRY_AGAIN);
        if waits || (store.is_none() && context.is_none()) {
            return;
        }
        self.stores.tried = Some(now);
        let mut failed = false;
        if let Some(path) = store {
            if self.store.is_none() {
                self.store = self.open("sessions.db", &path);
                // Sessions looked up without a store were never read from it.
                let held = &self.snapshots;
                self.cache.used.retain(|key, _| held.contains_key(key));
            }
            self.load_failed = self.store.is_none();
            self.load();
            failed |= self.load_failed;
        }
        if let Some(path) = context {
            self.context = self.open("mc.db", &path);
            failed |= self.context.is_none();
            if self.context.is_some() {
                // Projections made without it hold no summaries.
                let held = self.snapshots.keys().cloned();
                self.summaries_unread.borrow_mut().extend(held);
            }
        }
        self.stores.logged |= failed;
    }

    fn open(&self, store: &str, path: &std::path::Path) -> Option<Connection> {
        let opened = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY);
        match opened {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::ZERO);
                Some(conn)
            }
            Err(error) => {
                if !self.stores.logged {
                    tracing::warn!(
                        %store,
                        %error,
                        "ck-mc: app reads: opening a store failed; reads try again, at most once a minute"
                    );
                }
                None
            }
        }
    }
}

#[cfg(test)]
#[path = "open_tests.rs"]
mod tests;
