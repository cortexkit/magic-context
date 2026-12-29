//! What a move with closed history does with the tables whose rows keep their
//! chat's storage name ([`crate::storage_name`]).
//!
//! It changes no row there, on either side of the border. The rows up to the
//! border are the new chat's as they are: the commit only records that they
//! belong to its name. The rows after the border hold messages the
//! destination has written anew, with ids and perhaps numbers of its own. The
//! commit hands the chat's indexing progress to the new name with its dirty
//! mark right after the border, which makes the indexer delete those rows and
//! read the messages again from the new harness. Until it has, no reader
//! takes a row from there ([`storage_name::rows_through`]).
//!
//! So a move that never commits has changed nothing in these tables, and
//! nothing in them has to be repaired. The reads here take rows after the
//! border only, or single rows by their key.

use super::*;
use crate::storage_name::{self, clean_through, store_has_names};
use rusqlite::types::ToSql;
use std::collections::{BTreeMap, HashMap, HashSet};

fn text(error: rusqlite::Error) -> String {
    error.to_string()
}

/// Whether a move with closed history leaves this table to its commit: the
/// four tables that keep the storage name, the mapping itself, and the
/// indexing progress.
pub(super) fn left_to_commit(table: &str) -> bool {
    storage_name::TABLES.contains(&table)
        || matches!(table, "chat_storage_names" | "message_history_index")
}

/// Where the rows of the chat being moved are. A chat that keeps an earlier
/// name there can move only with its closed history: a list of all messages
/// would rename rows under a name that isn't the chat's.
pub(crate) fn source_name(
    conn: &Connection,
    (harness, session): (&str, &str),
    closed: bool,
) -> Result<StorageName, String> {
    let own = StorageName::own(harness, session);
    // A move is checked on the store as it is, which can be an older one.
    if !store_has_names(conn).map_err(text)? {
        return Ok(own);
    }
    let stored = storage_name::storage_of(conn, harness, session)
        .map_err(text)?
        .ok_or_else(|| already_moved(session))?;
    if !closed && stored != own {
        return Err(format!(
            "{}: the messages of {harness}/{session} are stored under an earlier name of the chat; only a list with closed history can move it",
            crate::agent_data::snapshot::SEALED_HISTORY
        ));
    }
    Ok(stored)
}

fn shared_id() -> String {
    "target_exists: another harness owns rows for this session id".into()
}

/// Look at every stored row of a chat for one of another harness. Only
/// `move.check` does this, on a read connection and before the chat is
/// frozen; a move repeats [`storage_name::other_harness_at`]. A chat with a
/// storage name of its own has the id to itself since it got it.
pub(super) fn check_all_rows(conn: &Connection, source: (&str, &str)) -> Result<(), String> {
    let stored = source_name(conn, source, true)?;
    if stored == StorageName::own(source.0, source.1)
        && storage_name::rows_of_another_harness(conn, &stored).map_err(text)?
    {
        return Err(shared_id());
    }
    Ok(())
}

/// Refuse a destination whose name or session id already belongs to a chat:
/// it has a storage name of its own, another chat's rows are stored under its
/// id, or it has rows there itself. Refuse too when a chat of another harness
/// has rows under the id the source's are stored under.
pub(super) fn check_destination(
    conn: &Connection,
    source: (&str, &str),
    target: (&str, &str),
    border: i64,
) -> Result<(), String> {
    let stored = source_name(conn, source, true)?;
    let exists = |sql: &str, args: &[&dyn ToSql]| -> Result<bool, String> {
        conn.query_row(&format!("SELECT EXISTS({sql})"), args, |row| row.get(0))
            .map_err(text)
    };
    let holds = |table: &str| {
        Err(format!(
            "target_exists: {table} already holds rows under {}/{}",
            target.0, target.1
        ))
    };
    if store_has_names(conn).map_err(text)?
        && (exists(
            "SELECT 1 FROM chat_storage_names WHERE session_id=?1 AND harness=?2",
            params![target.1, target.0],
        )? || exists(
            "SELECT 1 FROM chat_storage_names WHERE storage_session_id=?1
                AND NOT (session_id=?2 AND harness=?3)",
            params![target.1, source.1, source.0],
        )?)
    {
        return holds("chat_storage_names");
    }
    let mixed = storage_name::other_harness_at(conn, source, &stored).map_err(text)?
        || exists(
            "SELECT 1 FROM message_history_source WHERE session_id=?1 AND message_ordinal>?2 AND harness<>?3",
            params![stored.id(), border, stored.harness()],
        )?;
    if mixed {
        return Err(shared_id());
    }
    if target.1 != stored.session() {
        for table in storage_name::TABLES {
            // The full-text index can't be asked by session id. Each of its
            // rows also has one in `message_fts_rowid_map`, except while an
            // unfinished move or import is writing rows for the chat.
            let taken = if table == "message_history_fts" {
                crate::import::search_import_claims_destination(conn, target.0, target.1)
                    .map_err(text)?
                    || unfinished_search_plan_owns(conn, target)?
            } else {
                exists(
                    &format!("SELECT 1 FROM {table} WHERE session_id=?1"),
                    params![target.1],
                )?
            };
            if taken {
                return holds(table);
            }
        }
    }
    Ok(())
}

