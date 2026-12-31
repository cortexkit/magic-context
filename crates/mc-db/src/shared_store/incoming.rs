use std::time::Duration;

use mc_share::{
    store::{Credit, Unavailable, Update},
    Version,
};

use super::{
    apply, display, get_row, records, shared_changes, state_and_change, write_row, SqliteStore,
    WinnerHook,
};

pub(super) struct Incoming {
    versions: Vec<Version>,
    source: Option<Credit>,
}

enum Chunk {
    Settled {
        drained: bool,
        result: shared_changes::Settled,
    },
    Projected(usize, Vec<display::Undisplayed>),
}

impl Incoming {
    /// Keep a version's proof of where it was read separate from the metadata
    /// that marks the entire envelope complete.
    pub(super) fn take(update: &mut Update) -> Option<Self> {
        let (versions, source) = match update {
            Update::Read {
                position, versions, ..
            } => (versions, Some(Credit::Message(position.number))),
            Update::Merge {
                source, versions, ..
            } => (versions, source.clone()),
            _ => return None,
        };
        if versions.is_empty() {
            return None;
        }
        let versions = std::mem::take(versions);
        Some(Self { versions, source })
    }

    pub(super) fn run(
        mut self,
        store: &SqliteStore,
        hook: Option<&dyn WinnerHook>,
        end: Update,
    ) -> Result<(), Unavailable> {
        if hook.is_some() {
            // The winner hook runs once per id. With no hook, keep mailbox
            // order for row change counters, like the in-memory store.
            self.versions.sort_by(|a, b| a.id().cmp(b.id()));
        }
        // The wire layer has opened and validated the entire envelope. Read
        // existing records too, so a database that can't be read at the last
        // row cannot let the first chunk through. A body with valid wire
        // syntax does not have to be displayable, and a damaged version
        // counts as missing. Each chunk reads its winners afresh.
        store
            .busy
            .read(|| {
                Ok((|| {
                    // A large part must not hold the connection that serves chat
                    // writes just to read and validate old SQLite records.
                    let reader = store.reader.as_ref().expect("reader initialized");
                    let tx = reader.unchecked_transaction()?;
                    if super::change_over::converting(&tx)? {
                        return Ok(false);
                    }
                    state_and_change(&tx)?;
                    let mut last = None;
                    for version in &self.versions {
                        if last != Some(version.id()) {
                            get_row(&tx, version.id())?;
                            last = Some(version.id());
                        }
                    }
                    Ok(true)
                })())
            })
            .and_then(|ready| ready.then_some(()).ok_or(Unavailable))?;

        let mut end = Some(end);
        let mut offset = 0;
        while offset < self.versions.len() {
            let next = store.write_started(|tx, began| {
                let budget = store.batch_budget();
                let settled = store.settle_tx(tx, shared_changes::BATCH_ROWS, &budget)?;
                if settled.rows != 0 {
                    // Settling and projecting both need room for work at
                    // their end. Give projection a fresh transaction.
                    return Ok(Chunk::Settled {
                        drained: !shared_changes::has_notes(tx)?,
                        result: settled,
                    });
                }

                let (_, before_change) = state_and_change(tx)?;
                // Leave room for flushes from the winner hook and for the
                // final envelope bookkeeping before releasing the writer.
                let budget = if store.write_checkpoint.is_some() {
                    let work = Duration::from_millis(20);
                    #[cfg(test)]
                    let work = store.receive_work.unwrap_or(work);
                    budget.with_deadline(began, work)
                } else {
                    budget
                };
                let mut change = before_change;
                let mut end_at = offset;
                let mut rows = 0;
                // Mail commits receipt metadata in the same chunk. With a
                // file, avoid opening the projection guard just to replay
                // an unchanged row that already holds this file's credit.
                let mut projecting =
                    hook.is_some() && !matches!(&self.source, Some(Credit::File(_)));
                if let Some(hook) = hook.filter(|_| projecting) {
                    hook.begin(tx)?;
                }
                let mut undisplayed = Vec::new();
                // Transaction setup alone can spend the budget. Advance one
                // whole row before checking it, or this part can never finish.
                loop {
                    let start_at = end_at;
                    let id = self.versions[start_at].id();
                    let before = records::mended_row(tx, id, &mut change)?;
                    let mut row = before.clone();
                    while let Some(version) = self.versions.get(end_at).filter(|v| v.id() == id) {
                        let previous = row.clone();
                        row.merge(version.clone(), self.source.clone());
                        change = write_row(tx, id, &previous, &mut row, change)?;
                        end_at += 1;
                    }
                    records::note_received(tx, &before, &row)?;
                    if let Some(hook) = hook {
                        if let Some(new) = row.winner().filter(|new| Some(*new) != before.winner())
                        {
                            if !projecting {
                                hook.begin(tx)?;
                                projecting = true;
                            }
                            undisplayed.extend(display::project(
                                tx,
                                hook,
                                store.display_build.as_deref(),
                                before.winner(),
                                new,
                            )?);
                        }
                    }
                    rows += 1;
                    if end_at == self.versions.len() || budget.full(rows) {
                        break;
                    }
                }
                if change != before_change {
                    records::save_change(tx, change)?;
                }
                if let Some(hook) = hook.filter(|_| projecting) {
                    hook.finish(tx)?;
                }
                if end_at == self.versions.len() {
                    apply(
                        tx,
                        None,
                        end.take().expect("only the last chunk closes the envelope"),
                    )?;
                }
                Ok(Chunk::Projected(end_at, undisplayed))
            })?;
            match next {
                Chunk::Settled { drained, result } => {
                    result.committed(&store.db);
                    if !drained {
                        store.after_commit()?;
                        return Err(Unavailable);
                    }
                }
                Chunk::Projected(end_at, undisplayed) => {
                    #[cfg(test)]
                    store.incoming_sizes.borrow_mut().push(end_at - offset);
                    offset = end_at;
                    for notice in undisplayed {
                        notice.committed();
                    }
                    if let Some(hook) = hook {
                        hook.committed(&store.db);
                    }
                    #[cfg(test)]
                    if let Some(left) = store.stop_after_chunks.get() {
                        store.stop_after_chunks.set(left.checked_sub(1));
                        if left <= 1 && offset < self.versions.len() {
                            store.stop_after_chunks.set(None);
                            store.after_commit()?;
                            return Err(Unavailable);
                        }
                    }
                }
            }
            store.after_commit()?;
        }
        Ok(())
    }
}
