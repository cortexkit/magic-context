use mc_db::startup_error::StoreFile;
use std::collections::BTreeSet;
use std::path::Path;

use super::records::{self, Inventory};
use super::{deleted, plan, sessions, source, ContextDb, Progress, Result, SessionEntry, Store};
use crate::restore::read_only;

/// The moves away from here that still count after another computer's backup
/// came back. A chat that this backup holds went to that computer, and with
/// it lost, the copy from the backup is the one to go on with. Chats carried
/// over from here are never among `releases`, so a replay gives the same answer.
pub(in crate::restore) fn closed_after(
    db: &ContextDb,
    store: &Store,
    releases: Vec<SessionEntry>,
) -> Result<Vec<SessionEntry>> {
    if releases.is_empty() {
        return Ok(releases);
    }
    let mut backup = BTreeSet::new();
    db.with_connection(|conn| plan::context_chats(conn, &mut backup, Inventory::Backup))
        .map_err(|error| read_only::identify(StoreFile::Context, error.into()))?;
    store
        .with_connection_for_restore(|conn| sessions::collect(conn, &mut backup, Inventory::Backup))
        .map_err(|error| read_only::identify(StoreFile::Sessions, error.into()))?;
    Ok(releases
        .into_iter()
        .filter(|one| {
            !backup.contains(&plan::Chat {
                harness: one.harness.clone(),
                session: one.session.clone(),
            })
        })
        .collect())
}

pub(in crate::restore) fn owned_overlap(
    (context, sessions_path): (&Path, &Path),
    undo: &Path,
    scratch: &Path,
    key: &str,
    progress: &Progress<'_>,
    (lost, releases): (&BTreeSet<String>, &[SessionEntry]),
) -> Result<bool> {
    let Some(Some(mut backup)) = read_only::read(context, |conn| {
        // After the first take-over write, replay can see chats that were
        // copied from undo. The original overlap check has already passed.
        if conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1)",
            [key],
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let mut backup = BTreeSet::new();
        plan::context_chats(conn, &mut backup, Inventory::Backup)?;
        Ok(Some(backup))
    })
    .map_err(|error| read_only::identify(StoreFile::Context, error))?
    else {
        return Ok(false);
    };
    read_only::read(sessions_path, |store| {
        sessions::collect(store, &mut backup, Inventory::Backup)
    })
    .map_err(|error| read_only::identify(StoreFile::Sessions, error))?
    .ok_or("the session store is missing")?;
    if backup.is_empty() {
        return Ok(false);
    }
    let Some(old) = source::old(
        undo.join(crate::storage_paths::CONTEXT_DB),
        source::Kind::Context,
        scratch,
        progress,
    )?
    else {
        return Ok(false);
    };
    let conn = old.connection();
    let erased = deleted::closed_chats(conn)?;
    let released = releases
        .iter()
        .map(|one| (one.harness.as_str(), one.session.as_str()))
        .collect::<BTreeSet<_>>();
    let mut statement = conn.prepare("SELECT harness, session, agent_id FROM session_agent")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(chat) = records::lookup(plan::chat_row(row)).transpose()? {
            if backup.contains(&chat)
                && !erased.contains(&chat.session)
                && !released.contains(&(chat.harness.as_str(), chat.session.as_str()))
                && !lost.contains(&row.get::<_, String>(2)?)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