/// The highest tag number the source chat has, one row of an index.
fn highest_tag(conn: &Connection, stored: &StorageName) -> Result<u64, String> {
    conn.query_row(
        "SELECT tag_number FROM tags WHERE session_id=?1 AND harness=?2 AND tag_number IS NOT NULL
          ORDER BY tag_number DESC LIMIT 1",
        params![stored.id(), stored.harness()],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|tag| tag.unwrap_or(0).max(0) as u64)
    .map_err(text)
}

/// Refuse a list whose tag numbers end below one the chat has already used.
/// The runners compute the number new tags start above from the list alone,
/// so the reply can't correct it.
pub(super) fn check_tag_floor(
    conn: &Connection,
    stored: &StorageName,
    listed: u64,
) -> Result<(), String> {
    let used = highest_tag(conn, stored)?;
    if used > listed {
        return Err(format!(
            "list_unreadable: tag_floor {listed} is below number {used} that this chat has already used"
        ));
    }
    Ok(())
}

/// Refuse a list that names the source's messages otherwise than they are
/// known here. An exchanged or unknown id would move the reductions of one
/// message to another, or lose them.
///
/// The session's own index knows the messages best; for a number it doesn't
/// have, the message index does, as far as its rows are the chat's messages
/// ([`clean_through`]). `edited` are the
/// messages the applied view or a waiting drop edits. One of them that lies
/// after the source's cut must be listed. A message neither index has, yet or
/// any more, is no error.
pub(super) fn check_source_ids<'a>(
    conn: &Connection,
    stored: &StorageName,
    mut known: BTreeMap<u64, String>,
    (border, cut): (u64, u64),
    listed: impl Iterator<Item = (u64, &'a str)>,
    edited: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let through = clean_through(conn, stored).map_err(text)?;
    let mut rows = conn
        .prepare(
            "SELECT message_ordinal,message_id FROM message_history_source
              WHERE session_id=?1 AND harness=?2 AND message_ordinal>?3 AND message_ordinal<=?4",
        )
        .map_err(text)?;
    let border = crate::store::bind_unsigned(border).map_err(text)?;
    let rows = rows
        .query_map(
            params![stored.id(), stored.harness(), border, through],
            |row| Ok((crate::store::read_unsigned::<u64>(row, 0)?, row.get(1)?)),
        )
        .map_err(text)?;
    for row in rows {
        let (number, mid) = row.map_err(text)?;
        known.entry(number).or_insert(mid);
    }
    let numbers: HashMap<&str, u64> = known
        .iter()
        .map(|(&number, mid)| (mid.as_str(), number))
        .collect();
    let mut names = HashSet::new();
    for (number, mid) in listed {
        names.insert(mid);
        if let Some(other) = known.get(&number).filter(|known| *known != mid) {
            return Err(format!(
                "list_unreadable: source message {number} is {mid} in the list and {other} in Magic Context"
            ));
        }
        if let Some(other) = numbers.get(mid).filter(|known| **known != number) {
            return Err(format!(
                "list_unreadable: source message {mid} has number {number} in the list and {other} in Magic Context"
            ));
        }
    }
    for mid in edited {
        if numbers.get(mid).is_some_and(|&number| number > cut) && !names.contains(mid) {
            return Err(format!(
                "list_unreadable: source message {mid} has an edit, and the list doesn't name it"
            ));
        }
    }
    Ok(())
}

