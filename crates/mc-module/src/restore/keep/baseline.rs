use std::collections::BTreeSet;

use cortexkit_restore::What;
use mc_db::startup_error::StoreFile;
use rusqlite::TransactionBehavior;

use crate::agent_data::journal::SessionEntry;
use crate::agent_data::restored_baseline;
use crate::agent_data::snapshot::{self, BaselineForm};
use crate::restore::read_only;
use crate::sqlite_checkpoint::durable_commits;

use super::{plan, records::Inventory, sessions, ContextDb, Progress, Result, Stopped, Store};
use plan::Chat;

pub(in crate::restore) fn settle_backup_moves(
    db: &ContextDb,
    store: &Store,
    key: &str,
    releases: &[SessionEntry],
    check_stop: impl Fn() -> std::result::Result<(), Stopped>,
) -> Result<BTreeSet<(String, String)>> {
    let done = format!("{key}:moves-settled");
    let omitted_key = format!("{key}:incomplete-installs");
    db.with_connection(|db| {
        durable_commits(db, |db| {
            if let Some(omitted) = plan::read(db, &done)? {
                return Ok(omitted);
            }
            let omitted =
                crate::agent_data::restore::settle(db, store, releases, &omitted_key, check_stop)?;
            let tx = db.transaction()?;
            plan::write(&tx, &done, &omitted)?;
            tx.execute(
                "DELETE FROM context_store_meta WHERE key = ?1",
                [&omitted_key],
            )?;
            tx.commit()?;
            Ok(omitted)
        })
    })
    .map_err(|error| read_only::identify(StoreFile::Context, error))
}

pub(in crate::restore) fn record_baselines(
    db: &ContextDb,
    store: &Store,
    key: &str,
    progress: &Progress<'_>,
    (releases, omitted): (&[SessionEntry], &BTreeSet<(String, String)>),
    check_stop: impl Fn() -> std::result::Result<(), Stopped>,
) -> Result<impl Fn(&SessionEntry) -> bool> {
    let restored = &progress.restored.handoff;
    let marker = format!("{key}:baselines");
    let kept = format!("{key}:kept");
    let reset = db.with_connection(|db| {
        durable_commits(db, |db| -> Result<BTreeSet<Chat>> {
            if let Some(reset) = plan::read(db, &marker)? {
                return Ok(reset);
            }
            crate::summary::two_pass::turn_two::release_at_restart(db)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut chats = BTreeSet::new();
            plan::context_chats(&tx, &mut chats, Inventory::Backup)?;
            store.with_connection_for_restore(|conn| {
                sessions::collect(conn, &mut chats, Inventory::Backup)
            }).map_err(|error| read_only::identify(StoreFile::Sessions, error.into()))?;
            if restored.undo.is_some() {
                if let Some(kept) = plan::read::<plan::Plan>(&tx, &kept)? {
                    for chat in kept.chats {
                        chats.remove(&chat);
                    }
                }
            }
            let released = releases
                .iter()
                .map(|one| (one.harness.as_str(), one.session.as_str()))
                .collect::<BTreeSet<_>>();
            let closed = super::deleted::closed_chats(&tx)?;
            restored_baseline::clear(&tx)?;
            let total = chats.len() as u64;
            let mut reset = BTreeSet::new();
            for (index, chat) in chats.into_iter().enumerate() {
                check_stop()?;
                progress.worked(index as u64 + 1, Some(total), What::CHATS);
                let name = (chat.harness.as_str(), chat.session.as_str());
                if restored.this_computer && released.contains(&name) {
                    // This backup can predate the export; its rows, not the
                    // old export's digest, decide whether the copy changed.
                    reset.insert(chat.clone());
                }
                if closed.contains(&chat.session)
                    || omitted.contains(&(chat.harness.clone(), chat.session.clone()))
                {
                    continue;
                }
                match snapshot::fingerprint_for(
                    &tx,
                    &chat.harness,
                    &chat.session,
                    BaselineForm::ProjectNeutral,
                ) {
                    Ok(digest) => {
                        restored_baseline::write(&tx, &chat.harness, &chat.session, &digest.digest)?
                    }
                    Err(error) => tracing::warn!(
                        harness = %chat.harness, session = %chat.session, %error,
                        "ck-mc: restored session rows could not be read for a comparison baseline"
                    ),
                }
            }
            // A restart after this commit need only finish the journal and handoff.
            plan::write(&tx, &marker, &reset)?;
            tx.commit()?;
            Ok(reset)
        })
    }).map_err(|error| read_only::identify(StoreFile::Context, error))?;
    Ok(move |one: &SessionEntry| {
        reset.contains(&Chat {
            harness: one.harness.clone(),
            session: one.session.clone(),
        })
    })
}
