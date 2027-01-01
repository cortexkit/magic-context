use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mc_db::startup_error::{StartupError, StoreFile};
use rusqlite::Connection;

pub(super) fn identify(
    store: StoreFile,
    error: Box<dyn std::error::Error + Send + Sync>,
) -> Box<dyn std::error::Error + Send + Sync> {
    match error
        .downcast_ref::<rusqlite::Error>()
        .and_then(|error| store.damage(error))
    {
        Some(damage) => StartupError::Damaged(damage, error.to_string()).into(),
        None => error,
    }
}

pub(super) fn read<T>(
    path: &Path,
    query: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<Option<T>, Box<dyn std::error::Error + Send + Sync>> {
    if !file_exists(path)? {
        // What is only in the log can't be counted, so it isn't "nothing".
        if crate::context_store_startup::is_gone_beside_its_log(path)? {
            return Err("the store is gone, but its log is still there".into());
        }
        return Ok(None);
    }
    let in_use = file_exists(&sidecar(path, "-wal"))? || file_exists(&sidecar(path, "-journal"))?;
    let conn = if in_use {
        // A live or interrupted store can hold committed pages in the WAL.
        // Read under SQLite's shared locks, without holding up a busy writer.
        let conn = crate::sqlite_checkpoint::read_only(path)?;
        conn.busy_timeout(Duration::from_millis(50))?;
        conn
    } else {
        // A cleanly stopped store needs neither a lock nor any sidecar files.
        crate::sqlite_checkpoint::immutable(path)?
    };
    Ok(Some(query(&conn)?))
}

fn file_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("store path is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
