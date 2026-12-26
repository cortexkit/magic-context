//! Make the private backup of the old store that project and chat imports
//! read. [`super::copies`] keeps one and shares it between operations.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// The old store's tables that an import reads, and those whose rows the
/// upgrade of the copy moves into one of them (`user_memories` and
/// `memory_placement` into `memories`). Search text is read from its index's
/// content table; the word index beside it is built anew.
pub(super) const READ_TABLES: &[&str] = &[
    "compartment_chunk_embeddings",
    "compartment_events",
    "compartment_history_versions",
    "compartment_score_revisions",
    "compartment_score_selections",
    "compartments",
    "embedding_identity_active",
    "embedding_registrations",
    "git_commit_embeddings",
    "git_commits",
    "memories",
    "memory_clause_evidence",
    "memory_conflict_links",
    "memory_embedding_watermarks",
    "memory_embeddings",
    "memory_history",
    "memory_journal",
    "memory_placement",
    "memory_successor_links",
    "memory_verifications",
    "message_fts_rowid_map",
    "message_history_fts_content",
    "message_history_index",
    "message_history_source",
    "notes",
    "pending_ops",
    "primers",
    "project_key_files",
    "project_key_files_version",
    "retrospective_processed_windows",
    "session_meta",
    "session_meta_chunks",
    "tags",
    "user_memories",
];

/// Owns the upgraded connection and its backing file. Close the connection
/// before removing the file.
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

    /// Close the only writable connection. The file is complete afterwards:
    /// it keeps no journal beside it, so it can be opened as immutable.
    pub(super) fn into_file(self) -> Result<NamedTempFile, Refusal> {
        self.connection
            .close()
            .map_err(|(_, error)| backup_error(error))?;
        Ok(self.file)
    }
}

/// Prepare a snapshot, before an operation's first module-store write.
/// Nothing to import is not an error and does not create a file.
pub fn take(old_store_path: &Path, module_store: &ContextDb) -> Result<Option<Snapshot>, Refusal> {
    let mut had_wal = false;
    let mut copied = Duration::ZERO;
    let read = old_store::read_once(
        old_store_path,
        module_store,
        &mut had_wal,
        |source, module_path| {
            let started = Instant::now();
            let snapshot = copy(source, module_path);
            copied = started.elapsed();
            snapshot
        },
    );
    let (schema, mut snapshot) = match read.map_err(|_| busy())? {
        OldStoreRead::None => return Ok(None),
        OldStoreRead::Unreadable { cause, .. } => {
            return Err(unreadable(cause));
        }
        OldStoreRead::Plugin { schema, value } => (schema, value?),
    };
    // Check before the upgrade, which could fail on the damage with another
    // answer, or carry on over it.
    let started = Instant::now();
    check(&snapshot.connection)?;
    let checked = started.elapsed();
    let started = Instant::now();
    crate::context_migrations::upgrade_snapshot(&mut snapshot.connection, schema)
        .map_err(|error| unavailable(StoreUnavailableCause::MigrationFailed, error))?;
    tracing::info!(
        bytes = fs::metadata(snapshot.path()).map_or(0, |file| file.len()),
        copy_ms = copied.as_millis(),
        check_ms = checked.as_millis(),
        upgrade_ms = started.elapsed().as_millis(),
        had_wal,
        "ck-mc: prepared a copy of the old store for imports"
    );
    Ok(Some(snapshot))
}

/// Refuse a copy whose [`READ_TABLES`] are damaged. The backup copies pages as
/// they are, so the copy has the old store's damage, and unlike the store it
/// can't change during the check.
///
/// A check of one table reads that table and its indexes and nothing else. A
/// check of the whole store would also read what no import needs, such as the
/// kept outputs of dropped tool calls, and compare every word index with its
/// text. `quick_check` finds broken pages, a page used twice within a table,
/// unreadable rows and an index with too few or too many entries. It doesn't
/// find altered text in a sound row, for which SQLite keeps no checksum, an
/// index entry with a wrong value, or a page that two tables claim.
fn check(copy: &Connection) -> Result<(), Refusal> {
    // The list of tables first: a table that damage took off it would look
    // like one that the store never had.
    check_table(copy, "sqlite_schema")?;
    let mut exists = copy
        .prepare("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)")
        .map_err(backup_error)?;
    for table in READ_TABLES {
        // An older store lacks the tables that later versions added.
        if exists
            .query_row([table], |row| row.get::<_, bool>(0))
            .map_err(backup_error)?
        {
            check_table(copy, table)?;
        }
    }
    Ok(())
}

fn check_table(copy: &Connection, table: &str) -> Result<(), Refusal> {
    let found = copy.query_row(&format!("PRAGMA quick_check('{table}')"), [], |row| {
        row.get::<_, String>(0)
    });
    match found {
        Ok(found) if found == "ok" => Ok(()),
        Ok(found) => Err(damaged(table, &found)),
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            ) =>
        {
            Err(damaged(table, &error.to_string()))
        }
        Err(error) => Err(backup_error(error)),
    }
}

fn damaged(table: &str, found: &str) -> Refusal {
    tracing::warn!(
        table,
        found,
        "ck-mc: the old store is damaged, so nothing can be imported from it"
    );
    unreadable(StoreUnavailableCause::Unreadable)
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

pub(super) fn snapshot_failed(error: impl std::fmt::Display) -> Refusal {
    unavailable(StoreUnavailableCause::SnapshotFailed, error.to_string())
}

fn unavailable(cause: StoreUnavailableCause, message: impl Into<String>) -> Refusal {
    Refusal::StoreUnavailable {
        message: message.into(),
        detail: Cause { cause },
    }
}

fn unreadable(cause: StoreUnavailableCause) -> Refusal {
    unavailable(cause, "the old context store cannot be read")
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

/// Whether this connection is open on a copy of an old store rather than on
/// `mc.db`. The migrations run on both, and only `mc.db`'s are logged.
pub(crate) fn is_copy(db: &Connection) -> bool {
    db.path()
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(PREFIX))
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
