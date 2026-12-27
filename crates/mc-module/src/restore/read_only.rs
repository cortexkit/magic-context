use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub(super) fn read<T>(
    path: &Path,
    query: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<Option<T>, Box<dyn std::error::Error + Send + Sync>> {
    if !file_exists(path)? {
        return Ok(None);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Resolve directory aliases such as macOS's /var without following a
    // link in the database itself.
    let path = parent.canonicalize()?.join(path.file_name().unwrap());
    let in_use = file_exists(&sidecar(&path, "-wal"))? || file_exists(&sidecar(&path, "-journal"))?;
    let conn = if in_use {
        // A live or interrupted store can hold committed pages in the WAL.
        // Read under SQLite's shared locks, without holding up a busy writer.
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(Duration::from_millis(50))?;
        conn
    } else {
        // A cleanly stopped store needs neither a lock nor any sidecar files.
        crate::sqlite_checkpoint::immutable(&path)?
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
