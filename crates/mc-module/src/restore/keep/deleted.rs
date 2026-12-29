use std::collections::BTreeSet;

use rusqlite::Connection;

use super::records;
use crate::retire::rows::CLOSED_STATES;

/// A durable deletion took these chats out of use even if the stores still
/// contain their rows. No deletion job from the old store is resumed here.
pub(super) fn closed_chats(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    conn.prepare(&format!(
        "SELECT session FROM retire_chats WHERE state IN {CLOSED_STATES}
         UNION SELECT session FROM project_removal_chats WHERE state IN ('started', 'done')
         UNION SELECT substr(key, length(?1) + 1) FROM context_store_meta WHERE substr(key, 1, length(?1)) = ?1",
    ))?.query_map([crate::import::DELETED_CHAT_PREFIX], |row| row.get(0))?.filter_map(records::lookup).collect()
}

pub(super) fn retired_agents(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    conn.prepare(&format!(
        "SELECT DISTINCT agent_id FROM retire_chats WHERE state IN {CLOSED_STATES}"
    ))?
    .query_map([], |row| row.get(0))?
    .filter_map(records::lookup)
    .collect()
}

/// Old project removal groups durably claim their work at authorization.
/// Items before the cursor were already decided, including rows the remover
/// left because they changed. Neither the old work nor its cursor travels.
pub(super) fn claimed_rows(conn: &Connection, kind: &str) -> rusqlite::Result<BTreeSet<i64>> {
    claimed_in(conn, "project_removal_groups", kind)
}

pub(super) fn claimed_observations(conn: &Connection) -> rusqlite::Result<BTreeSet<i64>> {
    claimed_in(
        conn,
        "import_source.project_removal_groups",
        "memory_observations",
    )
}

fn claimed_in(conn: &Connection, groups: &str, kind: &str) -> rusqlite::Result<BTreeSet<i64>> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT CAST(json_extract(item.value, '$.id') AS INTEGER)
           FROM {groups} g JOIN json_each(g.work_json) item
          WHERE g.state = 'deleting' AND CAST(item.key AS INTEGER) >= g.next_item
            AND json_extract(item.value, '$.kind') = ?1 AND json_type(item.value, '$.id') = 'integer'",
    ))?;
    let rows = statement.query_map([kind], |row| row.get(0))?;
    rows.collect()
}
