//! Read the plugin store without migrating it or writing its WAL.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use rusqlite::{Connection, ErrorCode, OpenFlags};

use super::wire::{OldStore, StoreState, StoreUnavailableCause};
use crate::context_db::{
    live_schema_version, ContextDb, CONTEXT_BUSY_TIMEOUT, PLUGIN_SCHEMA_VERSION,
};
use crate::storage_paths::same_store_file;

use crate::context_migrations::OLDEST_PLUGIN_SCHEMA;

// Closing a file descriptor on POSIX releases every lock the process holds on
// that inode. Do not probe a header while another no-WAL reader uses SQLite.
static NO_WAL_READ: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum OldStoreRead<T> {
    None,
    Plugin {
        schema: i64,
        value: T,
    },
    Unreadable {
        schema: Option<i64>,
        cause: StoreUnavailableCause,
    },
}

impl<T> OldStoreRead<T> {
    pub fn status(&self) -> OldStore {
        let (state, schema) = match *self {
            Self::None => (StoreState::None, None),
            Self::Plugin { schema, .. } => (StoreState::Plugin, Some(schema)),
            Self::Unreadable { schema, .. } => (StoreState::Unreadable, schema),
        };
        OldStore { state, schema }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Busy;

/// Read from the supplied old-store path, normally selected by
/// [`crate::storage_paths::old_context_db_path`]. The module's file name is
/// taken from its open handle; a missing split never opens the old store.
///
/// The callback must return owned data and be safe to repeat. A normal open
/// keeps a SQLite read transaction for the schema probe and callback. A clean
/// WAL-mode store with no `-wal` is read in immutable mode: SQLite would
/// otherwise create an empty `-wal` even with a read-only connection. Immutable
/// mode does not take SQLite's locks, so the connection never escapes. Before
/// returning its result, check the snapshot's integrity and check for a WAL
/// or a change to the main file. These metadata checks are best effort; they
/// are not a substitute for SQLite locking. A second failed check returns
/// `Busy`.
pub fn read<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    mut read: impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    read_with(old_store_path, module_store, 2, |conn, _| read(conn))
}

/// A snapshot must not be copied twice just because a writer raced the
/// immutable open. Discard its result and return `Busy` in that case.
pub(super) fn read_once<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    read: impl FnOnce(&Connection, &Path) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let mut read = Some(read);
    read_with(old_store_path, module_store, 1, |conn, path| {
        read.take().expect("only one read attempt")(conn, path)
    })
}

fn read_with<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    attempts: usize,
    mut read: impl FnMut(&Connection, &Path) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let module_path = match module_store.with_connection(|conn| module_path(conn)) {
        Ok(path) if !path.as_os_str().is_empty() => path,
        Ok(_) => return Ok(split_missing()),
        Err(error) => return probe_error(error),
    };
    match same_store_file(old_store_path, &module_path) {
        Ok(true) => return Ok(split_missing()),
        Ok(false) => (),
        Err(_) => return Ok(unreadable(None)),
    }

    // SQLite uses the target of a file symlink for its sidecars, so check the
    // WAL beside that target rather than beside the caller's alias.
    let path = match old_store_path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(OldStoreRead::None),
        Err(_) => return Ok(unreadable(None)),
    };
    if !path.is_file() {
        return Ok(unreadable(None));
    }

    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    let mut read = |conn: &Connection| read(conn, &module_path);
    for _ in 0..attempts {
        match wal_exists(&wal) {
            Ok(true) => return read_locked(&path, &mut read),
            Ok(false) => (),
            Err(_) => return Ok(unreadable(None)),
        }
        let guard = NO_WAL_READ
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match wal_exists(&wal) {
            Ok(true) => {
                drop(guard);
                return read_locked(&path, &mut read);
            }
            Ok(false) => (),
            Err(_) => return Ok(unreadable(None)),
        }
        let before = match wal_main_fingerprint(&path) {
            Ok(Some(fingerprint)) => fingerprint,
            Ok(None) => return read_locked(&path, &mut read),
            Err(_) => return Ok(unreadable(None)),
        };

        let result = read_immutable(&path, &mut read);
        if result.is_ok()
            && wal_exists(&wal).is_ok_and(|exists| !exists)
            && wal_main_fingerprint(&path).is_ok_and(|after| after == Some(before))
            && wal_exists(&wal).is_ok_and(|exists| !exists)
        {
            return result;
        }
    }
    Err(Busy)
}