/// Whether the source's index has messages after the border that the list
/// doesn't name: its indexer read on after the list was made.
pub(super) fn advanced(
    conn: &Connection,
    source: (&str, &str),
    border: i64,
    mids: &HashSet<&str>,
    ordinals: &HashSet<i64>,
) -> Result<bool, String> {
    let stored = source_name(conn, source, true)?;
    let through = clean_through(conn, &stored).map_err(text)?;
    let indexed: Option<i64> = conn
        .query_row(
            "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id=?1 AND harness=?2",
            [source.1, source.0],
            |row| row.get(0),
        )
        .optional()
        .map_err(text)?;
    if indexed.is_some_and(|last| last > border && !ordinals.contains(&last)) {
        return Ok(true);
    }
    let mut rows = conn
        .prepare(
            "SELECT message_ordinal,message_id FROM message_history_source
              WHERE session_id=?1 AND harness=?2 AND message_ordinal>?3 AND message_ordinal<=?4
             UNION ALL SELECT message_ordinal,NULL FROM message_fts_rowid_map
              WHERE session_id=?1 AND message_ordinal>?3 AND message_ordinal<=?4",
        )
        .map_err(text)?;
    let mut rows = rows
        .query(params![stored.id(), stored.harness(), border, through])
        .map_err(text)?;
    while let Some(row) = rows.next().map_err(text)? {
        let mid: Option<String> = row.get(1).map_err(text)?;
        if !ordinals.contains(&row.get(0).map_err(text)?)
            || mid.is_some_and(|mid| !mids.contains(mid.as_str()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Give the chat's stored rows and its indexing progress to its new name, in
/// the transaction that commits the move. Fails when the source's name was
/// left behind since the move started.
pub(super) fn hand_over(
    tx: &Connection,
    source: (&str, &str),
    target: (&str, &str),
    border: i64,
) -> Result<(), String> {
    let stored = source_name(tx, source, true)?;
    let progress: Option<(i64, i64)> = tx
        .query_row(
            "SELECT last_indexed_ordinal,dirty_floor_ordinal FROM message_history_index
              WHERE session_id=?1 AND harness=?2",
            [source.1, source.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(text)?;
    if let Some((last, dirty)) = progress {
        // A lower mark stands: the indexer had not finished an earlier
        // clean-up, such as the one after the chat's previous switch.
        let dirty = if dirty > 0 {
            dirty.min(border + 1)
        } else {
            border + 1
        };
        tx.execute(
            "UPDATE message_history_index SET session_id=?1,harness=?2,
                    last_indexed_ordinal=?3,dirty_floor_ordinal=?4
              WHERE session_id=?5 AND harness=?6",
            params![
                target.1,
                target.0,
                last.min(dirty - 1),
                dirty,
                source.1,
                source.0
            ],
        )
        .map_err(text)?;
    } else {
        // Without progress nothing says how far the rows can be trusted, so
        // the indexer starts from the first message, as it did for the
        // source. Only the rows after the border must not be shown until it
        // gets there.
        tx.execute(
            "INSERT INTO message_history_index (session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at)
             SELECT ?1,?2,0,?3,0 WHERE
                EXISTS(SELECT 1 FROM message_history_source WHERE session_id=?4 AND message_ordinal>=?3)
                OR EXISTS(SELECT 1 FROM message_fts_rowid_map WHERE session_id=?4 AND message_ordinal>=?3)",
            params![target.1, target.0, border + 1, stored.id()],
        )
        .map_err(text)?;
    }
    // The name goes last: `set` takes progress of another harness under the
    // id for another chat's, and by now it is the destination's.
    storage_name::clear(tx, source).map_err(text)?;
    storage_name::set(tx, target, &stored).map_err(text)
}

pub(super) fn first_search_gap(conn: &Connection, session: &str) -> Result<Option<i64>, String> {
    mc_db::search_gaps::read(conn, session)
        .and_then(|gaps| {
            gaps.first()
                .map(|gap| crate::store::bind_unsigned(gap.first))
                .transpose()
        })
        .map_err(text)
}

/// A search gap records unreadable ordinals in this store. The destination
/// keeps the readable prefix but must try its own reads of the suffix.
pub(super) fn rewind_search_gap(
    tx: &Connection,
    source: &str,
    target: (&str, &str),
    floor: i64,
) -> Result<(), String> {
    tx.execute(
        "UPDATE message_history_index
            SET last_indexed_ordinal=MIN(last_indexed_ordinal,?3-1),
                dirty_floor_ordinal=MIN(COALESCE(NULLIF(dirty_floor_ordinal,0),?3),?3)
          WHERE harness=?1 AND session_id=?2",
        params![target.0, target.1, floor],
    )
    .map_err(text)?;
    mc_db::search_gaps::clear(tx, source).map_err(text)?;
    if source != target.1 {
        mc_db::search_gaps::clear(tx, target.1).map_err(text)?;
    }
    Ok(())
}
