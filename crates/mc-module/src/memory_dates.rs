//! Creation and recorded text-change times for memory rows shown to callers.

use std::collections::HashMap;

use rusqlite::{params_from_iter, Connection};

pub(crate) struct Dates {
    pub created_at: i64,
    pub text_changed_at: Option<i64>,
}

fn sql(count: usize) -> String {
    let ids = vec!["?"; count].join(", ");
    // Revision zero records a creation, not an edit. Older history that did
    // not record after_text cannot tell us whether the text changed.
    format!(
        "SELECT m.id, m.created_at, MAX(h.applied_at)
           FROM memories AS m
           LEFT JOIN memory_history AS h ON h.memory_id = m.id
            AND h.revision > 0 AND h.after_text <> h.previous_text
          WHERE m.id IN ({ids})
          GROUP BY m.id"
    )
}

pub(crate) fn read(
    conn: &Connection,
    ids: impl ExactSizeIterator<Item = i64>,
) -> rusqlite::Result<HashMap<i64, Dates>> {
    if ids.len() == 0 {
        return Ok(HashMap::new());
    }
    conn.prepare(&sql(ids.len()))?
        .query_map(params_from_iter(ids), |row| {
            Ok((
                row.get(0)?,
                Dates {
                    created_at: row.get(1)?,
                    text_changed_at: row.get(2)?,
                },
            ))
        })?
        .collect()
}
