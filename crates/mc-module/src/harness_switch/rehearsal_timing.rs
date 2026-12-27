//! Observe the service worker's own connections, not a second connection
//! waiting for its lock. Keep scope by the working context copy's exact path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::trace::{TraceEvent, TraceEventCodes as Events};
use rusqlite::Connection;

use crate::context_db::test_open_hooks::Registration;
use crate::{context_db::ContextDb, store::Store};

type Totals = Arc<Mutex<(u64, Duration)>>;
static METERS: Mutex<BTreeMap<PathBuf, Totals>> = Mutex::new(BTreeMap::new());

pub(super) struct Meter {
    path: PathBuf,
    totals: Totals,
    _open_hook: Registration,
}

impl Meter {
    pub(super) fn for_path(path: &Path) -> Self {
        let totals = Totals::default();
        assert!(METERS
            .lock()
            .unwrap()
            .insert(path.to_owned(), Arc::clone(&totals))
            .is_none());
        Self {
            path: path.to_owned(),
            totals,
            _open_hook: Registration::new(path, attach_on_open),
        }
    }

    pub(super) fn result(&self) -> (u64, Duration) {
        *self.totals.lock().unwrap()
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        METERS.lock().unwrap().remove(&self.path);
    }
}

fn find(path: &Path) -> Option<Totals> {
    METERS.lock().unwrap().get(path).cloned()
}

/// The first startup write happens inside the store opener, before a
/// returned Store or ContextDb can have its connection traced by a test.
pub(crate) fn attach_on_open(mut conn: Connection, path: &Path) -> Connection {
    if let Some(totals) = find(path) {
        conn.trace_v2(
            Events::SQLITE_TRACE_STMT | Events::SQLITE_TRACE_PROFILE,
            Some(trace(totals, false)),
        )
        .expect("startup write trace");
    }
    conn
}

pub(crate) fn mover_hold(conn: &Connection, held: Duration) {
    if let Some(totals) = conn.path().and_then(|path| find(Path::new(path))) {
        let mut totals = totals.lock().unwrap();
        totals.1 = totals.1.max(held);
    }
}

pub(in crate::harness_switch) fn attach(db: &ContextDb, store: &Store) {
    let Some(totals) = find(&db.path) else { return };
    db.with_connection(|conn| {
        conn.trace_v2(
            Events::SQLITE_TRACE_STMT | Events::SQLITE_TRACE_PROFILE,
            Some(trace(Arc::clone(&totals), true)),
        )
    })
    .expect("context write trace");
    store
        .trace_rehearsal(trace(totals, false))
        .expect("sessions write trace");
}

fn trace(totals: Totals, mover_connection: bool) -> impl FnMut(TraceEvent<'_>) {
    let mut transaction = false;
    let mut hold = None::<Instant>;
    move |event| {
        match event {
            TraceEvent::Stmt(_, sql) if !sql.starts_with("--") => {
                if sql.starts_with("BEGIN") {
                    transaction = true;
                } else if transaction && hold.is_none() && writes(sql) {
                    hold = Some(Instant::now());
                }
            }
            TraceEvent::Profile(statement, elapsed) => {
                let sql = statement.sql();
                let sql = sql.trim().trim_end_matches(';');
                if sql.starts_with("BEGIN IMMEDIATE") || sql.starts_with("BEGIN EXCLUSIVE") {
                    hold = Some(Instant::now());
                } else if sql == "COMMIT" || sql == "END" || sql == "ROLLBACK" {
                    transaction = false;
                    if let Some(started) = hold.take() {
                        let mut totals = totals.lock().unwrap();
                        totals.0 += 1;
                        // Context mover transactions report their existing
                        // timing sample; the sessions writer has no such hook.
                        if !mover_connection {
                            totals.1 = totals.1.max(started.elapsed());
                        }
                    }
                } else if !transaction && writes(sql) {
                    let mut totals = totals.lock().unwrap();
                    totals.0 += 1;
                    totals.1 = totals.1.max(elapsed);
                }
            }
            _ => {}
        }
    }
}

fn writes(sql: &str) -> bool {
    [
        "INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "ALTER", "DROP",
    ]
    .iter()
    .any(|verb| sql.trim_start().starts_with(verb))
}
