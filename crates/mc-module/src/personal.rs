//! Boundaries that differ when the app, not an agent, owns the chat.

use cortexkit_role_compaction::read::SessionRef;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};

use rusqlite::{Connection, Transaction};

use crate::metadata_keys::went_back::key as pause_key;

#[cfg(test)]
mod guard_tests;
pub(crate) mod projects;
#[cfg(test)]
mod switched_off_tests;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) fn setup_required() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "setup_required",
        "Set up this personal chat in the app first.",
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Work {
    Summary,
    Stretch,
    SummaryLab,
    ManagedPayerFollow,
    Nightly,
    Index,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Way {
    Agents,
    OwnApp,
    Unavailable,
}

impl Way {
    pub(crate) fn agents(self) -> bool {
        self == Self::Agents
    }

    pub(crate) fn available(self) -> bool {
        self != Self::Unavailable
    }
}

/// A provider cannot register a child under another module's personal scope.
/// Work that cannot run through the app must never fall back to an agent.
pub(crate) fn way(personal: bool, work: Work) -> Way {
    match (personal, work) {
        (false, _) => Way::Agents,
        (true, Work::Summary | Work::Stretch | Work::Nightly | Work::Index) => Way::OwnApp,
        (true, Work::SummaryLab | Work::ManagedPayerFollow) => Way::Unavailable,
    }
}

/// Local to these installations of the apps. The ledger records a move's
/// history, whereas a new Setup can clear this pause without rewriting it.
#[derive(Default)]
pub(crate) struct Background {
    paused: AtomicU8,
    edits: Mutex<()>,
    /// Why a project's nightly work waits, as last logged: the round comes
    /// back every few minutes, and the log needs each reason once.
    waiting: Mutex<std::collections::HashMap<String, String>>,
}

const APPS: [&str; 2] = ["opencode2", "pi"];

fn bit(harness: &str) -> u8 {
    APPS.iter()
        .position(|app| *app == harness)
        .map_or(0, |i| 1 << i)
}

impl Background {
    /// Log why this project's nightly work waits, once per reason. `None`
    /// says that nothing is in its way any more.
    pub(crate) fn note_waiting_night(&self, project: &str, reason: Option<&str>) {
        let mut waiting = self.waiting.lock().expect("waiting personal projects");
        let Some(reason) = reason else {
            waiting.remove(project);
            return;
        };
        if waiting.get(project).map(String::as_str) != Some(reason) {
            tracing::info!(
                project = %project,
                reason = %reason,
                "ck-mc: a personal project's nightly work waits"
            );
            waiting.insert(project.to_owned(), reason.to_owned());
        }
    }

    pub(crate) fn load(conn: &Connection) -> Self {
        let paused = APPS.into_iter().fold(0, |set, harness| {
            let paused = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key=?1)",
                    [pause_key(harness)],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(true);
            set | if paused { bit(harness) } else { 0 }
        });
        Self {
            paused: AtomicU8::new(paused),
            edits: Mutex::default(),
            waiting: Mutex::default(),
        }
    }

    pub(crate) fn way(&self, personal: bool, harness: &str, work: Work) -> Way {
        if personal && self.paused(harness) {
            Way::Unavailable
        } else {
            way(personal, work)
        }
    }

    pub(crate) fn paused(&self, harness: &str) -> bool {
        self.paused.load(Ordering::Acquire) & bit(harness) != 0
    }

    pub(crate) fn edit(&self) -> BackgroundEdit<'_> {
        BackgroundEdit {
            background: self,
            _guard: self.edits.lock().expect("personal background state"),
        }
    }

    pub(crate) fn setup(
        &self,
        db: &crate::context_db::ContextDb,
        harness: &str,
    ) -> rusqlite::Result<()> {
        let bit = bit(harness);
        if self.paused.load(Ordering::Acquire) & bit == 0 {
            return Ok(());
        }
        // Setup and disconnect serialize only while changing persistent state.
        let _edit = self.edit();
        if self.paused.load(Ordering::Acquire) & bit != 0 {
            db.with_connection(|conn| {
                conn.execute(
                    "DELETE FROM schema_migrations_meta WHERE key=?1",
                    [pause_key(harness)],
                )
            })?;
            self.paused.fetch_and(!bit, Ordering::Release);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_pause(&self, db: &crate::context_db::ContextDb, harness: &str) {
        let edit = self.edit();
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            edit.checkpoint_pause(&tx, &[harness], 1).unwrap();
            tx.commit().unwrap();
        });
        edit.publish_pause(&[harness]);
    }
}

pub(crate) struct BackgroundEdit<'a> {
    background: &'a Background,
    _guard: std::sync::MutexGuard<'a, ()>,
}

impl BackgroundEdit<'_> {
    pub(crate) fn checkpoint_pause(
        &self,
        tx: &Transaction<'_>,
        apps: &[&str],
        at: i64,
    ) -> rusqlite::Result<()> {
        for app in apps {
            tx.execute(
                "INSERT OR IGNORE INTO schema_migrations_meta (key,value) VALUES (?1,?2)",
                rusqlite::params![pause_key(app), at.to_string()],
            )?;
        }
        Ok(())
    }

    pub(crate) fn publish_pause(&self, apps: &[&str]) {
        let paused = apps.iter().fold(0, |set, app| set | bit(app));
        self.background.paused.fetch_or(paused, Ordering::Release);
    }
}

pub(crate) fn report_scope_change(key: &SessionRef) {
    static REPORTED: LazyLock<Mutex<HashSet<SessionRef>>> = LazyLock::new(Mutex::default);
    if REPORTED
        .lock()
        .expect("scope change reports")
        .insert(key.clone())
    {
        tracing::error!(runner = %key.runner, harness = %key.harness, session = %key.session,
            "ck-mc: the chat's scope changed between personal and managed; using the current stamp");
    }
}
