//! Select the module store while the serving lock is held, before SQLite
//! opens either store for normal use.

use std::fs;
use std::io;
use std::path::Path;

use rusqlite::OpenFlags;

use crate::context_db::{
    live_schema_version, read_version, sidecar, ContextDb, CONTEXT_BUSY_TIMEOUT,
};
use crate::context_migrations::FIRST_MODULE_VERSION;
use crate::startup_error::{Damage, Sign, StartupError, StoreFile};
use crate::storage_paths::{store_file_exists, PREVIOUS_CONTEXT_DB};

/// Open or create the resolved module store. The caller holds its serving lock.
pub fn open(path: &Path) -> Result<ContextDb, StartupError> {
    open_reporting(path, &|_| ())
}

pub fn open_reporting(path: &Path, progress: &dyn Fn(u32)) -> Result<ContextDb, StartupError> {
    remove_import_leftovers(path)?;
    open_with_boundary_reporting(path, |_| Ok(()), progress)
}

/// Remove the copies that an import killed halfway left beside `path`. Opening
/// a store needs room for its log. Such a copy is as big as the old store and
/// can be what fills the disk, so it goes before any store is opened. Otherwise
/// no start would get far enough to remove it.
pub fn remove_import_leftovers(path: &Path) -> Result<(), String> {
    crate::snapshot_paths::remove_leftovers(path)
        .map_err(|error| format!("ck-mc: cannot remove leftover import snapshots: {error}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Checkpointed,
    Renamed,
}

#[cfg(test)]
fn open_with_boundary(
    path: &Path,
    boundary: impl Fn(Boundary) -> io::Result<()>,
) -> Result<ContextDb, String> {
    open_with_boundary_reporting(path, boundary, &|_| ()).map_err(|error| error.to_string())
}

fn open_with_boundary_reporting(
    path: &Path,
    boundary: impl Fn(Boundary) -> io::Result<()>,
    progress: &dyn Fn(u32),
) -> Result<ContextDb, StartupError> {
    let previous = path.with_file_name(PREVIOUS_CONTEXT_DB);
    remove_empty_store(path).map_err(|error| {
        format!(
            "ck-mc: cannot replace the empty {}: {error}",
            path.display()
        )
    })?;
    if store_file_exists(path)? {
        if crate::storage_paths::same_store_file(&previous, path).map_err(|error| {
            format!("ck-mc: cannot verify the context.db and mc.db split: {error}")
        })? {
            return Err(
                "ck-mc: context.db and mc.db resolve to the same file; select separate stores"
                    .into(),
            );
        }
        return ContextDb::open_reporting_typed(path, progress);
    }
    if is_gone_beside_its_log(path)
        .map_err(|error| format!("ck-mc: cannot check {}: {error}", path.display()))?
    {
        return Err(Damage {
            store: StoreFile::Context,
            sign: Sign::Gone,
        }
        .into());
    }

    if store_file_exists(&previous)? {
        let version = match read_version(&previous) {
            Ok(version) => version,
            // Another program is writing. The next start can read it.
            Err(error) if is_busy(&error) => {
                return Err(format!("ck-mc: cannot read {}: {error}", previous.display()).into())
            }
            // A damaged plugin database must not keep somebody from using
            // CortexKit. The file stays as it is, and the import reads it
            // again on each request.
            Err(error) => {
                tracing::warn!(path = %previous.display(), %error, "ck-mc: the old Magic Context database cannot be read; starting without it");
                0
            }
        };
        if version >= i64::from(FIRST_MODULE_VERSION) {
            adopt(&previous, path, boundary).map_err(|error| {
                format!(
                    "ck-mc: cannot adopt {} as {}: {error}",
                    previous.display(),
                    path.display()
                )
            })?;
            tracing::info!(from = %previous.display(), path = %path.display(), "ck-mc: adopted the previous module store as mc.db");
            return ContextDb::open_reporting_typed(path, progress);
        }
    }

    tracing::info!(path = %path.display(), "ck-mc: creating mc.db");
    ContextDb::create_typed(path)
}

/// Whether there is a file at `path` that holds nothing.
pub fn is_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() == 0)
}

