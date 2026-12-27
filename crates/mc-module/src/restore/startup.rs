use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cortexkit_restore::answer::codes;
use cortexkit_restore::folder::{Restored, RestoredStatus, REFUSED_NAME};
use cortexkit_restore::What;

use crate::{context_db, context_store_startup, storage_paths, store};

use super::{dreams, read_only};

pub(crate) const STORE_UNREADABLE: &str = "store_unreadable";
type Stores = (context_db::ContextDb, store::Store);

/// Open both stores under the serving lock. Nothing may register or start
/// background work until the restore, if any, has been acknowledged.
pub fn open(context: &Path, module: &str) -> Result<Stores, String> {
    open_at(
        context,
        || storage_paths::store_path(context),
        module,
        crate::summary::account_wait::now_ms,
        |_| (),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Boundary {
    ContextOpened,
    StoresOpened,
    ContextTakenOver,
    SessionsTakenOver,
}

pub(super) fn open_at(
    context: &Path,
    sessions: impl FnOnce() -> Result<PathBuf, String>,
    module: &str,
    now: impl FnOnce() -> i64,
    reached: impl Fn(Boundary),
) -> Result<Stores, String> {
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
        Ok(None) => {
            let sessions = sessions()?;
            return Ok((
                context_store_startup::open(context)?,
                store::Store::open(&sessions)?,
            ));
        }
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

    let work = || -> Result<Stores, Box<dyn std::error::Error + Send + Sync>> {
        let sessions_path = sessions()?;
        if storage_paths::same_store_file(context, &sessions_path)? {
            return Err("the context and session stores resolve to the same file".into());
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
            let _ = restored.write_progress(u64::from(version), None, What::RECORDS);
        })?;
        reached(Boundary::ContextOpened);
        let store = store::Store::open(&sessions_path)?;
        if sessions_version < store::SCHEMA_VERSION {
            let _ = restored.write_progress(u64::from(store::SCHEMA_VERSION), None, What::CHATS);
        }
        reached(Boundary::StoresOpened);

        let now = now();
        let key = match &restored.handoff.restore_run {
            Some(run) => format!("restore:run:{run}"),
            None => format!("restore:document:{}", restored.handoff.document_sha256()?),
        };
        if dreams::take_over(&db, &key, now)? {
            let _ = restored.write_progress(1, Some(2), What::RECORDS);
        }
        reached(Boundary::ContextTakenOver);
        let stopped = store.stop_restored_wrapups(now)?;
        if stopped > 0 {
            let _ = restored.write_progress(2, Some(2), What::CHATS);
        }
        reached(Boundary::SessionsTakenOver);
        restored.done()?;
        Ok((db, store))
    };
    work().map_err(|error| refusal(STORE_UNREADABLE, &error, restored.refuse(STORE_UNREADABLE)))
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
