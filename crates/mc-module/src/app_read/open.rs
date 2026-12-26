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
mod tests {
    use super::*;
    use crate::app_read::fixture_tests::{head, Fixture, PROJECT};

    fn closed(fixture: &Fixture) -> Replica {
        let mut replica = crate::app_read::tests::replica(None);
        replica.snapshots.clear();
        replica.stores.store = Some(fixture.dir.path().join("sessions.db"));
        replica.stores.context = Some(fixture.dir.path().join("context.db"));
        replica
    }

    /// Both stores are away when the module starts. The read after they came
    /// back opens them, and the log names each once, however often it failed.
    #[test]
    fn a_store_closed_at_the_start_is_opened_by_a_later_read() {
        let fixture = Fixture::new();
        fixture.add_summary();
        let mut replica = closed(&fixture);
        let paths = [
            replica.stores.store.clone().unwrap(),
            replica.stores.context.clone().unwrap(),
        ];
        let away = |path: &PathBuf| path.with_extension("away");
        for path in &paths {
            std::fs::rename(path, away(path)).unwrap();
        }
        let start = Instant::now();
        let mut log = crate::test_log::capture();
        for minute in 0..3 {
            replica.open_stores(start + TRY_AGAIN * minute);
            assert!(replica.load_failed);
        }
        assert_eq!(log.count("opening a store failed"), 2, "{}", log.text());
        log.stop();
        let compartment = json!({"session":head(),"compartment_id":"1"});
        let refused = replica.read("context.compartment", &compartment);
        assert_eq!(refused.unwrap_err().code, "store_unavailable");

        for path in &paths {
            std::fs::rename(away(path), path).unwrap();
        }
        // At most one try a minute.
        replica.open_stores(start + TRY_AGAIN * 2 + Duration::from_secs(59));
        assert!(replica.store.is_none() && replica.context.is_none());
        replica.open_stores(start + TRY_AGAIN * 3);
        assert!(!replica.load_failed);
        replica.read("context.compartment", &compartment).unwrap();
        let page = replica
            .read("sessions.page", &json!({"project":PROJECT}))
            .unwrap();
        assert_eq!(page["sessions"].as_array().unwrap().len(), 3);
        // Open stores are left alone.
        let tried = replica.stores.tried;
        replica.open_stores(start + TRY_AGAIN * 9);
        assert_eq!(replica.stores.tried, tried);
    }

    /// The reader's thread tries on its own when a read comes.
    #[tokio::test]
    async fn reads_try_a_closed_store_again() {
        let fixture = Fixture::new();
        let path = fixture.dir.path().join("sessions.db");
        let away = path.with_extension("away");
        std::fs::rename(&path, &away).unwrap();
        let app = AppRead::new(Some(path.clone()), None);
        let page = json!({"project":PROJECT});
        let refused = app.read("sessions.page", page.clone()).await;
        assert_eq!(refused.unwrap_err().code, "project_unknown");
        std::fs::rename(&away, &path).unwrap();
        app.forget_store_try().await;
        // The project is known now; only its notes are in the other store.
        let refused = app.read("sessions.page", page).await;
        assert_eq!(refused.unwrap_err().code, "store_unavailable");
    }

    /// A Setup seen while the store was closed names a session's project; the
    /// late read of the store doesn't file the session under an older one.
    #[test]
    fn a_late_load_keeps_what_setups_said() {
        let fixture = Fixture::new();
        let mut replica = closed(&fixture);
        replica.session_seen(head(), "pj-now".into(), "/work".into(), "head".into());
        replica.open_stores(Instant::now());
        assert!(replica.apps.projects["pj-now"].sessions.contains(&head()));
        assert!(!replica.apps.projects[PROJECT].sessions.contains(&head()));
        assert_eq!(replica.apps.projects[PROJECT].sessions.len(), 2);
    }
}