/// How long a write-ahead log is before the first change is written to it.
pub const LOG_HEADER: u64 = 32;

/// Whether the store at `path` is gone although its write-ahead log still
/// holds changes: somebody deleted only the one file, or a power cut came
/// while a restore was replacing both. SQLite doesn't know which file a log
/// belongs to. It would write the old pages over a new store created there.
pub fn is_gone_beside_its_log(path: &Path) -> io::Result<bool> {
    let length = |path: &Path| match fs::symlink_metadata(path) {
        Ok(file) => Ok(Some(file.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    Ok(length(path)?.is_none()
        && length(&sidecar(path, "-wal"))?.is_some_and(|log| log > LOG_HEADER))
}

/// A power cut soon after the first start can leave `mc.db` without a byte.
/// SQLite reads that as a database without tables, so no start would get past
/// it. A log beside it can't be read without the file it belongs to, and must
/// not be taken for the log of the store that is created next. A link stays:
/// somebody put it there.
fn remove_empty_store(path: &Path) -> io::Result<()> {
    if !is_empty_file(path) || fs::symlink_metadata(path)?.is_symlink() {
        return Ok(());
    }
    tracing::warn!(path = %path.display(), "ck-mc: mc.db is empty and is created again");
    // The store goes last. While it is there, the next start does this again.
    for suffix in ["-wal", "-shm", "-journal", ""] {
        match fs::remove_file(sidecar(path, suffix)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    Ok(())
}

fn is_busy(error: &io::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rusqlite::Error>())
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|code| matches!(code, DatabaseBusy | DatabaseLocked))
}

/// Whether the plugin's database beside `module_store` is there but isn't one
/// SQLite can read. It looks at the first bytes only: a start that has its own
/// store doesn't open the plugin's, and a health report must stay cheap.
pub fn old_database_is_unreadable(module_store: &Path) -> bool {
    use std::io::Read;
    const MAGIC: &[u8; 16] = b"SQLite format 3\0";
    let mut start = Vec::with_capacity(MAGIC.len());
    match fs::File::open(module_store.with_file_name(PREVIOUS_CONTEXT_DB))
        .and_then(|file| file.take(MAGIC.len() as u64).read_to_end(&mut start))
    {
        // SQLite treats an empty file as an empty database.
        Ok(read) => read > 0 && start != MAGIC,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn adopt(old: &Path, new: &Path, boundary: impl Fn(Boundary) -> io::Result<()>) -> io::Result<()> {
    if !fs::symlink_metadata(old)?.file_type().is_file() {
        return Err(io::Error::other(
            "the previous store must be a regular file",
        ));
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        match fs::symlink_metadata(sidecar(new, suffix)) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the destination store or a sidecar already exists",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    checkpoint(old)?;
    boundary(Boundary::Checkpointed)?;

    // Only the main file is needed after a successful checkpoint. Publishing
    // it in one rename leaves a complete database on either side of the swap.
    #[cfg(not(windows))]
    fs::rename(old, new)?;
    #[cfg(windows)]
    crate::private_permissions::rename_write_through(old, new, false)?;
    boundary(Boundary::Renamed)?;
    for suffix in ["-wal", "-shm"] {
        // SQLite usually removes both sidecars when it closes the last connection.
        match fs::remove_file(sidecar(old, suffix)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    #[cfg(unix)]
    {
        let folder = new.parent().filter(|path| !path.as_os_str().is_empty());
        fs::File::open(folder.unwrap_or(Path::new(".")))?.sync_all()?;
    }
    Ok(())
}

fn checkpoint(path: &Path) -> io::Result<()> {
    let conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(io::Error::other)?;
    // A still-open connection to the old module store would keep using its
    // old WAL name after the rename. Require exclusive access before reading it.
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(io::Error::other)?;
    conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous=FULL;")
        .map_err(io::Error::other)?;
    if live_schema_version(&conn).map_err(io::Error::other)? < i64::from(FIRST_MODULE_VERSION) {
        return Err(io::Error::other(
            "the previous store changed before adoption",
        ));
    }
    let (busy, log, done): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(io::Error::other)?;
    // SQLite returns -1 for both frame counts when the database isn't in WAL mode.
    if busy != 0 || !matches!((log, done), (0, 0) | (-1, -1)) {
        return Err(io::Error::other(
            "the previous store's WAL was not truncated",
        ));
    }
    conn.close().map_err(|(_, error)| io::Error::other(error))?;
    match fs::symlink_metadata(sidecar(path, "-wal")) {
        Ok(wal) if wal.is_file() && wal.len() == 0 => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other(
            "the previous store has a nonempty WAL after checkpoint",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crashed_module_store(old: &Path) {
        let staging = tempfile::tempdir().unwrap();
        let source = staging.path().join("mc.db");
        let db = ContextDb::create_for_tests(&source).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint=0; CREATE TABLE adoption_witness(value TEXT);
                INSERT INTO adoption_witness VALUES ('committed in the WAL');",
            )
            .unwrap();
            let wal = sidecar(&source, "-wal");
            assert!(fs::metadata(&wal).unwrap().len() > 0);
            // No writer changes either file during these copies. A restart
            // must recover from the main file and WAL without the WAL index.
            fs::copy(&source, old).unwrap();
            fs::copy(wal, sidecar(old, "-wal")).unwrap();
        });
    }

    fn assert_witness(db: &ContextDb) {
        db.with_connection(|conn| {
            let row: String = conn
                .query_row("SELECT value FROM adoption_witness", [], |row| row.get(0))
                .unwrap();
            assert_eq!(row, "committed in the WAL");
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(check, "ok");
        });
    }

    fn interrupt_at(at: Boundary) -> impl Fn(Boundary) -> io::Result<()> {
        move |boundary| {
            if boundary == at {
                Err(io::Error::other("interrupted at adoption boundary"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn refuses_a_hard_link_to_context_before_a_writable_open() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);
        drop(ContextDb::create_for_tests(&old).unwrap());
        fs::hard_link(&old, &new).unwrap();
        let before = fs::read(&old).unwrap();

        let error = open(&new).err().expect("an alias is not a split store");
        assert!(
            error.to_string().contains("resolve to the same file"),
            "{error}"
        );
        assert_eq!(fs::read(&old).unwrap(), before);
        assert!(!sidecar(&new, "-wal").exists());
    }

    #[test]
    fn adoption_retries_after_checkpoint_before_rename() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);
        crashed_module_store(&old);
        let result = open_with_boundary(&new, interrupt_at(Boundary::Checkpointed));
        assert!(result
            .err()
            .unwrap()
            .contains("interrupted at adoption boundary"));
        assert!(old.exists());
        assert!(!new.exists());
        assert_witness(&open(&new).unwrap());
        assert!(!old.exists());
        for suffix in ["-wal", "-shm"] {
            assert!(!sidecar(&old, suffix).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn adoption_opens_a_closed_store_through_a_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("store #?");
        fs::create_dir(&real).unwrap();
        let alias = dir.path().join("data");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let old = real.join(PREVIOUS_CONTEXT_DB);
        let db = ContextDb::create_for_tests(&old).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TABLE adoption_witness(value TEXT);
                 INSERT INTO adoption_witness VALUES ('committed in the WAL');",
            )
            .unwrap();
        });
        drop(db);
        assert!(!sidecar(&old, "-wal").exists());

        assert_witness(&open(&alias.join(crate::storage_paths::CONTEXT_DB)).unwrap());
        assert!(!old.exists());
        assert!(real.join(crate::storage_paths::CONTEXT_DB).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_store_with_a_symlinked_filename_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.db");
        drop(ContextDb::create_for_tests(&target).unwrap());
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        std::os::unix::fs::symlink(&target, &old).unwrap();
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);

        assert!(read_version(&old).is_err());
        let before = fs::read(&target).unwrap();
        drop(open(&new).unwrap());
        assert_eq!(fs::read(&target).unwrap(), before);
        assert!(fs::symlink_metadata(&old).unwrap().is_symlink());
        assert!(!sidecar(&target, "-wal").exists());
    }

    #[test]
    fn an_unreadable_old_database_neither_stops_the_start_nor_changes() {
        for content in [&b"not sqlite"[..], b"SQLite format 3\0 cut off", b""] {
            let dir = tempfile::tempdir().unwrap();
            let old = dir.path().join(PREVIOUS_CONTEXT_DB);
            let new = dir.path().join(crate::storage_paths::CONTEXT_DB);
            fs::write(&old, content).unwrap();
            for _ in 0..2 {
                drop(open(&new).unwrap());
            }
            assert_eq!(fs::read(&old).unwrap(), content);
            assert!(!sidecar(&old, "-wal").exists());
            assert_eq!(
                old_database_is_unreadable(&new),
                content == b"not sqlite".as_slice()
            );
        }
    }

    #[test]
    fn the_copy_of_a_killed_import_goes_even_if_the_store_cannot_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(crate::storage_paths::CONTEXT_DB);
        fs::write(&store, b"not sqlite").unwrap();
        let (_, prefix) = crate::snapshot_paths::location(&store).unwrap();
        let copy = dir.path().join(format!("{prefix}0123456789abcdef.db"));
        fs::write(&copy, b"a copy of the old database").unwrap();
        assert!(open(&store).err().unwrap().damage().is_some());
        assert!(!copy.exists());
        assert_eq!(fs::read(&store).unwrap(), b"not sqlite");
    }

    #[test]
    fn an_empty_store_is_created_again_without_the_log_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(crate::storage_paths::CONTEXT_DB);
        fs::write(&store, b"").unwrap();
        fs::write(sidecar(&store, "-wal"), b"a log of the lost file").unwrap();
        drop(open(&store).unwrap());
        assert!(!sidecar(&store, "-wal").exists());
        open(&store).unwrap().with_connection(|conn| {
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(check, "ok");
        });
    }

    /// A new store beside the log of a lost one would take over its pages. So
    /// nothing is created, and the log stays for a repair.
    #[test]
    fn a_lost_store_is_not_created_again_beside_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.db");
        drop(ContextDb::create_for_tests(&live).unwrap());
        let conn = rusqlite::Connection::open(&live).unwrap();
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT INTO schema_migrations_meta (key, value) VALUES ('in the log', 'only');",
        )
        .unwrap();
        let log = fs::read(sidecar(&live, "-wal")).unwrap();
        let store = dir.path().join(crate::storage_paths::CONTEXT_DB);
        fs::write(sidecar(&store, "-wal"), &log).unwrap();

        let damage = open(&store).err().unwrap().damage().unwrap();
        assert_eq!(
            (damage.store, damage.sign),
            (StoreFile::Context, Sign::Gone)
        );
        assert!(!store.exists());
        assert_eq!(fs::read(sidecar(&store, "-wal")).unwrap(), log);

        // A log without a change in it holds nothing anybody could miss.
        fs::write(sidecar(&store, "-wal"), &log[..LOG_HEADER as usize]).unwrap();
        open(&store).unwrap().with_connection(|conn| {
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(check, "ok");
        });
    }

    #[test]
    fn a_busy_old_database_is_read_at_the_next_start() {
        let busy = io::Error::other(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        let damaged = io::Error::other(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            None,
        ));
        assert!(is_busy(&busy));
        assert!(!is_busy(&damaged));
        assert!(!is_busy(&io::Error::from(io::ErrorKind::PermissionDenied)));
    }

    #[test]
    fn only_a_present_file_that_is_no_database_counts_as_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);
        assert!(!old_database_is_unreadable(&new));
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        drop(ContextDb::create_for_tests(&old).unwrap());
        assert!(!old_database_is_unreadable(&new));
        fs::remove_file(&old).unwrap();
        fs::create_dir(&old).unwrap();
        assert!(old_database_is_unreadable(&new));
    }

    #[test]
    fn adoption_reopens_complete_store_after_rename_before_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);
        crashed_module_store(&old);
        let result = open_with_boundary(&new, interrupt_at(Boundary::Renamed));
        assert!(result
            .err()
            .unwrap()
            .contains("interrupted at adoption boundary"));
        assert!(!old.exists());
        assert!(new.exists());
        assert_witness(&open(&new).unwrap());
    }
}
