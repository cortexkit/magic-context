//! The private, writable backup used by a project or chat import.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::old_store::{self, OldStoreRead};
use super::wire::{BusyDetail, Cause, Refusal, StoreUnavailableCause};
use crate::context_db::ContextDb;

const PREFIX: &str = "mc-import-snapshot-";
const SUFFIX: &str = ".db";
const RANDOM_LEN: usize = 16;
const SIDECARS: [&str; 4] = ["", "-journal", "-wal", "-shm"];

/// Owns the upgraded connection and its backing file. Close the connection
/// before removing the file. An op that attaches this file to another
/// connection must detach it before dropping the snapshot.
#[derive(Debug)]
pub struct Snapshot {
    connection: Connection,
    file: NamedTempFile,
}

impl Snapshot {
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn connection(&mut self) -> &mut Connection {
        &mut self.connection
    }
}

/// Prepare the one snapshot for an import, before its first module-store
/// write. Nothing to import is not an error and does not create a file.
pub fn take(old_store_path: &Path, module_store: &ContextDb) -> Result<Option<Snapshot>, Refusal> {
    let read = old_store::read_once(old_store_path, module_store, copy);
    let (schema, mut snapshot) = match read.map_err(|_| busy())? {
        OldStoreRead::None => return Ok(None),
        OldStoreRead::Unreadable { cause, .. } => {
            return Err(unavailable(cause, "the old context store cannot be read"));
        }
        OldStoreRead::Plugin { schema, value } => (schema, value?),
    };
    crate::context_migrations::upgrade_snapshot(&mut snapshot.connection, schema)
        .map_err(|error| unavailable(StoreUnavailableCause::MigrationFailed, error))?;
    Ok(Some(snapshot))
}

fn copy(source: &Connection, module_path: &Path) -> Result<Snapshot, Refusal> {
    let mut snapshot = create(module_path)?;
    backup_into(source, &mut snapshot.connection)?;
    Ok(snapshot)
}

pub(crate) fn create(module_path: &Path) -> Result<Snapshot, Refusal> {
    let (dir, prefix) = location(module_path).map_err(snapshot_failed)?;
    let file = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(SUFFIX)
        .rand_bytes(RANDOM_LEN)
        .tempfile_in(dir)
        .map_err(snapshot_failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(snapshot_failed)?;
    }
    let connection = crate::sqlite_checkpoint::open_context(
        file.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(backup_error)?;
    Ok(Snapshot { connection, file })
}

fn backup_into(source: &Connection, connection: &mut Connection) -> Result<(), Refusal> {
    {
        let backup = Backup::new(source, connection).map_err(backup_error)?;
        match backup.step(-1).map_err(backup_error)? {
            StepResult::Done => (),
            StepResult::Busy => return Err(busy()),
            result => {
                return Err(snapshot_failed(format!(
                    "backup did not finish: {result:?}"
                )))
            }
        }
    }
    // Keep rollback journals temporary even if the source used WAL.
    let mode: String = connection
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(backup_error)?;
    if mode != "delete" {
        return Err(snapshot_failed(format!("unexpected journal mode: {mode}")));
    }
    Ok(())
}

fn backup_error(error: rusqlite::Error) -> Refusal {
    if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
        return busy();
    }
    snapshot_failed(error)
}

fn snapshot_failed(error: impl std::fmt::Display) -> Refusal {
    unavailable(StoreUnavailableCause::SnapshotFailed, error.to_string())
}

fn unavailable(cause: StoreUnavailableCause, message: impl Into<String>) -> Refusal {
    Refusal::StoreUnavailable {
        message: message.into(),
        detail: Cause { cause },
    }
}

fn busy() -> Refusal {
    Refusal::Busy {
        message: "the old context store is busy".into(),
        detail: BusyDetail {
            retry_after_ms: 2_000,
        },
    }
}

fn location(module_path: &Path) -> io::Result<(PathBuf, String)> {
    let resolved = match module_path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => module_path.to_owned(),
        Err(error) => return Err(error),
    };
    let dir = resolved
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = resolved.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "module store has no file name")
    })?;
    // Two module databases in one folder have different serving locks. Their
    // startups must not remove one another's active snapshots.
    let prefix = format!("{PREFIX}{:x}-", Sha256::digest(name.as_encoded_bytes()));
    Ok((dir.to_owned(), prefix))
}

/// Called once under the serving lock, before any import task can run.
pub(crate) fn remove_leftovers(module_path: &Path) -> io::Result<()> {
    let (dir, prefix) = location(module_path)?;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| is_snapshot_name(name, &prefix))
            && entry.file_type()?.is_file()
        {
            match fs::remove_file(entry.path()) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn is_snapshot_name(name: &str, prefix: &str) -> bool {
    let Some(tail) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some((random, suffix)) = tail.split_at_checked(RANDOM_LEN) else {
        return false;
    };
    random.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && suffix
            .strip_prefix(SUFFIX)
            .is_some_and(|sidecar| SIDECARS.contains(&sidecar))
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
