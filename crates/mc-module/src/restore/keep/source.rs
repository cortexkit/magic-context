use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cortexkit_restore::What;
use rusqlite::{Connection, OpenFlags};

use crate::agent_data::snapshot::quoted;
use crate::{context_db, sqlite_checkpoint, store};

use super::{Progress, Result};

pub(super) enum Kind {
    Context,
    Sessions,
}

impl Kind {
    fn open_for_writing(&self, path: &Path) -> rusqlite::Result<Connection> {
        match self {
            Self::Context => {
                sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            }
            Self::Sessions => {
                sqlite_checkpoint::open_sessions(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            }
        }
    }

    fn version(&self, conn: &Connection) -> rusqlite::Result<i64> {
        match self {
            Self::Context => context_db::live_schema_version(conn),
            Self::Sessions => conn.pragma_query_value(None, "user_version", |row| row.get(0)),
        }
    }

    fn current(&self) -> i64 {
        match self {
            Self::Context => i64::from(context_db::SCHEMA_VERSION),
            Self::Sessions => i64::from(store::SCHEMA_VERSION),
        }
    }

    fn supported(&self, version: i64) -> bool {
        let min = match self {
            Self::Context => i64::from(context_db::PLUGIN_SCHEMA_VERSION),
            Self::Sessions => 0,
        };
        (min..=self.current()).contains(&version)
    }

    fn upgrade(&self, path: &Path, progress: &Progress<'_>) -> Result<()> {
        match self {
            Self::Context => drop(context_db::ContextDb::open_reporting(path, &|v| {
                progress.worked(v.into(), None, What::RECORDS);
            })?),
            Self::Sessions => drop(store::Store::open_for_restore(path)?),
        }
        Ok(())
    }
}

pub(super) struct Old {
    conn: Connection,
    path: PathBuf,
    _private: Option<tempfile::TempDir>,
}

impl Old {
    pub(super) fn uri(&self) -> rusqlite::Result<String> {
        sqlite_checkpoint::immutable_uri(&self.path)
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.conn
    }
}

fn regular(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("not a regular database file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unreadable(path: &Path, error: impl std::fmt::Display) -> Option<Old> {
    tracing::warn!(store = %path.display(), %error, "ck-mc: the previous store cannot be read; nothing will be copied from it");
    None
}

pub(super) fn old(
    path: PathBuf,
    kind: Kind,
    scratch: &Path,
    progress: &Progress<'_>,
) -> Result<Option<Old>> {
    match regular(&path) {
        Ok(true) => (),
        Ok(false) => return Ok(None),
        Err(error) => return Ok(unreadable(&path, error)),
    }
    let path = path
        .parent()
        .expect("store name is in undo")
        .canonicalize()?
        .join(path.file_name().expect("store has a name"));
    let mut sidecars = Vec::new();
    for suffix in ["-wal", "-journal"] {
        let sidecar = super::super::read_only::sidecar(&path, suffix);
        match regular(&sidecar) {
            Ok(true) => sidecars.push((suffix, sidecar)),
            Ok(false) => (),
            Err(error) => return Ok(unreadable(&path, error)),
        }
    }
    if sidecars.is_empty() {
        match sqlite_checkpoint::immutable(&path).and_then(|conn| Ok((kind.version(&conn)?, conn)))
        {
            Ok((version, conn)) if version == kind.current() => {
                if let Err(error) = check_readable(&conn, false, progress) {
                    return Ok(unreadable(&path, error));
                }
                return Ok(Some(Old {
                    conn,
                    path,
                    _private: None,
                }));
            }
            Ok((version, _)) if kind.supported(version) => (),
            Ok((version, _)) => {
                return Ok(unreadable(
                    &path,
                    format!("unsupported store version {version}"),
                ))
            }
            Err(error) => return Ok(unreadable(&path, error)),
        }
    }
    // Copy the old store's main file and WAL before SQLite can open them.
    // Recovery and upgrades can then run without touching the old journal
    // or creating any sidecars in the undo folder.
    let private = tempfile::Builder::new()
        .prefix(".mc-restore-")
        .tempdir_in(scratch)?;
    let copy = private
        .path()
        .join(path.file_name().expect("store has a name"));
    fs::copy(&path, &copy)?;
    for (suffix, sidecar) in sidecars {
        fs::copy(sidecar, super::super::read_only::sidecar(&copy, suffix))?;
    }
    progress.worked(1, None, What::FILES);
    let private_conn = kind.open_for_writing(&copy)?;
    let version = match kind.version(&private_conn) {
        Ok(version) if kind.supported(version) => version,
        Ok(version) => {
            return Ok(unreadable(
                &path,
                format!("unsupported store version {version}"),
            ))
        }
        Err(error) => return Ok(unreadable(&path, error)),
    };
    let check = check_readable(&private_conn, version != kind.current(), progress);
    if check.is_ok() {
        private_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    }
    drop(private_conn);
    if let Err(error) = check {
        return Ok(unreadable(&path, error));
    }
    if version != kind.current() {
        kind.upgrade(&copy, progress)?;
    }
    Ok(Some(Old {
        conn: sqlite_checkpoint::immutable(&copy)?,
        path: copy,
        _private: Some(private),
    }))
}

/// Whether the tables that are read here are undamaged. A store can hold many
/// gigabytes, and checking them takes minutes, in which the restore counts as
/// stuck. So each table is checked by itself, and the search index and the
/// summaries' vectors, most of the bytes, only before an upgrade reads them.
fn check_readable(conn: &Connection, upgrades: bool, progress: &Progress<'_>) -> Result<()> {
    let tables = conn
        .prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND rootpage > 0 AND name NOT GLOB 'sqlite_*'
               AND (?1 OR NOT (name GLOB '*_fts*' OR name GLOB 'message_history_*'
                               OR name = 'compartment_chunk_embeddings'))",
        )?
        .query_map([upgrades], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (index, table) in tables.iter().enumerate() {
        let answer: String = conn.query_row(
            &format!("PRAGMA quick_check({})", quoted(table)),
            [],
            |row| row.get(0),
        )?;
        if answer != "ok" {
            return Err(format!("{table}: {answer}").into());
        }
        progress.worked(index as u64 + 1, Some(tables.len() as u64), What::RECORDS);
    }
    Ok(())
}
