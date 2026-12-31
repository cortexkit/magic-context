use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cortexkit_restore::answer::codes;
use cortexkit_restore::folder::{
    FolderError, Handoff, Refusal, Restored, RestoredStatus, REFUSED_NAME,
};
use cortexkit_restore::What;
use mc_db::startup_error::{Damage, Sign, StartupError, StoreFile};

use crate::causes::{FONSO_NOT_MADE_HERE, KEPT_NOT_WRITTEN, STORE_UNREADABLE};
use crate::{context_db, context_store_startup, storage_paths, store};

use super::{dreams, keep, read_only, undone};

type Stores = (context_db::ContextDb, store::Store);

/// A checked handoff. Reading it does not open either store.
pub struct Pending(Restored);

impl Pending {
    pub fn handoff(&self) -> &Handoff {
        &self.0.handoff
    }

    /// Open upgraded stores and finish the handoff after registration.
    pub fn finish(
        self,
        context: &Path,
        confirmed: keep::run::Confirmed,
        stopping: impl Fn() -> bool,
    ) -> Result<Stores, StartupError> {
        let lost = confirmed.map_err(|error| {
            let code = codes::FOLDER_UNREADABLE;
            refusal(code, &error, self.0.refuse(code))
        })?;
        finish_at(
            self.0,
            context,
            || storage_paths::store_path(context),
            crate::summary::account_wait::now_ms,
            |_| (),
            stopping,
            &lost,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Boundary {
    ContextOpened,
    StoresOpened,
    ContextTakenOver,
    SessionsTakenOver,
    BackupMovesSettled,
    Kept(keep::Boundary),
    BaselinesRecorded,
    ReleasesRecorded,
}

#[cfg(test)]
pub(super) fn open_at(
    context: &Path,
    sessions: impl FnOnce() -> Result<PathBuf, String>,
    module: &str,
    now: impl FnOnce() -> i64,
    reached: impl Fn(Boundary),
) -> Result<Stores, String> {
    open_at_with_lost(context, sessions, module, now, reached, &BTreeSet::new())
}

#[cfg(test)]
pub(super) fn open_at_with_lost(
    context: &Path,
    sessions: impl FnOnce() -> Result<PathBuf, String>,
    module: &str,
    now: impl FnOnce() -> i64,
    reached: impl Fn(Boundary),
    lost: &BTreeSet<String>,
) -> Result<Stores, String> {
    let result = match pending(context, module)? {
        Some(Pending(restored)) => {
            finish_at(restored, context, sessions, now, reached, || false, lost)
        }
        None => open_at_paths(context, &sessions()?, now),
    };
    result.map_err(|error| error.to_string())
}

/// The ordinary open, under the serving lock and after checking for a restore.
pub fn open(context: &Path) -> Result<Stores, StartupError> {
    open_at_paths(
        context,
        &storage_paths::store_path(context)?,
        crate::memory_writes::now_ms,
    )
}

#[cfg(feature = "managed-settings")]
pub fn installed_task_kinds(context: &Path) -> Option<std::collections::BTreeSet<String>> {
    // The handoff puts a checkpointed database in place. Immutable access
    // cannot create SQLite sidecars before the module has registered.
    let conn = crate::sqlite_checkpoint::immutable(context).ok()?;
    crate::memory_profile::task_kinds::checked_installed_kinds(&conn)
}

fn open_at_paths(
    context: &Path,
    sessions: &Path,
    now: impl FnOnce() -> i64,
) -> Result<Stores, StartupError> {
    // Before `sessions.db` too: opening it already needs room on the disk.
    context_store_startup::remove_import_leftovers(context)?;
    let sessions_was_empty = context_store_startup::is_empty_file(sessions);
    let prepared = store::SessionsOpen::existing(sessions)?;
    if context_store_startup::is_empty_file(context) {
        // With a chat in `sessions.db`, `mc.db` has been in use, and its
        // memories and summaries are gone. Without one it was never more than
        // a first start's file, and the open below creates it again.
        let has_chats = prepared
            .as_ref()
            .map_or(Ok(false), store::SessionsOpen::has_chats)
            .map_err(|error| StoreFile::Sessions.sqlite(error, |error| error.to_string()))?;
        if has_chats {
            return Err(Damage {
                store: StoreFile::Context,
                sign: Sign::Empty,
            }
            .into());
        }
    }
    let db = context_store_startup::open(context)?;
    let sessions = store::Store::open_for_start(sessions, prepared)?;
    if sessions_was_empty && holds_summaries(&db) {
        tracing::warn!("ck-mc: sessions.db was empty although mc.db holds summaries of chats; each chat's state is read from its runner again");
    }
    undone::settle(&db, now);
    Ok((db, sessions))
}

fn holds_summaries(db: &context_db::ContextDb) -> bool {
    db.with_connection(|conn| {
        conn.query_row("SELECT EXISTS (SELECT 1 FROM compartments)", [], |row| {
            row.get(0)
        })
    })
    .unwrap_or(false)
}

pub(super) fn folder_of(context: &Path) -> &Path {
    context
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn pending(context: &Path, module: &str) -> Result<Option<Pending>, String> {
    let folder = folder_of(context);
    // A refusal is CortexKit's signal to put the previous stores back. Even
    // if the problem goes away, this module must not start using either store
    // while CortexKit may be putting it back.
    match Restored::status(folder) {
        Ok(RestoredStatus::Refused { code }) => {
            return Err(format!("ck-mc: restored stores were refused ({code}); waiting for CortexKit to put back the previous stores"));
        }
        // An unreadable refusal still blocks startup. A bad handoff without
        // a refusal is reported below, where the module can write one.
        Err(error) if !matches!(fs::symlink_metadata(folder.join(REFUSED_NAME)), Err(error) if error.kind() == io::ErrorKind::NotFound) =>
        {
            return Err(format!(
                "ck-mc: could not read the restore refusal: {error}"
            ));
        }
        _ => (),
    }
    let restored = match Restored::take(folder) {
        Ok(document) => {
            if let Err(error) = keep::space::sweep(folder) {
                tracing::warn!(%error, "ck-mc: could not clear earlier restore scratch directories");
            }
            let Some(document) = document else {
                return Ok(None);
            };
            document
        }
        Err(error) => {
            return Err(refusal(
                error.code(),
                &error,
                Restored::refuse_in(folder, error.code()),
            ));
        }
    };
    if restored.handoff.module != module {
        let code = codes::OTHER_MODULE;
        return Err(refusal(
            code,
            &"the backup is for another module",
            restored.refuse(code),
        ));
    }
    if restored.handoff.entries.iter().any(|entry| {
        entry.formats.iter().any(|(store, version)| {
            let supported = match store.as_str() {
                storage_paths::CONTEXT_DB => context_db::SCHEMA_VERSION,
                storage_paths::SESSION_DB => store::SCHEMA_VERSION,
                _ => return true,
            };
            *version > u64::from(supported)
        })
    }) {
        let code = codes::UPDATE_REQUIRED;
        return Err(refusal(
            code,
            &"the backup needs a newer version",
            restored.refuse(code),
        ));
    }

    Ok(Some(Pending(restored)))
}

#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ck-mc: stopped while bringing back a backup; the next start can continue")
    }
}

impl std::error::Error for Stopped {}

pub(super) fn finish_at(
    restored: Restored,
    context: &Path,
    sessions: impl FnOnce() -> Result<PathBuf, String>,
    now: impl FnOnce() -> i64,
    reached: impl Fn(Boundary),
    stopping: impl Fn() -> bool,
    lost: &BTreeSet<String>,
) -> Result<Stores, StartupError> {
    let check_stop = || if stopping() { Err(Stopped) } else { Ok(()) };
    let mut code = STORE_UNREADABLE;
    let progress = keep::Progress::new(&restored);
    let work = || -> Result<Stores, Box<dyn std::error::Error + Send + Sync>> {
        check_stop()?;
        let sessions_path = sessions()?;
        if storage_paths::same_store_file(context, &sessions_path)? {
            return Err("the context and session stores resolve to the same file".into());
        }
        if let Some(undo) = restored.handoff.undo.as_deref().map(Path::new) {
            code = KEPT_NOT_WRITTEN;
            if !undo.is_absolute() {
                return Err("the previous stores are not in an absolute undo folder".into());
            }
            if !fs::metadata(undo).is_ok_and(|metadata| metadata.is_dir()) {
                return Err("the previous stores' undo folder is missing or unreadable".into());
            }
            for name in [storage_paths::CONTEXT_DB, storage_paths::SESSION_DB] {
                let old = undo.join(name);
                if storage_paths::same_store_file(&old, context)?
                    || storage_paths::same_store_file(&old, &sessions_path)?
                {
                    return Err("the previous stores in undo overlap the restored stores".into());
                }
            }
            code = STORE_UNREADABLE;
        }
        let context_version = read_only::read(context, context_db::live_schema_version);
        let sessions_version = read_only::read(&sessions_path, |conn| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        });
        if matches!(context_version, Ok(Some(v)) if v > i64::from(context_db::SCHEMA_VERSION))
            || matches!(sessions_version, Ok(Some(v)) if v > store::SCHEMA_VERSION)
        {
            code = codes::UPDATE_REQUIRED;
            return Err("one of the stores needs a newer version".into());
        }
        let context_version = context_version
            .map_err(|error| read_only::identify(StoreFile::Context, error))?
            .ok_or("the context store is missing")?;
        let sessions_version = sessions_version
            .map_err(|error| read_only::identify(StoreFile::Sessions, error))?
            .ok_or("the session store is missing")?;
        if context_version < i64::from(context_db::PLUGIN_SCHEMA_VERSION) {
            return Err("one of the store versions cannot be opened".into());
        }

        let key = match &restored.handoff.restore_run {
            Some(run) => format!("restore:run:{run}"),
            None => format!("restore:document:{}", restored.handoff.document_sha256()?),
        };
        let scratch = context
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let undo = restored.handoff.undo.as_deref().map(Path::new);
        let releases = undo.map_or_else(Vec::new, |undo| {
            crate::agent_data::journal::read_releases(&undo.join(storage_paths::CONTEXT_DB))
        });
        let overlaps = || -> keep::Result<bool> {
            match undo.filter(|_| !restored.handoff.this_computer) {
                Some(undo) => keep::owned_overlap(
                    (context, &sessions_path),
                    undo,
                    scratch,
                    &key,
                    &progress,
                    (lost, &releases),
                ),
                None => Ok(false),
            }
        };
        let current = context_version == i64::from(context_db::SCHEMA_VERSION)
            && sessions_version == store::SCHEMA_VERSION;
        let local_fonso = "a chat in the backup belongs to a Fonso on this computer";
        // A store already at the current version can be checked without even
        // the routine SQLite writes that go with opening for service.
        if current && overlaps()? {
            code = FONSO_NOT_MADE_HERE;
            return Err(local_fonso.into());
        }
        let db = keep::space::opening_typed(context_store_startup::open_reporting(
            context,
            &|version| {
                // Progress is advisory; the durable commits and the final reply
                // still decide the outcome if this write cannot be made.
                progress.worked(u64::from(version), None, What::RECORDS);
            },
        ))?;
        reached(Boundary::ContextOpened);
        check_stop()?;
        let store =
            keep::space::opening_typed(store::Store::open_for_restore_typed(&sessions_path))?;
        if sessions_version < store::SCHEMA_VERSION {
            progress.worked(u64::from(store::SCHEMA_VERSION), None, What::CHATS);
        }
        reached(Boundary::StoresOpened);
        check_stop()?;
        if !current && overlaps()? {
            code = FONSO_NOT_MADE_HERE;
            return Err(local_fonso.into());
        }
        let releases = if restored.handoff.this_computer {
            releases
        } else {
            keep::closed_after(&db, &store, releases)?
        };
        check_stop()?;
        let now = now();
        let (taken_over, reminder_floor) = dreams::take_over(&db, &key, now, || {
            undo.and_then(|undo| keep::previous_reminders(undo, scratch, &progress))
        })
        .map_err(|error| read_only::identify(StoreFile::Context, error.into()))?;
        if taken_over {
            progress.worked(1, Some(2), What::RECORDS);
        }
        reached(Boundary::ContextTakenOver);
        check_stop()?;
        let stopped = store
            .stop_restored_wrapups(now, reminder_floor)
            .map_err(|error| read_only::identify(StoreFile::Sessions, error.into()))?;
        if stopped > 0 {
            progress.worked(2, Some(2), What::CHATS);
        }
        reached(Boundary::SessionsTakenOver);
        check_stop()?;
        // A partly installed chat can have no context rows until its next
        // batch. Finish the backup's moves before deciding which chats came
        // only from undo.
        // The bulk move replay reports ordinary restore errors, not typed store damage.
        let omitted = keep::settle_backup_moves(&db, &store, &key, &releases, check_stop)?;
        reached(Boundary::BackupMovesSettled);
        check_stop()?;
        if restored.handoff.undo.is_some() {
            code = KEPT_NOT_WRITTEN;
        }
        keep::carry(
            &db,
            &store,
            &releases,
            keep::Carry {
                progress: &progress,
                scratch,
                key: &key,
                now,
                lost,
                check_stop,
                reached: |boundary| reached(Boundary::Kept(boundary)),
            },
        )?;
        #[cfg(target_os = "macos")]
        if sessions_version < store::SCHEMA_VERSION {
            store
                .with_connection_for_restore(|conn| {
                    crate::sqlite_checkpoint::flush_restored_session_upgrade(conn)
                })
                .map_err(|error| read_only::identify(StoreFile::Sessions, error.into()))?;
        }
        let reset = keep::record_baselines(
            &db,
            &store,
            &key,
            &progress,
            (&releases, &omitted),
            check_stop,
        )?;
        reached(Boundary::BaselinesRecorded);
        check_stop()?;
        crate::agent_data::journal::carry_releases(context, &releases, reset)?;
        reached(Boundary::ReleasesRecorded);
        check_stop()?;
        restored.done()?;
        Ok((db, store))
    };
    work().map_err(|error| {
        if error.is::<Stopped>() {
            error.to_string().into()
        } else if let Some(damage) = error
            .downcast_ref::<StartupError>()
            .and_then(StartupError::damage)
        {
            refuse_damage(&restored, code, damage)
        } else if keep::space::is_full(error.as_ref()) {
            tracing::warn!(%error, "ck-mc: there is not enough room to bring back the backup");
            let mut refused = Refusal::new(codes::NO_ROOM);
            if let Some(short) = error.downcast_ref::<keep::space::Shortfall>() {
                refused = refused
                    .with_value("needs_bytes", short.needs_bytes)
                    .with_value("free_bytes", short.free_bytes);
            }
            refusal(codes::NO_ROOM, &error, restored.refuse_with(&refused)).into()
        } else {
            refusal(code, &error, refuse(&restored, code)).into()
        }
    })
}

/// Refuse with the cause beside the code, so that `ck` can tell the person why
/// the old data stayed.
fn refuse(restored: &Restored, code: &str) -> Result<(), FolderError> {
    let refused = Refusal::new(code);
    restored.refuse_with(&match crate::causes::of_restore(code) {
        Some(causes) => refused.with_causes(&causes),
        None => refused,
    })
}

fn refuse_damage(restored: &Restored, code: &str, damage: Damage) -> StartupError {
    // The refusal marker is needed to roll back the restore even when the
    // installed database is damaged. Do not write to the stores.
    if let Err(error) = refuse(restored, code) {
        tracing::warn!(%error, "ck-mc: could not write the restore refusal for a damaged store");
    }
    damage.into()
}

fn refusal(
    code: &str,
    error: &dyn std::fmt::Display,
    written: Result<(), impl std::fmt::Display>,
) -> String {
    let message = format!("ck-mc: restored stores were refused ({code}): {error}");
    match written {
        Ok(()) => message,
        Err(error) => format!("{message}; could not write the refusal: {error}"),
    }
}
