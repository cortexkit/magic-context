//! The nightly task kinds the memory packs on this computer declare, for the
//! settings schema ck-mc declares (`config::review::settings_schema`).
//!
//! The bundled packs are always on this computer, and a project that chose no
//! pack uses them, so their kinds always count. A pack installed through
//! Entorhinal adds its kinds: when Entorhinal accepts ck-mc's acknowledgement
//! of an install, the enabled task kinds of everything that install holds are
//! recorded in `mc.db`'s metadata table. The next start reads the record
//! before it declares the schema, without waiting for Entorhinal.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use super::{bundled, list, text};
use crate::context_db::ContextDb;

/// The `schema_migrations_meta` key of the record: a JSON array of task
/// kinds. One record for the whole computer, written over at each accepted
/// acknowledgement.
pub const RECORD_KEY: &str = "ck_mc_installed_task_kinds";

/// The kinds of the tasks in a profile body that run: the nightly engine
/// never runs a task declared with `enabled: false`.
pub(super) fn enabled_kinds(body: &Value) -> impl Iterator<Item = String> + '_ {
    list(body, "tasks")
        .iter()
        .filter(|task| task["enabled"].as_bool().unwrap_or(true))
        .map(|task| text(task, "kind").to_owned())
        .filter(|kind| !kind.is_empty())
}

/// The task kinds of the bundled packs, which every project that chose no
/// pack uses.
pub fn bundled_task_kinds() -> BTreeSet<String> {
    bundled::swe()
        .map(|profile| enabled_kinds(&profile.body).collect())
        .unwrap_or_default()
}

/// Write `kinds` as the record, replacing the one before.
pub fn record(conn: &Connection, kinds: &BTreeSet<String>) -> rusqlite::Result<()> {
    let value = serde_json::to_string(kinds).expect("a set of strings serializes");
    conn.execute(
        "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![RECORD_KEY, value],
    )?;
    Ok(())
}

/// The recorded kinds, or `None` when nothing was recorded yet or the record
/// can't be read.
pub fn recorded(conn: &Connection) -> Option<BTreeSet<String>> {
    read_record(conn)?
}

fn read_record(conn: &Connection) -> Option<Option<BTreeSet<String>>> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [RECORD_KEY],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    saved.as_deref().map(serde_json::from_str).transpose().ok()
}

/// Distinguish an installation with no custom task record from an unreadable
/// inventory. A settings rewrite must not assume a custom task is absent.
pub fn checked_installed_kinds(conn: &Connection) -> Option<BTreeSet<String>> {
    let bundled = bundled::swe().ok()?;
    let mut kinds: BTreeSet<_> = enabled_kinds(&bundled.body).collect();
    kinds.extend(read_record(conn)?.into_iter().flatten());
    Some(kinds)
}

/// The task kinds of every memory pack on this computer: the bundled packs'
/// and those recorded at the last accepted acknowledgement of an install.
pub fn installed_task_kinds(db: &ContextDb) -> BTreeSet<String> {
    let mut kinds = bundled_task_kinds();
    kinds.extend(
        db.with_connection(|conn| recorded(conn))
            .unwrap_or_default(),
    );
    kinds
}

#[cfg(test)]
#[path = "task_kinds_tests.rs"]
mod tests;
