use std::collections::BTreeSet;

use cortexkit_role_compaction::read::SessionRef;

use crate::context_db::{ContextDb, StoredCompartment};
use crate::store::Store;
use crate::summary::dates::{search_time_near, search_times, summary_times, utc_day, StoredTimes};

/// The day a message was written, read the way a live session reads it when
/// it prints history: the times saved with the summaries first, then a search
/// of the stored messages. The lab has no transcript in memory to ask.
pub(super) fn date(
    rows: &mut [StoredCompartment],
    db: &ContextDb,
    key: &SessionRef,
    sessions: Option<&Store>,
) {
    let boundaries: BTreeSet<_> = rows
        .iter()
        .flat_map(|row| {
            [
                (row.start_message, row.start_message_id.as_str()),
                (row.end_message, row.end_message_id.as_str()),
            ]
        })
        .collect();
    let saved = sessions
        .map(|store| {
            let ids: BTreeSet<_> = boundaries
                .iter()
                .map(|&(_, id)| id)
                .filter(|id| !id.is_empty())
                .collect();
            store.message_times(key, &ids.into_iter().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let unsaved: Vec<_> = boundaries
        .into_iter()
        .filter(|(_, id)| !saved.contains_key(*id))
        .collect();

    let days = db.with_connection(|conn| {
        let name = crate::storage_name::storage_of(conn, &key.harness, &key.session)
            .ok()
            .flatten();
        let searched = name
            .as_ref()
            .map(|name| search_times(conn, name, &unsaved))
            .unwrap_or_default();
        let exact = |number, id: &str| {
            saved
                .get(id)
                .copied()
                .or_else(|| searched.get(&(number, id.to_owned())).copied())
                .and_then(utc_day)
        };
        let times = StoredTimes {
            saved: |near| sessions.and_then(|store| store.message_time_near(key, near)),
            searched: |near| {
                name.as_ref()
                    .and_then(|name| search_time_near(conn, name, near))
            },
        };
        rows.iter()
            .map(|row| {
                let mut start = exact(row.start_message, &row.start_message_id);
                let mut end = exact(row.end_message, &row.end_message_id);
                if start.is_none() || end.is_none() {
                    if let Some((first, last)) =
                        summary_times(&times, row.start_message, row.end_message)
                    {
                        start = start.or_else(|| utc_day(first));
                        end = end.or_else(|| utc_day(last));
                    }
                }
                start.zip(end)
            })
            .collect::<Vec<_>>()
    });
    for (row, day) in rows.iter_mut().zip(days) {
        (row.start_date, row.end_date) =
            day.map_or((None, None), |(start, end)| (Some(start), Some(end)));
    }
}
