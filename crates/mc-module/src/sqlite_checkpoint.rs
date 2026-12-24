use std::fmt::Write as _;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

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

pub(crate) fn open_sessions(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    open(path, flags, StoreFile::Sessions)
}

/// Open a closed database without creating SQLite sidecars. The caller must
/// account for writers: immutable mode does not take SQLite's read locks.
pub(crate) fn immutable(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        immutable_uri(path)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
}

/// The name [`immutable`] opens `path` under, for a statement that attaches
/// the database to an open connection.
pub(crate) fn immutable_uri(path: &Path) -> rusqlite::Result<String> {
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
    uri.push_str("?immutable=1");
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

#[cfg(test)]
pub(crate) fn assert_readback(connection: &Connection, kind: &str) {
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
#[path = "sqlite_checkpoint_tests.rs"]
pub(crate) mod tests;
