//! Carry the previous stores' work into a placed backup, before it can serve.

mod baseline;
mod context;
mod deleted;
mod evidence;
mod history;
mod memories;
mod overlap;
mod plan;
mod records;
pub(super) use baseline::{record_baselines, settle_backup_moves};
pub(super) use overlap::{closed_after, owned_overlap};
pub(crate) use records::Notice;
pub(super) mod run;
mod sessions;
mod sharing;
pub(super) mod source;
pub(super) mod space;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use cortexkit_restore::folder::Restored;
use cortexkit_restore::What;
use rusqlite::Connection;

use super::startup::Stopped;
use crate::agent_data::journal::SessionEntry;
use crate::sqlite_checkpoint::durable_commits;
use crate::{context_db::ContextDb, storage_paths, store::Store};

type Fault = Box<dyn std::error::Error + Send + Sync>;
pub(super) type Result<T> = std::result::Result<T, Fault>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Boundary {
    Sharing,
    List,
    Memories,
    ProjectNotes,
    ContextChat(usize),
    SessionChat(usize),
    Done,
}

pub(super) struct Carry<'a, S, R> {
    pub progress: &'a Progress<'a>,
    pub scratch: &'a Path,
    pub key: &'a str,
    pub now: i64,
    pub lost: &'a BTreeSet<String>,
    pub check_stop: S,
    pub reached: R,
}

pub(super) fn previous_reminders(
    undo: &Path,
    scratch: &Path,
    progress: &Progress<'_>,
) -> Option<u64> {
    // Use a private snapshot when the undo store has SQLite sidecars. Even
    // a read-only connection can change undo's shared memory file.
    let old = source::old(
        undo.join(storage_paths::SESSION_DB),
        source::Kind::Sessions,
        scratch,
        progress,
    )
    .ok()
    .flatten()?;
    super::wrapups::reminder_high_water(old.connection())
        .ok()
        .flatten()
}

pub(super) fn carry(
    db: &ContextDb,
    store: &Store,
    releases: &[SessionEntry],
    work: Carry<'_, impl Fn() -> std::result::Result<(), Stopped>, impl Fn(Boundary)>,
) -> Result<()> {
    let restored = work.progress.restored;
    let Some(undo) = restored.handoff.undo.as_deref().map(Path::new) else {
        return Ok(());
    };
    let key = format!("{}:kept", work.key);
    let moved = releases
        .iter()
        .map(|entry| plan::Chat {
            harness: entry.harness.clone(),
            session: entry.session.clone(),
        })
        .collect();
    let finished = db.with_connection(|conn| plan::read::<bool>(conn, &format!("{key}:done")))?;
    if finished == Some(true) {
        return Ok(());
    }
    let context = source::old(
        undo.join(storage_paths::CONTEXT_DB),
        source::Kind::Context,
        work.scratch,
        work.progress,
    )?;
    // Only the context store can tell which Fonso owns a chat.
    let sessions = if context.is_some() {
        source::old(
            undo.join(storage_paths::SESSION_DB),
            source::Kind::Sessions,
            work.scratch,
            work.progress,
        )?
    } else {
        None
    };
    (work.check_stop)()?;
    sharing::prepare_backup(
        db,
        context.as_ref().map(source::Old::connection),
        &work.check_stop,
        &work.reached,
    )?;
    // During the copy, a statement can read the attached undo store and
    // write the installed store. SQLite's error code does not identify which
    // file failed, so leave those errors to the ordinary restore refusal.
    db.with_connection(|db| {
        store.with_connection_for_restore(|store| {
            let old_context = context.as_ref().map(source::Old::connection);
            let old_sessions = sessions.as_ref().map(source::Old::connection);
            if let Some(context) = &context {
                db.execute("ATTACH DATABASE ?1 AS import_source", [context.uri()?])?;
            }
            if let Some(sessions) = &sessions {
                store.execute("ATTACH DATABASE ?1 AS previous", [sessions.uri()?])?;
            }
            let result = durable_commits(db, |db| {
                durable_commits(store, |store| {
                    carry_on(db, store, (old_context, old_sessions), &key, &moved, work)
                })
            });
            if context.is_some() {
                db.execute_batch("DETACH DATABASE import_source")?;
            }
            if sessions.is_some() {
                store.execute_batch("DETACH DATABASE previous")?;
            }
            result
        })
    })
}

