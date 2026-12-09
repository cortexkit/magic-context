//! Opt-in measurement of the importer's individual SQLite transactions.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rusqlite::{
    trace::{TraceEvent, TraceEventCodes},
    Connection,
};

type Samples = Arc<Mutex<Vec<(String, Duration)>>>;
static METERS: Mutex<BTreeMap<PathBuf, Samples>> = Mutex::new(BTreeMap::new());

pub struct Meter {
    path: PathBuf,
    samples: Samples,
}

impl Meter {
    pub fn for_path(path: PathBuf) -> Self {
        let samples = Samples::default();
        assert!(METERS
            .lock()
            .unwrap()
            .insert(path.clone(), samples.clone())
            .is_none());
        Self { path, samples }
    }

    pub fn samples(&self) -> Vec<(String, Duration)> {
        std::mem::take(&mut *self.samples.lock().unwrap())
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        METERS.lock().unwrap().remove(&self.path);
    }
}

pub(super) fn attach(conn: &mut Connection, path: &Path) -> rusqlite::Result<()> {
    let Some(samples) = METERS.lock().unwrap().get(path).cloned() else {
        return Ok(());
    };
    let mut transaction = None::<(Instant, Option<String>)>;
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: TraceEvent<'_>| {
            let TraceEvent::Profile(statement, elapsed) = event else {
                return;
            };
            let sql = statement.sql();
            let mut words = sql.split_whitespace();
            match words.next() {
                // Explicit import transactions all use BEGIN IMMEDIATE. Begin
                // timing after the potentially contended acquisition returns;
                // include COMMIT and any automatic checkpoint it runs.
                Some("BEGIN") => transaction = Some((Instant::now(), None)),
                Some("COMMIT" | "ROLLBACK") => {
                    if let Some((began, Some(phase))) = transaction.take() {
                        samples.lock().unwrap().push((phase, began.elapsed()));
                    }
                }
                Some(verb @ ("INSERT" | "DELETE" | "UPDATE" | "REPLACE")) => {
                    let mut phase = move || {
                        let table = words
                            .find(|word| {
                                !matches!(*word, "INTO" | "FROM" | "OR" | "IGNORE" | "REPLACE")
                            })
                            .unwrap_or("unknown")
                            .split('(')
                            .next()
                            .unwrap_or("unknown");
                        format!("{verb} {table}")
                    };
                    if let Some((_, first)) = &mut transaction {
                        first.get_or_insert_with(phase);
                    } else {
                        // SQLite profiles an autocommit write as one statement;
                        // this upper bound includes any wait for its writer lock.
                        samples.lock().unwrap().push((phase(), elapsed));
                    }
                }
                _ => {}
            }
        }),
    )
}
