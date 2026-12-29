//! Read legacy SQLite stores without migrating them or writing their WALs.

use std::fmt;
use std::fs::{File, Metadata};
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

/// Whether a read of a store without a `-wal` ends with a check of all its
/// pages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pages {
    Checked,
    Unchecked,
}

/// A page of chat names and counts is a preview, not permission to import.
/// Keep the schema and concurrent-writer checks, but don't walk every page of
/// the old database for each page of the listing. The import checks its own
/// copy ([`super::snapshot::take`]), so a listed chat may still be refused.
pub(super) fn read_listing<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    mut read: impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    read_with(
        old_store_path,
        module_store,
        2,
        Pages::Unchecked,
        |conn, _| read(conn),
    )
}

/// A move's admission probe must not wait behind an ordinary import's writer.
pub(crate) fn probe_move(
    old_store_path: &Path,
    module_store: &ContextDb,
) -> Result<OldStoreRead<()>, Busy> {
    read_with_wal(
        old_store_path,
        move_module_path(module_store),
        2,
        Pages::Unchecked,
        &mut false,
        |_, _| (),
    )
}

fn move_module_path(store: &ContextDb) -> rusqlite::Result<PathBuf> {
    let reader =
        crate::sqlite_checkpoint::open_context(&store.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    module_path(&reader)
}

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
    read_with(
        old_store_path,
        module_store,
        2,
        Pages::Checked,
        |conn, _| read(conn),
    )
}

/// Read for a copy. A snapshot must not be copied twice just because a writer
/// raced the immutable open: discard its result and return `Busy` in that
/// case. The caller checks the copy for damage, whatever state the store was
/// in. `had_wal` is set when it had a `-wal`.
pub(super) fn read_once<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    had_wal: &mut bool,
    move_sources: bool,
    read: impl FnOnce(&Connection, &Path) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let mut read = Some(read);
    read_with_wal(
        old_store_path,
        if move_sources {
            move_module_path(module_store)
        } else {
            module_store.with_connection(|conn| module_path(conn))
        },
        1,
        Pages::Unchecked,
        had_wal,
        |conn, path| read.take().expect("only one read attempt")(conn, path),
    )
}

fn read_with<T>(
    old_store_path: &Path,
    module_store: &ContextDb,
    attempts: usize,
    pages: Pages,
    read: impl FnMut(&Connection, &Path) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    read_with_wal(
        old_store_path,
        module_store.with_connection(|conn| module_path(conn)),
        attempts,
        pages,
        &mut false,
        read,
    )
}

fn read_with_wal<T>(
    old_store_path: &Path,
    module_path: rusqlite::Result<PathBuf>,
    attempts: usize,
    pages: Pages,
    had_wal: &mut bool,
    mut read: impl FnMut(&Connection, &Path) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let module_path = match module_path {
        Ok(path) if !path.as_os_str().is_empty() => path,
        Ok(_) => return Ok(split_missing()),
        Err(error) => return probe_error(error),
    };
    match same_store_file(old_store_path, &module_path) {
        Ok(true) => return Ok(split_missing()),
        Ok(false) => (),
        Err(_) => return Ok(unreadable(None)),
    }

    match read_database_with_wal(
        old_store_path,
        attempts,
        had_wal,
        |conn| read_plugin(conn, &mut |conn| read(conn, &module_path)),
        |result| pages == Pages::Checked && matches!(result, OldStoreRead::Plugin { .. }),
    ) {
        Ok(result) => Ok(result),
        Err(ReadError::Missing) => Ok(OldStoreRead::None),
        Err(ReadError::Sqlite(error)) => probe_error(error),
        Err(ReadError::Unstable) => Err(Busy),
        Err(_) => Ok(unreadable(None)),
    }
}