fn read_locked<T>(
    path: &Path,
    read: &mut impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| {
        conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)?;
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(conn)
    });
    match conn {
        Ok(conn) => read_plugin(&conn, read),
        Err(error) => probe_error(error),
    }
}

fn read_immutable<T>(
    path: &Path,
    read: &mut impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let conn = match crate::sqlite_checkpoint::immutable(path) {
        Ok(conn) => conn,
        Err(error) => return probe_error(error),
    };
    let result = read_plugin(&conn, read)?;
    if matches!(result, OldStoreRead::Plugin { .. })
        && !conn
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .is_ok_and(|integrity| integrity == "ok")
    {
        return Err(Busy);
    }
    Ok(result)
}

fn module_path(conn: &Connection) -> rusqlite::Result<PathBuf> {
    // The table-valued form loads the schema and can create an empty WAL if
    // the module handle actually points to the plugin's file.
    let mut statement = conn.prepare("PRAGMA database_list")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? != "main" {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let value = row.get_ref(2)?;
            return match value {
                rusqlite::types::ValueRef::Text(bytes) => {
                    Ok(std::ffi::OsStr::from_bytes(bytes).into())
                }
                _ => Err(rusqlite::Error::InvalidColumnType(
                    2,
                    "file".into(),
                    value.data_type(),
                )),
            };
        }
        #[cfg(not(unix))]
        return row.get::<_, String>(2).map(PathBuf::from);
    }
    Err(rusqlite::Error::QueryReturnedNoRows)
}

fn read_plugin<T>(
    conn: &Connection,
    read: &mut impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    match live_schema_version(conn) {
        Ok(schema)
            if (OLDEST_PLUGIN_SCHEMA..=i64::from(PLUGIN_SCHEMA_VERSION)).contains(&schema) =>
        {
            Ok(OldStoreRead::Plugin {
                schema,
                value: read(conn),
            })
        }
        Ok(schema) => Ok(unreadable(Some(schema))),
        Err(error) => probe_error(error),
    }
}

fn probe_error<T>(error: rusqlite::Error) -> Result<OldStoreRead<T>, Busy> {
    if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
        Err(Busy)
    } else {
        Ok(unreadable(None))
    }
}

fn unreadable<T>(schema: Option<i64>) -> OldStoreRead<T> {
    OldStoreRead::Unreadable {
        schema,
        cause: StoreUnavailableCause::Unreadable,
    }
}

fn split_missing<T>() -> OldStoreRead<T> {
    OldStoreRead::Unreadable {
        schema: None,
        cause: StoreUnavailableCause::SplitMissing,
    }
}

fn wal_exists(wal: &Path) -> io::Result<bool> {
    match wal.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(PartialEq, Eq)]
struct MainFingerprint {
    size: u64,
    change_counter: [u8; 4],
    modified: SystemTime,
    identity: (u64, u64),
}

fn wal_main_fingerprint(path: &Path) -> io::Result<Option<MainFingerprint>> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let mut header = [0; 28];
    match file.read_exact(&mut header) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    // The SQLite header stores its write/read versions at 18/19 (2 for WAL)
    // and its file change counter at 24–27. Some checkpoints change the main
    // file without advancing the counter, so compare metadata as well.
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [2, 2] {
        return Ok(None);
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let identity = {
        let (volume, index) = crate::windows_file::information(&file)?.identity;
        (u64::from(volume), index)
    };
    Ok(Some(MainFingerprint {
        size: metadata.len(),
        change_counter: header[24..28].try_into().unwrap(),
        modified: metadata.modified()?,
        identity,
    }))
}
