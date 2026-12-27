//! Select the module store while the serving lock is held, before SQLite
//! opens either store for normal use.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::context_db::{live_schema_version, ContextDb, CONTEXT_BUSY_TIMEOUT};
use crate::context_migrations::FIRST_MODULE_VERSION;
use crate::storage_paths::{store_file_exists, PREVIOUS_CONTEXT_DB};

/// Open or create the resolved module store. The caller holds its serving lock.
pub fn open(path: &Path) -> Result<ContextDb, String> {
    open_reporting(path, &|_| ())
}

pub(crate) fn open_reporting(path: &Path, progress: &dyn Fn(u32)) -> Result<ContextDb, String> {
    crate::import::snapshot::remove_leftovers(path)
        .map_err(|error| format!("ck-mc: cannot remove leftover import snapshots: {error}"))?;
    open_with_boundary_reporting(path, |_| Ok(()), progress)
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
    open_with_boundary_reporting(path, boundary, &|_| ())
}

fn open_with_boundary_reporting(
    path: &Path,
    boundary: impl Fn(Boundary) -> io::Result<()>,
    progress: &dyn Fn(u32),
) -> Result<ContextDb, String> {
    let previous = path.with_file_name(PREVIOUS_CONTEXT_DB);
    if store_file_exists(path)? {
        if crate::storage_paths::same_store_file(&previous, path).map_err(|error| {
            format!("ck-mc: cannot verify the context.db and mc.db split: {error}")
        })? {
            return Err(
                "ck-mc: context.db and mc.db resolve to the same file; select separate stores"
                    .into(),
            );
        }
        return ContextDb::open_reporting(path, progress);
    }

    if store_file_exists(&previous)? {
        let version = read_version(&previous)
            .map_err(|error| format!("ck-mc: cannot read {}: {error}", previous.display()))?;
        if version >= i64::from(FIRST_MODULE_VERSION) {
            adopt(&previous, path, boundary).map_err(|error| {
                format!(
                    "ck-mc: cannot adopt {} as {}: {error}",
                    previous.display(),
                    path.display()
                )
            })?;
            tracing::info!(from = %previous.display(), path = %path.display(), "ck-mc: adopted the previous module store as mc.db");
            return ContextDb::open_reporting(path, progress);
        }
    }

    tracing::info!(path = %path.display(), "ck-mc: creating mc.db");
    ContextDb::create(path)
}

pub(crate) fn read_version(path: &Path) -> io::Result<i64> {
    #[cfg(unix)]
    let path = &{
        // SQLite's NOFOLLOW rejects directory aliases too, including macOS's
        // /var. Resolve only the directory so NOFOLLOW still checks the file.
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("store path has no file name"))?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        parent.canonicalize()?.join(name)
    };
    let wal = sidecar(path, "-wal");
    // A plain read-only connection can create an otherwise absent WAL. Read
    // the main file alone when there is no WAL, but let SQLite read under WAL
    // locking if a writer has opened one in the meantime.
    if !wal.try_exists()? {
        let version =
            crate::sqlite_checkpoint::immutable(path).and_then(|conn| live_schema_version(&conn));
        if !wal.try_exists()? {
            return version.map_err(io::Error::other);
        }
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(io::Error::other)?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(io::Error::other)?;
    live_schema_version(&conn).map_err(io::Error::other)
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

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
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
        assert!(error.contains("resolve to the same file"), "{error}");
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
    fn a_closed_store_with_a_symlinked_filename_is_still_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.db");
        drop(ContextDb::create_for_tests(&target).unwrap());
        let old = dir.path().join(PREVIOUS_CONTEXT_DB);
        std::os::unix::fs::symlink(&target, &old).unwrap();
        let new = dir.path().join(crate::storage_paths::CONTEXT_DB);

        assert!(read_version(&old).is_err());
        assert!(open(&new).is_err());
        assert!(!new.exists());
        assert!(!sidecar(&target, "-wal").exists());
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
