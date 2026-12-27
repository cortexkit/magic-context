//! Names and cleanup of the private copies made for import.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

const PREFIX: &str = "mc-import-snapshot-";
pub(crate) const SUFFIX: &str = ".db";
pub(crate) const RANDOM_LEN: usize = 16;
const SIDECARS: [&str; 4] = ["", "-journal", "-wal", "-shm"];

pub(crate) fn location(module_path: &Path) -> io::Result<(PathBuf, String)> {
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
