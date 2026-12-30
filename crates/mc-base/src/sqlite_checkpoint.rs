use std::fmt::Write as _;
use std::path::Path;

use rusqlite::{config::DbConfig, Connection, OpenFlags};

#[derive(Clone, Copy)]
enum StoreFile {
    Context,
    Sessions,
}

#[cfg(any(test, target_os = "macos"))]
fn checkpoint_pragma_statements(os: &str, store: StoreFile) -> &'static [&'static str] {
    match (os, store) {
        ("macos", StoreFile::Context | StoreFile::Sessions) => &["PRAGMA checkpoint_fullfsync=ON;"],
        _ => &[],
    }
}

/// Open a module context store with the checkpoint policy and SQL functions
/// its writers need. This does not initialize or migrate the schema.
pub fn open_context(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let conn = open(path, flags, StoreFile::Context)?;
    crate::cjk::register(&conn)?;
    Ok(conn)
}

pub fn open_sessions(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    open(path, flags, StoreFile::Sessions)
}

/// A restore can acknowledge a commit before the next checkpoint. Request
/// a drive-cache flush for the commit itself, then restore the serving policy.
pub fn durable_commits<T, E: From<rusqlite::Error>>(
    conn: &mut Connection,
    work: impl FnOnce(&mut Connection) -> Result<T, E>,
) -> Result<T, E> {
    let synchronous: i32 = conn.pragma_query_one(None, "synchronous")?;
    let fullfsync: i32 = conn.pragma_query_one(None, "fullfsync")?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")?;
    let result = work(conn);
    let reset_sync = conn.pragma_update(None, "synchronous", synchronous);
    let reset_flush = conn.pragma_update(None, "fullfsync", fullfsync);
    let value = result?;
    reset_sync?;
    reset_flush?;
    Ok(value)
}

