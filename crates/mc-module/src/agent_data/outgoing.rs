//! Durable exclusions for chats frozen or released by an outgoing cut.
//! The journal still determines what the runner and apps may serve.

use std::collections::BTreeMap;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::journal::{Contents, MovingState};

pub(crate) const PREFIX: &str = "outgoing_hold:";
pub(crate) const END: &str = "outgoing_hold;";
const GROUP: usize = 32;
const VERSION: u8 = 1;

#[derive(Deserialize, Serialize)]
struct Owner {
    version: u8,
    cut: String,
}

pub(crate) fn session_bounds(session: &str) -> (String, String) {
    let stem = format!("{PREFIX}{}", serde_json::json!(session));
    (format!("{stem}:"), format!("{stem};"))
}

pub(crate) fn key(harness: &str, session: &str) -> String {
    format!(
        "{}{}",
        session_bounds(session).0,
        serde_json::json!(harness)
    )
}

fn value(cut: &str) -> String {
    serde_json::to_string(&Owner {
        version: VERSION,
        cut: cut.to_owned(),
    })
    .expect("an outgoing hold serializes")
}

pub(crate) const OWNER_QUERY: &str = "SELECT value FROM schema_migrations_meta WHERE key = ?1";
pub(crate) const REPAIR_QUERY: &str = "SELECT key,value FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1
    WHERE key >= ?1 AND key < ?2";

pub(crate) fn owner(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> Result<Option<String>, String> {
    let raw = conn
        .prepare_cached(OWNER_QUERY)
        .and_then(|mut stmt| {
            stmt.query_row([key(harness, session)], |row| row.get::<_, String>(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    raw.map(|raw| {
        let owner: Owner = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        if owner.version != VERSION {
            return Err("unrecognized outgoing hold version".into());
        }
        Ok(owner.cut)
    })
    .transpose()
}

pub(crate) fn refuse_move(conn: &Connection, harness: &str, session: &str) -> Result<(), String> {
    if let Some(cut) = owner(conn, harness, session)? {
        return Err(format!("chat_held: {harness}/{session} has a hold record for outgoing agent-data cut {cut}; nothing of the chat was changed; retry when the chat is available here again, or after the module next starts if only the record remains"));
    }
    Ok(())
}

pub(super) enum Claim {
    Taken,
    LocalMove,
    OtherCut,
}

pub(super) fn claim(conn: &mut Connection, at: &SessionRef, cut: &str) -> Result<Claim, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    #[cfg(feature = "context-db-timing")]
    let (started, changes) = (std::time::Instant::now(), tx.total_changes());
    // Whichever writer commits first decides: if the mover's stage/ready
    // committed, we see its fences; if we commit first, stage/ready sees
    // this owner. Only write the journal freeze after this transaction.
    if super::install::mover_holds(&tx, at)? {
        return Ok(Claim::LocalMove);
    }
    if let Some(known) = owner(&tx, &at.harness, &at.session)? {
        return Ok(if known == cut {
            Claim::Taken
        } else {
            Claim::OtherCut
        });
    }
    tx.execute(
        "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
        params![key(&at.harness, &at.session), value(cut)],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    #[cfg(feature = "context-db-timing")]
    crate::context_db::timing::transaction(
        "prepare/outgoing_hold",
        conn.total_changes() - changes,
        started.elapsed(),
    );
    Ok(Claim::Taken)
}

fn active(contents: &Contents) -> BTreeMap<String, (&str, &str)> {
    let mut held = BTreeMap::new();
    for entry in &contents.sessions {
        let key = key(&entry.harness, &entry.session);
        if let Some(moving) = entry
            .moving
            .as_ref()
            .filter(|moving| moving.state == MovingState::Frozen)
        {
            held.insert(key, (entry.session.as_str(), moving.cut.as_str()));
        } else if let Some(released) = &entry.released {
            held.entry(key).or_insert((&entry.session, &released.cut));
        }
    }
    held
}

/// A durable journal edit has lifted this cut. Conditional removal cannot
/// take away another cut's claim, or another runner's old tombstone.
pub(super) fn lift(
    conn: &mut Connection,
    contents: &Contents,
    holds: Vec<(SessionRef, String)>,
) -> Result<(), String> {
    let held = active(contents);
    for (at, cut) in holds {
        let key = key(&at.harness, &at.session);
        if let Some((_, remaining)) = held.get(&key) {
            if *remaining != cut {
                conn.execute(
                    "UPDATE schema_migrations_meta SET value=?3 WHERE key=?1 AND value=?2",
                    params![key, value(&cut), value(remaining)],
                )
                .map_err(|error| error.to_string())?;
            }
        } else {
            conn.execute(
                "DELETE FROM schema_migrations_meta WHERE key=?1 AND value=?2",
                params![key, value(&cut)],
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// On startup the journal file is authoritative. Read only the outgoing hold
/// records from `context.db` (not the whole metadata table) and repair the
/// differences in small transactions before the module serves.
pub(crate) fn reconcile(conn: &mut Connection, contents: &Contents) -> Result<usize, String> {
    let held = active(contents);
    // A retired chat stays closed even if its old journal tombstone is kept.
    // Do not recreate an owner that the retire already deleted.
    let mut open = BTreeMap::new();
    for (key, (session, cut)) in held {
        if !crate::retire::rows::closed_chat(conn, session).map_err(|error| error.to_string())? {
            open.insert(key, value(cut));
        }
    }
    let rows = conn
        .prepare(REPAIR_QUERY)
        .and_then(|mut stmt| {
            stmt.query_map(params![PREFIX, END], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        })
        .map_err(|error| error.to_string())?;
    let mut edits = Vec::new();
    for key in rows.keys() {
        if !open.contains_key(key) {
            edits.push((key.as_str(), None));
        }
    }
    for (key, expected) in &open {
        if rows.get(key) != Some(expected) {
            edits.push((key.as_str(), Some(expected.as_str())));
        }
    }
    for group in edits.chunks(GROUP) {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        for (key, value) in group {
            match value {
                Some(value) => tx.execute(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                    params![key, value],
                ),
                None => tx.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [key]),
            }
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
    }
    Ok(edits.len())
}

#[cfg(all(test, feature = "context-db-timing"))]
#[path = "outgoing_hold_measurement_tests.rs"]
mod measurement;
