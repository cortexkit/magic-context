//! Read whether a queued import holds a name in the message search index.

use rusqlite::{params, Connection};

pub const ACTIVE_IMPORT: &str =
    "SELECT 1 FROM mc_import_records WHERE state IN ('finishing','in_progress')";

pub fn search_import_holds(
    conn: &Connection,
    session: &str,
    include_source: bool,
) -> rusqlite::Result<bool> {
    let condition = if include_source {
        "(source_session=?1 OR destination_session=?1)"
    } else {
        "destination_session=?1"
    };
    conn.prepare_cached(&format!("SELECT EXISTS({ACTIVE_IMPORT} AND {condition})"))?
        .query_row([session], |row| row.get(0))
}

pub fn search_import_claims_destination(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS({ACTIVE_IMPORT} AND destination_session=?1 AND destination_harness=?2)"
    ))?
    .query_row(params![session, harness], |row| row.get(0))
}
