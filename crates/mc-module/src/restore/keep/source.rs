use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use cortexkit_restore::What;
use rusqlite::{config::DbConfig, Connection, OpenFlags};

use crate::agent_data::snapshot::quoted;
use crate::{context_db, sqlite_checkpoint, store};

use super::{space, Progress, Result};

#[derive(Clone, Copy)]
pub(in crate::restore) enum Kind {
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
            Self::Context => drop(space::opening(context_db::ContextDb::open_reporting(
                path,
                &|v| {
                    progress.worked(v.into(), None, What::RECORDS);
                },
            ))?),
            Self::Sessions => drop(space::opening(store::Store::open_for_restore(path))?),
        }
        Ok(())
    }

    pub(super) fn carried_tables(self, conn: &Connection) -> rusqlite::Result<Vec<String>> {
        Ok(match self {
            Self::Context => crate::agent_data::moved::MOVED
                .iter()
                .map(|table| table.name)
                .chain(CONTEXT_TABLES.iter().copied())
                .chain(super::memories::CHILDREN.iter().copied())
                .map(str::to_owned)
                .collect(),
            Self::Sessions => super::sessions::tables(conn)?
                .into_iter()
                .chain(["state_texts".into()])
                .collect(),
        })
    }
}

// The chat snapshot supplies its own table list. These are the remaining
// inputs: schema, ownership/deletion, import provenance and project rows.
const CONTEXT_TABLES: &[&str] = &[
    "schema_migrations",
    "context_store_meta",
    "retire_chats",
    "project_removal_chats",
    "project_removal_groups",
    "session_agent",
    "chat_storage_names",
    super::context::IMPORT_RECORDS,
    super::context::IMPORT_REPLIES,
    "mc_import_origins",
    "memories",
    "primers",
    "replica_state",
    "replica_ids",
    "replica_outbox",
    "memory_conflict_links",
    "memory_successor_links",
    "memory_observations",
];

pub(super) struct Old {
    conn: Connection,
    path: PathBuf,
    wal: bool,
    _private: Option<tempfile::TempDir>,
}

