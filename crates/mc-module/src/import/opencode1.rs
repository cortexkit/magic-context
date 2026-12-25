use std::{collections::HashMap, path::Path};

use super::old_store;
use super::positions::{mismatch, numbering_error};
use super::wire::{ListMismatchCause, Refusal};
use crate::move_renumber::{opencode1_to_2, HostMessage, OpenCode1Row, OpenCode2Row};

pub(super) fn converted_order(
    database: Option<&Path>,
    session: &str,
    listed: &[HostMessage],
) -> Result<Vec<HostMessage>, Refusal> {
    let unavailable = |reason: &str| {
        mismatch(
            ListMismatchCause::Opencode1OrderUnavailable,
            format!("OpenCode 1 order is unavailable for {session}: {reason}"),
        )
    };
    let database = database.ok_or_else(|| unavailable("no database in the listing"))?;
    let numbered: HashMap<_, _> = listed
        .iter()
        .filter(|row| row.entry.is_some())
        .map(|row| (row.mid.as_str(), row.finished_summary))
        .collect();
    let rows = read_order(database, session, &numbered)
        .map_err(|error| unavailable(&error.to_string()))?;
    let converted = listed
        .iter()
        .map(|row| OpenCode2Row {
            id: row.mid.clone(),
            number: row.entry,
            compaction: row.entry.is_none(),
        })
        .collect::<Vec<_>>();
    opencode1_to_2(&rows, &converted).map_err(numbering_error)
}

/// The session's rows in the plugin's order. `numbered` holds the messages
/// the runner's list numbers, each with its finished-summary flag.
///
/// The plugin gave a finished summary no number. Such a row is often missing
/// from the list: with each compaction marker the plugin itself wrote one, and
/// the conversion to OpenCode 2 drops it. Taken for an ordinary message that
/// was left out, it would shift every later number by one, so the old row is
/// asked. Only the rows the list doesn't number are read that way; the others
/// need nothing but the index.
fn read_order(
    database: &Path,
    session: &str,
    numbered: &HashMap<&str, bool>,
) -> Result<Vec<OpenCode1Row>, old_store::ReadError> {
    old_store::read_database(
        database,
        2,
        |db| {
            let mut order = db.prepare(
                "SELECT id FROM message WHERE session_id = ?1 ORDER BY time_created, id",
            )?;
            // The plugin's own rule (`read-session-raw.ts`).
            let mut finished = db.prepare(
                "SELECT CASE WHEN json_valid(data)
                    THEN COALESCE(json_type(data, '$.summary'), '') = 'true'
                         AND COALESCE(json_extract(data, '$.finish'), '') = 'stop'
                    ELSE 0 END
                 FROM message WHERE id = ?1",
            )?;
            let mids = order
                .query_map([session], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mids.into_iter()
                .map(|mid| {
                    let finished_summary = match numbered.get(mid.as_str()) {
                        Some(&finished) => finished,
                        None => finished.query_row([&mid], |row| row.get(0))?,
                    };
                    Ok(OpenCode1Row {
                        mid,
                        finished_summary,
                    })
                })
                .collect()
        },
        |_| true,
    )
}
