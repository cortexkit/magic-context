//! Carry the previous stores' work into a placed backup, before it can serve.

mod context;
mod deleted;
mod memories;
mod plan;
pub(super) mod run;
mod sessions;
mod sharing;
mod source;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use cortexkit_restore::folder::Restored;
use cortexkit_restore::What;
use rusqlite::Connection;

use super::startup::Stopped;
use crate::{context_db::ContextDb, storage_paths, store::Store};

pub(crate) const KEPT_NOT_WRITTEN: &str = "kept_not_written";
type Fault = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Fault>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Boundary {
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

pub(super) fn carry(
    db: &ContextDb,
    store: &Store,
    work: Carry<'_, impl Fn() -> std::result::Result<(), Stopped>, impl Fn(Boundary)>,
) -> Result<()> {
    let restored = work.progress.restored;
    let Some(undo) = restored.handoff.undo.as_deref().map(Path::new) else {
        return Ok(());
    };
    let key = format!("{}:kept", work.key);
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
    let sessions = source::old(
        undo.join(storage_paths::SESSION_DB),
        source::Kind::Sessions,
        work.scratch,
        work.progress,
    )?;
    (work.check_stop)()?;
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
            let result = durable(db, |db| {
                durable(store, |store| {
                    carry_on(db, store, old_context, old_sessions, &key, work)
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

fn durable<T>(conn: &mut Connection, work: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
    let synchronous: i32 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let result = work(conn);
    conn.pragma_update(None, "synchronous", synchronous)?;
    result
}

fn carry_on(
    db: &mut Connection,
    store: &mut Connection,
    old_context: Option<&Connection>,
    old_sessions: Option<&Connection>,
    key: &str,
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
    let plan = plan::load_or_record(db, store, old_context, old_sessions, key, now, lost)?;
    progress.worked(1, None, What::RECORDS);
    reached(Boundary::List);
    check_stop()?;
    let numbers = memories::restore(db, key, &plan, progress)?;
    reached(Boundary::Memories);
    check_stop()?;
    let notes = context::project_notes(db, key, &plan, progress)?;
    progress.worked(2, None, What::RECORDS);
    reached(Boundary::ProjectNotes);
    let started: usize = plan::read(db, &format!("{key}:chats"))?.unwrap_or_default();
    let session_tables = old_sessions
        .map(sessions::tables)
        .transpose()?
        .unwrap_or_default();
    // The cursor commits with each chat's context rows, after the previous
    // chat finished in both stores. Replay the latest chat's session rows.
    for (index, chat) in plan
        .chats
        .iter()
        .enumerate()
        .skip(started.saturating_sub(1))
    {
        check_stop()?;
        if index >= started {
            let tx = db.transaction()?;
            if let Some(old) = old_context {
                let projects = old_sessions
                    .map(|old| sessions::projects(old, chat))
                    .transpose()?
                    .unwrap_or_default();
                context::chat(&tx, old, chat, &numbers, &notes, &projects)?;
            }
            plan::write(&tx, &format!("{key}:chats"), &(index + 1))?;
            tx.commit()?;
            reached(Boundary::ContextChat(index));
        }
        if old_sessions.is_some() {
            sessions::chat(store, &session_tables, chat, plan.now)?;
            reached(Boundary::SessionChat(index));
        }
        progress.worked(index as u64 + 1, Some(plan.chats.len() as u64), What::CHATS);
    }
    check_stop()?;
    plan::write(db, &format!("{key}:done"), &true)?;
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