#[derive(Debug)]
pub(super) enum ReadError {
    File(io::Error),
    Sqlite(rusqlite::Error),
    Missing,
    NotAFile,
    Unstable,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(error) => fmt::Display::fmt(error, f),
            Self::Sqlite(error) => fmt::Display::fmt(error, f),
            Self::Missing => f.write_str("the database file does not exist"),
            Self::NotAFile => f.write_str("the database path is not a file"),
            Self::Unstable => f.write_str("the database could not be read as a stable snapshot"),
        }
    }
}

/// Read a legacy SQLite file without creating sidecars for a clean WAL-mode
/// database. The callback returns owned data and must be safe to repeat.
pub(super) fn read_database<T>(
    database: &Path,
    attempts: usize,
    read: impl FnMut(&Connection) -> rusqlite::Result<T>,
    check_integrity: impl Fn(&T) -> bool,
) -> Result<T, ReadError> {
    read_database_with_wal(database, attempts, &mut false, read, check_integrity)
}

#[cfg(test)]
pub(crate) fn read_rehearsal<T>(
    database: &Path,
    read: impl FnMut(&Connection) -> rusqlite::Result<T>,
) -> io::Result<T> {
    read_database(database, 2, read, |_| false).map_err(|error| io::Error::other(error.to_string()))
}

fn read_database_with_wal<T>(
    database: &Path,
    attempts: usize,
    had_wal: &mut bool,
    mut read: impl FnMut(&Connection) -> rusqlite::Result<T>,
    check_integrity: impl Fn(&T) -> bool,
) -> Result<T, ReadError> {
    // SQLite uses the target of a file symlink for its sidecars, so check the
    // WAL beside that target rather than beside the caller's alias.
    let path = match database.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(ReadError::Missing),
        other => other.map_err(ReadError::File)?,
    };
    if !path.is_file() {
        return Err(ReadError::NotAFile);
    }

    let wal = wal_path(&path);
    for _ in 0..attempts {
        if wal_exists(&wal).map_err(ReadError::File)? {
            *had_wal = true;
            return read_locked(&path, read).map_err(ReadError::Sqlite);
        }
        let guard = NO_WAL_READ
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if wal_exists(&wal).map_err(ReadError::File)? {
            drop(guard);
            *had_wal = true;
            return read_locked(&path, read).map_err(ReadError::Sqlite);
        }
        let Some(before) = wal_main_fingerprint(&path).map_err(ReadError::File)? else {
            return read_locked(&path, read).map_err(ReadError::Sqlite);
        };

        let result = read_immutable(&path, &mut read, &check_integrity);
        match &result {
            Err(ReadError::Unstable) => continue,
            Err(ReadError::Sqlite(error))
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) =>
            {
                continue;
            }
            _ => {}
        }
        if wal_exists(&wal).is_ok_and(|exists| !exists)
            && wal_main_fingerprint(&path).is_ok_and(|after| after == Some(before))
            && wal_exists(&wal).is_ok_and(|exists| !exists)
        {
            return result;
        }
    }
    Err(ReadError::Unstable)
}

fn read_locked<T>(
    path: &Path,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)?;
    conn.execute_batch("BEGIN DEFERRED")?;
    read(&conn)
}

