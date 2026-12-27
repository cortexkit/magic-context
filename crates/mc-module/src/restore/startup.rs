use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cortexkit_restore::answer::codes;
use cortexkit_restore::folder::{Restored, RestoredStatus, REFUSED_NAME};
use cortexkit_restore::What;

use crate::{context_db, context_store_startup, storage_paths, store};

use super::{dreams, keep, read_only};

pub(crate) const STORE_UNREADABLE: &str = "store_unreadable";
type Stores = (context_db::ContextDb, store::Store);

/// A checked handoff. Reading it does not open either store.
pub struct Pending(Restored);

impl Pending {
    pub fn run(&self) -> Option<&str> {
        self.0.handoff.undo.as_ref()?;
        self.0.handoff.restore_run.as_deref()
    }

    /// Open upgraded stores and finish the handoff after registration.
    pub fn finish(
        self,
        context: &Path,
        lost: BTreeSet<String>,
        stopping: impl Fn() -> bool,
    ) -> Result<Stores, String> {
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
    Kept(keep::Boundary),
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
    match pending(context, module)? {
        Some(Pending(restored)) => {
            finish_at(restored, context, sessions, now, reached, || false, lost)
        }
        None => open_at_paths(context, &sessions()?),
    }
}

/// The ordinary open, under the serving lock and after checking for a restore.
pub fn open(context: &Path) -> Result<Stores, String> {
    open_at_paths(context, &storage_paths::store_path(context)?)
}

#[cfg(feature = "managed-settings")]
pub fn installed_task_kinds(context: &Path) -> std::collections::BTreeSet<String> {
    let mut kinds = crate::memory_profile::bundled_task_kinds();
    // The handoff puts a checkpointed database in place. Immutable access
    // cannot create SQLite sidecars before the module has registered.
    if let Some(recorded) = crate::sqlite_checkpoint::immutable(context)
        .ok()
        .as_ref()
        .and_then(crate::memory_profile::recorded_task_kinds)
    {
        kinds.extend(recorded);
    }
    kinds
}

fn open_at_paths(context: &Path, sessions: &Path) -> Result<Stores, String> {
    Ok((
        context_store_startup::open(context)?,
        store::Store::open(sessions)?,
    ))
}

pub fn pending(context: &Path, module: &str) -> Result<Option<Pending>, String> {
    let folder = context
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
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
        Ok(Some(document)) => document,
        Ok(None) => return Ok(None),
        Err(error) => {
            return Err(refusal(
                error.code(),
                &error,
                refuse_unparsed(folder, error.code()),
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
pub(super) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ck-mc: stopped while bringing back a backup; the next start can continue")
    }
}

impl std::error::Error for Stopped {}

fn finish_at(
    restored: Restored,
    context: &Path,
    sessions: impl FnOnce() -> Result<PathBuf, String>,
    now: impl FnOnce() -> i64,
    reached: impl Fn(Boundary),
    stopping: impl Fn() -> bool,
    lost: &BTreeSet<String>,
) -> Result<Stores, String> {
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
            code = keep::KEPT_NOT_WRITTEN;
            if !undo.is_absolute() {
                return Err("the previous stores are not in an absolute undo folder".into());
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
        let Some(context_version) = read_only::read(context, context_db::live_schema_version)?
        else {
            return Err("the context store is missing".into());
        };
        let Some(sessions_version) = read_only::read(&sessions_path, |conn| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        })?
        else {
            return Err("the session store is missing".into());
        };
        if !(i64::from(context_db::PLUGIN_SCHEMA_VERSION)..=i64::from(context_db::SCHEMA_VERSION))
            .contains(&context_version)
            || sessions_version > store::SCHEMA_VERSION
        {
            return Err("one of the store versions cannot be opened".into());
        }

        let db = context_store_startup::open_reporting(context, &|version| {
            // Progress is advisory; the durable commits and the final reply
            // still decide the outcome if this write cannot be made.
            progress.worked(u64::from(version), None, What::RECORDS);
        })?;
        reached(Boundary::ContextOpened);
        check_stop()?;
        let store = store::Store::open_for_restore(&sessions_path)?;
        if sessions_version < store::SCHEMA_VERSION {
            progress.worked(u64::from(store::SCHEMA_VERSION), None, What::CHATS);
        }
        reached(Boundary::StoresOpened);
        check_stop()?;

        let now = now();
        let key = match &restored.handoff.restore_run {
            Some(run) => format!("restore:run:{run}"),
            None => format!("restore:document:{}", restored.handoff.document_sha256()?),
        };
        if dreams::take_over(&db, &key, now)? {
            progress.worked(1, Some(2), What::RECORDS);
        }
        reached(Boundary::ContextTakenOver);
        check_stop()?;
        let stopped = store.stop_restored_wrapups(now)?;
        if stopped > 0 {
            progress.worked(2, Some(2), What::CHATS);
        }
        reached(Boundary::SessionsTakenOver);
        check_stop()?;
        if restored.handoff.undo.is_some() {
            code = keep::KEPT_NOT_WRITTEN;
        }
        keep::carry(
            &db,
            &store,
            keep::Carry {
                progress: &progress,
                scratch: context
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
                key: &key,
                now,
                lost,
                check_stop,
                reached: |boundary| reached(Boundary::Kept(boundary)),
            },
        )?;
        restored.done()?;
        Ok((db, store))
    };
    work().map_err(|error| {
        if error.is::<Stopped>() {
            error.to_string()
        } else {
            refusal(code, &error, restored.refuse(code))
        }
    })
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

fn refuse_unparsed(folder: &Path, code: &str) -> io::Result<()> {
    // Restored::refuse needs a parsed document. Report the parse failure
    // without replacing the unreadable document or publishing a partial file.
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer(file.as_file_mut(), &serde_json::json!({"code": code}))?;
    file.as_file().sync_all()?;
    file.persist(folder.join(REFUSED_NAME))?;
    Ok(())
}
