//! Projects whose memories stay on this computer.
//!
//! A newer version marks a project like that when a person's own chats run in
//! it and CortexKit doesn't manage it. This version never sets the mark, but
//! `ck upgrade --undo` can leave one in the store, and then the sharing must
//! still keep the project's rows back.

use rusqlite::Connection;

/// The mark is a `context_store_meta` row with this prefix and the project id.
pub(super) const PREFIX: &str = "ck_mc_local_project:";

pub(super) fn held(conn: &Connection, project: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1)",
        [format!("{PREFIX}{project}")],
        |row| row.get(0),
    )
}