fn read_immutable<T>(
    path: &Path,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    check_integrity: impl FnOnce(&T) -> bool,
) -> Result<T, ReadError> {
    let conn = crate::sqlite_checkpoint::immutable(path).map_err(ReadError::Sqlite)?;
    let result = read(&conn).map_err(ReadError::Sqlite)?;
    if check_integrity(&result) {
        let integrity = conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0));
        if !integrity.is_ok_and(|integrity| integrity == "ok") {
            return Err(ReadError::Unstable);
        }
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
) -> rusqlite::Result<OldStoreRead<T>> {
    let schema = live_schema_version(conn)?;
    if (OLDEST_PLUGIN_SCHEMA..=i64::from(PLUGIN_SCHEMA_VERSION)).contains(&schema) {
        Ok(OldStoreRead::Plugin {
            schema,
            value: read(conn),
        })
    } else {
        Ok(unreadable(Some(schema)))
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

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    wal.into()
}

fn wal_metadata(wal: &Path) -> io::Result<Option<Metadata>> {
    match wal.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn wal_exists(wal: &Path) -> io::Result<bool> {
    wal_metadata(wal).map(|metadata| metadata.is_some())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct MainFingerprint {
    size: u64,
    /// `None` when the header was not read: the file is too short for one, or
    /// reading it could release SQLite's locks ([`Self::beside_readers`]).
    change_counter: Option<[u8; 4]>,
    modified: SystemTime,
    identity: (u64, u64),
}

impl MainFingerprint {
    fn of_open_file(file: &File, change_counter: Option<[u8; 4]>) -> io::Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let identity = unix_identity(&metadata);
        #[cfg(windows)]
        let identity = {
            let (volume, index) = crate::windows_file::information(file)?.identity;
            (u64::from(volume), index)
        };
        Ok(Self {
            size: metadata.len(),
            change_counter,
            modified: metadata.modified()?,
            identity,
        })
    }

    /// The fingerprint without the header. Another thread may be reading the
    /// file under SQLite's locks, and on POSIX closing any descriptor of it
    /// releases them, so there the file is not even opened.
    fn beside_readers(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let metadata = path.metadata()?;
            Ok(Self {
                size: metadata.len(),
                change_counter: None,
                modified: metadata.modified()?,
                identity: unix_identity(&metadata),
            })
        }
        #[cfg(windows)]
        Self::of_open_file(&File::open(path)?, None)
    }
}

#[cfg(unix)]
fn unix_identity(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

/// What tells whether anything was written to an old store since a copy of it
/// was made: a write changes the main file or its `-wal`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct OldStoreState {
    main: MainFingerprint,
    /// Size and modification time of the `-wal`; `None` when there is none.
    wal: Option<(u64, SystemTime)>,
}

/// The store's state now; `None` when there is no store. Take it before the
/// copy it is kept with, so a write during the copy counts as a change.
pub(crate) fn store_state(database: &Path) -> io::Result<Option<OldStoreState>> {
    let path = match database.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let wal = wal_path(&path);
    let _guard = NO_WAL_READ
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let main = if wal_exists(&wal)? {
        MainFingerprint::beside_readers(&path)?
    } else {
        main_fingerprint(&path)?.0
    };
    let wal = wal_metadata(&wal)?
        .map(|metadata| Ok::<_, io::Error>((metadata.len(), metadata.modified()?)))
        .transpose()?;
    Ok(Some(OldStoreState { main, wal }))
}

impl OldStoreState {
    pub(crate) fn bytes(&self) -> u64 {
        self.main
            .size
            .saturating_add(self.wal.map_or(0, |(size, _)| size))
    }
}

/// The fingerprint of a database in WAL mode; `None` for any other file.
fn wal_main_fingerprint(path: &Path) -> io::Result<Option<MainFingerprint>> {
    main_fingerprint(path).map(|(main, wal_mode)| wal_mode.then_some(main))
}

/// The file's fingerprint, and whether it is a database in WAL mode. The
/// caller holds [`NO_WAL_READ`].
fn main_fingerprint(path: &Path) -> io::Result<(MainFingerprint, bool)> {
    let mut file = File::open(path)?;
    let mut header = [0; 28];
    let complete = match file.read_exact(&mut header) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error),
    };
    // The SQLite header stores its write/read versions at 18/19 (2 for WAL)
    // and its file change counter at 24–27. Some checkpoints change the main
    // file without advancing the counter, so compare metadata as well.
    let wal_mode = complete && &header[..16] == b"SQLite format 3\0" && header[18..20] == [2, 2];
    let change_counter = complete.then(|| header[24..28].try_into().unwrap());
    let main = MainFingerprint::of_open_file(&file, change_counter)?;
    Ok((main, wal_mode))
}