/// A session upgrade can commit before restore takes over the connection.
/// If the backup had no waiting wrap-ups there may be no later write to
/// sync that WAL, so use the connection's durable checkpoint on macOS.
#[cfg(target_os = "macos")]
pub fn flush_restored_session_upgrade(conn: &Connection) -> rusqlite::Result<()> {
    let busy: i32 = conn.query_row("PRAGMA main.wal_checkpoint(FULL)", [], |row| row.get(0))?;
    if busy != 0 {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("the restored session upgrade could not be flushed".into()),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn restore_commits_request_full_sync_and_restore_the_serving_policy() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA fullfsync=OFF;")
        .unwrap();
    let levels = |conn: &Connection| -> rusqlite::Result<(i32, i32)> {
        Ok((
            conn.pragma_query_one(None, "synchronous")?,
            conn.pragma_query_one(None, "fullfsync")?,
        ))
    };
    let before = levels(&conn).unwrap();
    durable_commits(&mut conn, |conn| {
        assert_eq!(levels(conn)?, (2, 1));
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
    assert_eq!(levels(&conn).unwrap(), before);
}

/// Call before the first statement on `conn`. When the last connection closes,
/// SQLite writes the log into the database and deletes it. A log that lies
/// there before the start is what a power cut or a kill left. If the start
/// then finds the database damaged, both files have to stay as they are:
/// somebody may still get data out of them. Without such a log the usual
/// cleaning up is right, because it removes only the start's own files.
pub fn keep_found_log(conn: &Connection) -> rusqlite::Result<()> {
    // SQLite puts the log beside the file that a link points to, and its own
    // name of the database has the links resolved.
    let found = conn.path().is_some_and(|path| {
        std::fs::metadata(format!("{path}-wal")).is_ok_and(|log| log.len() > 0)
    });
    if found {
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    }
    Ok(())
}

/// Clean up at the last close again: the database can be used.
pub fn merge_log_at_close(conn: &Connection) -> rusqlite::Result<()> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok(())
}

/// Open a closed database without creating SQLite sidecars. The caller must
/// account for writers: immutable mode does not take SQLite's read locks.
pub fn immutable(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        immutable_uri(&in_real_folder(path))?,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
}

/// Open a database that may have a log beside it for reading. A link in the
/// file's place is refused.
pub fn read_only(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        in_real_folder(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
}

/// `path` with the links in its folder resolved. SQLite's NOFOLLOW refuses a
/// link anywhere in a name, so without this it would refuse a data folder that
/// was moved to another disk, and everything under macOS's /var. The file's own
/// name stays, so a link in its place is still refused.
fn in_real_folder(path: &Path) -> std::borrow::Cow<'_, Path> {
    // On Windows SQLite doesn't look for links, and a resolved name has a
    // prefix that not every reader takes.
    if cfg!(windows) {
        return path.into();
    }
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    match (folder.canonicalize(), path.file_name()) {
        (Ok(folder), Some(name)) => folder.join(name).into(),
        // SQLite's own error says what is wrong with this name.
        _ => path.into(),
    }
}

/// The name [`immutable`] opens `path` under, for a statement that attaches
/// the database to an open connection.
pub fn immutable_uri(path: &Path) -> rusqlite::Result<String> {
    read_uri(path, "immutable=1")
}

pub fn wal_reader_uri(path: &Path) -> rusqlite::Result<String> {
    read_uri(path, "mode=ro")
}

fn read_uri(path: &Path, query: &str) -> rusqlite::Result<String> {
    let mut uri = String::from("file:");
    #[cfg(unix)]
    let path_bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(windows)]
    let path_bytes = path
        .to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(path.to_path_buf()))?
        .as_bytes();
    for byte in path_bytes {
        if byte.is_ascii_alphanumeric() || b"/._-~".contains(byte) {
            uri.push(char::from(*byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing a String cannot fail");
        }
    }
    uri.push('?');
    uri.push_str(query);
    Ok(uri)
}

/// Open an on-disk database with the platform's checkpoint policy before SQLite
/// can checkpoint a write or close the last writable connection.
fn open(path: &Path, flags: OpenFlags, _store: StoreFile) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(path, flags)?;
    #[cfg(target_os = "macos")]
    if flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE) {
        // On macOS, fsync does not ask the drive to flush its cache. Request
        // that flush for WAL checkpoints so the database stays consistent after
        // a power loss when the drive honors it. SQLite also uses this setting
        // when it writes a new WAL header. Recent writes can still be lost:
        // NORMAL skips ordinary commit syncs, and this pragma does not request
        // a drive-cache flush for ordinary FULL commits.
        for statement in checkpoint_pragma_statements(std::env::consts::OS, _store) {
            connection.execute_batch(statement)?;
        }
    }
    Ok(connection)
}

#[cfg(any(test, feature = "test-support"))]
pub fn assert_readback(connection: &Connection, kind: &str) {
    #[cfg(target_os = "macos")]
    let expected = 1;
    #[cfg(not(target_os = "macos"))]
    let expected = 0;
    let actual: i32 = connection
        .pragma_query_one(None, "checkpoint_fullfsync")
        .unwrap();
    assert_eq!(actual, expected, "{kind}: checkpoint_fullfsync");
    let commit_fullfsync: i32 = connection.pragma_query_one(None, "fullfsync").unwrap();
    assert_eq!(commit_fullfsync, 0, "{kind}: fullfsync stays off");
}

#[cfg(test)]
#[test]
fn checkpoint_policy_adds_exactly_one_statement_on_macos_and_none_elsewhere() {
    for store in [StoreFile::Context, StoreFile::Sessions] {
        assert_eq!(
            checkpoint_pragma_statements("macos", store),
            ["PRAGMA checkpoint_fullfsync=ON;"]
        );
        for os in ["linux", "windows", "freebsd", "ios"] {
            assert!(checkpoint_pragma_statements(os, store).is_empty(), "{os}");
        }
    }
}