fn carry_on(
    db: &mut Connection,
    store: &mut Connection,
    (old_context, old_sessions): (Option<&Connection>, Option<&Connection>),
    key: &str,
    moved: &BTreeSet<plan::Chat>,
    work: Carry<'_, impl Fn() -> std::result::Result<(), Stopped>, impl Fn(Boundary)>,
) -> Result<()> {
    let Carry {
        now,
        lost,
        progress,
        check_stop,
        reached,
        ..
    } = work;
    let plan = plan::load_or_record(
        db,
        store,
        (old_context, old_sessions),
        key,
        now,
        lost,
        moved,
    )?;
    progress.worked(1, None, What::RECORDS);
    reached(Boundary::List);
    check_stop()?;
    if old_context.is_some() {
        context::personal_projects(db)?;
    }
    let numbers = memories::restore(db, old_context, key, &plan, progress)?;
    reached(Boundary::Memories);
    check_stop()?;
    let notes = context::project_notes(db, old_context, key, &plan, progress)?;
    progress.worked(2, None, What::RECORDS);
    reached(Boundary::ProjectNotes);
    let cursor = format!("{key}:chats");
    let skipped_key = format!("{key}:skipped_chats");
    let started: usize = plan::read(db, &cursor)?.unwrap_or_default();
    let mut skipped: Vec<usize> = plan::read(db, &skipped_key)?.unwrap_or_default();
    let session_tables = old_sessions
        .map(sessions::tables)
        .transpose()?
        .unwrap_or_default();
    for (index, chat) in plan.chats.iter().enumerate().skip(started) {
        check_stop()?;
        let mut context_tx = db.savepoint()?;
        let session_tx = store.savepoint()?;
        let copied = (|| -> Result<()> {
            if let Some(old) = old_context {
                let projects = old_sessions
                    .map(|old| sessions::projects(old, chat))
                    .transpose()?
                    .unwrap_or_default();
                context::chat(
                    &context_tx,
                    old,
                    chat,
                    &numbers.map,
                    &notes.map,
                    &projects,
                    plan.backup_publications
                        .get(&chat.session)
                        .map_or(&[], Vec::as_slice),
                )?;
            }
            if old_sessions.is_some() {
                sessions::chat(&session_tx, &session_tables, chat, plan.now)?;
            }
            Ok(())
        })();
        let omission = match copied {
            Ok(()) => {
                session_tx.commit()?;
                None
            }
            Err(error) if records::bad_record(error.as_ref()) => {
                session_tx.finish()?;
                context_tx.rollback()?;
                skipped.push(index);
                plan::write(&context_tx, &skipped_key, &skipped)?;
                Some(error)
            }
            Err(error) => return Err(error),
        };
        // An interruption here leaves no cursor advance. The sessions half can be
        // replaced on replay; the context half and its outcome commit together.
        reached(Boundary::SessionChat(index));
        plan::write(&context_tx, &cursor, &(index + 1))?;
        context_tx.commit()?;
        if let Some(error) = omission {
            records::skipped(
                "chat",
                format_args!("{}/{}", chat.harness, chat.session),
                &error,
            );
        }
        reached(Boundary::ContextChat(index));
        progress.worked(index as u64 + 1, Some(plan.chats.len() as u64), What::CHATS);
    }
    check_stop()?;
    let done = db.transaction()?;
    Notice {
        at_ms: plan.now,
        chats: skipped.len(),
        memories: numbers.skipped,
        notes: notes.skipped,
    }
    .write(&done)?;
    plan::write(&done, &format!("{key}:done"), &true)?;
    done.commit()?;
    reached(Boundary::Done);
    Ok(())
}

pub(super) struct Progress<'a> {
    restored: &'a Restored,
    last: std::cell::Cell<Option<Instant>>,
}

impl<'a> Progress<'a> {
    pub(super) fn new(restored: &'a Restored) -> Self {
        Self {
            restored,
            last: Default::default(),
        }
    }

    pub(super) fn worked(&self, done: u64, total: Option<u64>, what: impl Into<What>) {
        let now = Instant::now();
        if self
            .last
            .get()
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(10))
            && self.restored.write_progress(done, total, what).is_ok()
        {
            self.last.set(Some(now));
        }
    }
}
