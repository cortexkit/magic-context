//! Counts what SQLite does on one connection, for tests that hold a piece of
//! work to what it needs instead of to a time.

use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::Connection;

/// What a connection did since it was watched or last asked.
#[derive(Clone, Debug, Default)]
pub(crate) struct Counted {
    /// How often SQLite went round a loop, about once per row or index entry
    /// it looked at, also the ones no statement returned.
    pub steps: u64,
    /// Rows the statements returned.
    pub rows: u64,
    /// The text of every statement that ran, in order, without the ones
    /// SQLite runs itself for triggers and virtual tables.
    pub statements: Vec<String>,
}

impl Counted {
    /// How many statements ran whose text holds `part`.
    pub fn running(&self, part: &str) -> usize {
        self.statements
            .iter()
            .filter(|sql| sql.contains(part))
            .count()
    }
}

pub(crate) struct SqlWork(Arc<Mutex<Counted>>);

impl SqlWork {
    /// Count from now on. A connection has one such watch at a time.
    pub fn watch(conn: &mut Connection) -> Self {
        let counted = Arc::new(Mutex::new(Counted::default()));
        let steps = Arc::clone(&counted);
        conn.progress_handler(
            1,
            Some(move || {
                lock(&steps).steps += 1;
                false
            }),
        )
        .unwrap();
        let seen = Arc::clone(&counted);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_ROW,
            Some(move |event: TraceEvent<'_>| match event {
                TraceEvent::Row(_) => lock(&seen).rows += 1,
                TraceEvent::Stmt(statement, sql) if !sql.trim_start().starts_with("--") => {
                    let sql = statement.sql().into_owned();
                    lock(&seen).statements.push(sql);
                }
                _ => {}
            }),
        )
        .unwrap();
        Self(counted)
    }

    /// What was counted since the last call, which starts the count again.
    pub fn take(&self) -> Counted {
        std::mem::take(&mut *lock(&self.0))
    }
}

fn lock(counted: &Mutex<Counted>) -> std::sync::MutexGuard<'_, Counted> {
    counted.lock().unwrap_or_else(PoisonError::into_inner)
}
