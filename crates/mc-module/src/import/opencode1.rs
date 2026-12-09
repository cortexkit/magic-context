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
    let summaries: HashMap<_, _> = listed
        .iter()
        .map(|row| (row.mid.as_str(), row.finished_summary))
        .collect();
    let rows = read_order(database, session, &summaries)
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

fn read_order(
    database: &Path,
    session: &str,
    summaries: &HashMap<&str, bool>,
) -> Result<Vec<OpenCode1Row>, old_store::ReadError> {
    // The list carries the host's finished-summary flag. The v1 table is
    // needed only for membership and order, not to read message content.
    old_store::read_database(
        database,
        2,
        |db| {
            let mut statement = db.prepare(
                "SELECT id FROM message WHERE session_id = ?1 ORDER BY time_created, id",
            )?;
            let rows = statement.query_map([session], |row| {
                let mid: String = row.get(0)?;
                Ok(OpenCode1Row {
                    finished_summary: summaries.get(mid.as_str()).copied().unwrap_or(false),
                    mid,
                })
            })?;
            rows.collect()
        },
        |_| true,
    )
}