impl Old {
    pub(super) fn uri(&self) -> rusqlite::Result<String> {
        if self.wal {
            sqlite_checkpoint::wal_reader_uri(&self.path)
        } else {
            sqlite_checkpoint::immutable_uri(&self.path)
        }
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

fn damaged(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase, Unknown};
    // `Unknown` is SQLite's general error, such as a missing table.
    matches!(
        error.sqlite_error_code(),
        Some(DatabaseCorrupt | NotADatabase | Unknown)
    )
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
                if let Err(error) = check_readable(&conn, kind, Some(progress)) {
                    return Ok(unreadable(&path, error));
                }
                return Ok(Some(Old {
                    conn,
                    path,
                    wal: false,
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
    let private = tempfile::Builder::new()
        .prefix(space::PREFIX)
        .tempdir_in(scratch)?;
    let copy = private
        .path()
        .join(path.file_name().expect("store has a name"));
    if let [("-wal", wal)] = sidecars.as_slice() {
        if fs::hard_link(&path, &copy).is_ok() {
            space::during_copy(scratch, fs::metadata(wal)?.len(), || {
                copy_file(
                    wal,
                    &super::super::read_only::sidecar(&copy, "-wal"),
                    progress,
                )
            })?;
            let conn = Connection::open_with_flags(
                &copy,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            match kind.version(&conn) {
                Ok(version) if version == kind.current() => {
                    if let Err(error) = check_readable(&conn, kind, Some(progress)) {
                        return Ok(unreadable(&path, error));
                    }
                    return Ok(Some(Old {
                        conn,
                        path: copy,
                        wal: true,
                        _private: Some(private),
                    }));
                }
                Ok(version) if kind.supported(version) => (),
                Ok(version) => {
                    return Ok(unreadable(
                        &path,
                        format!("unsupported store version {version}"),
                    ))
                }
                // A damaged file is skipped like any other unreadable store.
                // A failed read or a full disk says nothing about the file,
                // so the restore stops and can be tried again.
                Err(error) if damaged(&error) => return Ok(unreadable(&path, error)),
                Err(error) => return Err(error.into()),
            }
            drop(conn);
            fs::remove_file(&copy)?;
            let shm = super::super::read_only::sidecar(&copy, "-shm");
            if regular(&shm)? {
                fs::remove_file(shm)?;
            }
        }
    }

    // An upgrade or journal recovery needs a writable copy. Check the room
    // before copying anything else, without touching any file in undo.
    let needed = std::iter::once(&path)
        .chain(sidecars.iter().map(|(_, file)| file))
        .try_fold(0_u64, |total, file| {
            fs::metadata(file).map(|meta| total.saturating_add(meta.len()))
        })?;
    space::check(scratch, needed)?;
    space::during_copy(scratch, needed, || {
        copy_file(&path, &copy, progress)?;
        for (suffix, sidecar) in sidecars {
            copy_file(
                &sidecar,
                &super::super::read_only::sidecar(&copy, suffix),
                progress,
            )?;
        }
        Ok(())
    })?;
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
    let check = check_readable(&private_conn, kind, Some(progress));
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
        wal: false,
        _private: Some(private),
    }))
}

fn copy_file(from: &Path, to: &Path, progress: &Progress<'_>) -> Result<()> {
    let mut source = fs::File::open(from)?;
    let mut target = fs::File::create(to)?;
    let size = source.metadata()?.len();
    let mut buffer = vec![0; 1024 * 1024];
    let mut done = 0;
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        target.write_all(&buffer[..count])?;
        done += count as u64;
        progress.worked(done, Some(size), "bytes");
    }
}

#[cfg(test)]
#[test]
fn copying_a_restore_file_reports_progress_before_the_whole_file_is_written() {
    let folder = tempfile::tempdir().unwrap();
    let handoff = cortexkit_restore::folder::Handoff::new(crate::MODULE_ID, vec![]);
    let root = folder.path();
    cortexkit_restore::folder::Restored::write(root, &handoff, 1).unwrap();
    let restored = cortexkit_restore::folder::Restored::take(root)
        .unwrap()
        .unwrap();
    let from = root.join("in");
    let to = root.join("out");
    fs::write(&from, vec![7; 2 * 1024 * 1024]).unwrap();
    copy_file(&from, &to, &Progress::new(&restored)).unwrap();
    assert_eq!(fs::read(from).unwrap(), fs::read(to).unwrap());
    let reported: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("restored-progress.json")).unwrap()).unwrap();
    assert_eq!(reported["progress"]["done"], 1024 * 1024);
    assert_eq!(reported["progress"]["total"], 2 * 1024 * 1024);
}

/// A current store only needs intact carry inputs. An older store first
/// runs migrations, which can read even tables that are never copied.
pub(in crate::restore) fn check_readable(
    conn: &Connection,
    kind: Kind,
    progress: Option<&Progress<'_>>,
) -> Result<()> {
    let version = kind.version(conn)?;
    if !kind.supported(version) {
        return Err(format!("unsupported store version {version}").into());
    }
    let tables = if version == kind.current() {
        kind.carried_tables(conn)?
    } else {
        conn.prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND rootpage > 0 AND name NOT GLOB 'sqlite_*'",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (index, table) in tables.iter().enumerate() {
        let answer: String = conn.query_row(
            &format!("PRAGMA quick_check({})", quoted(table)),
            [],
            |row| row.get(0),
        )?;
        if answer != "ok" {
            return Err(format!("{table}: {answer}").into());
        }
        if let Some(progress) = progress {
            progress.worked(index as u64 + 1, Some(tables.len() as u64), What::RECORDS);
        }
    }
    Ok(())
}
