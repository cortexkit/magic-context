//! Only the ordinary project scopes are resumed. Lab Worker scopes are
//! deliberately not stored, so a later sync cannot revive them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use subc_protocol::scope::{ScopeKind, ScopeRecord};

use super::{Record, ScopeError, ScopeKey};

pub(crate) use crate::metadata_keys::child_scopes::KEY_PREFIX;

pub(super) struct OrdinaryStore {
    path: PathBuf,
    key: String,
}

impl OrdinaryStore {
    pub(super) fn new(path: &Path, module_id: &str) -> Self {
        Self {
            path: path.to_owned(),
            key: format!("{KEY_PREFIX}{module_id}"),
        }
    }

    fn connect(&self) -> Result<Connection, ScopeError> {
        let conn = crate::context_db::open_connection(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(store_error)?;
        conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)
            .map_err(store_error)?;
        Ok(conn)
    }

    pub(super) fn load(&self) -> Result<BTreeMap<ScopeKey, Record>, ScopeError> {
        let saved: Option<String> = self
            .connect()?
            .query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                [&self.key],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_error)?;
        let Some(saved) = saved else {
            return Ok(BTreeMap::new());
        };
        let saved: Vec<ScopeRecord> = serde_json::from_str(&saved).map_err(store_error)?;
        let mut refs = BTreeSet::new();
        let mut records = BTreeMap::new();
        for wire in saved {
            let folder = wire
                .workdir
                .as_ref()
                .filter(|folder| Path::new(folder).is_absolute())
                .ok_or_else(|| store_error("an ordinary record has no absolute workdir"))?;
            if wire.kind != ScopeKind::Ephemeral
                || wire.scope_epoch == 0
                || wire.scope_ref.is_empty()
                || !refs.insert(wire.scope_ref.clone())
                || records.contains_key(&(folder.clone(), None))
            {
                return Err(store_error("invalid or duplicate ordinary scope record"));
            }
            records.insert((folder.clone(), None), Record { wire, worker: None });
        }
        Ok(records)
    }

    pub(super) fn save<'a>(
        &self,
        records: impl Iterator<Item = &'a ScopeRecord>,
    ) -> Result<(), ScopeError> {
        let value = serde_json::to_string(&records.collect::<Vec<_>>()).map_err(store_error)?;
        let conn = self.connect()?;
        // The daemon can acknowledge a scope before the database's next
        // checkpoint. Don't let a power loss erase the ordinary scope then.
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(store_error)?;
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![self.key, value],
        )
        .map_err(store_error)?;
        Ok(())
    }
}

fn store_error(error: impl std::fmt::Display) -> ScopeError {
    ScopeError {
        code: "child_scope_store".into(),
        message: error.to_string(),
    }
}
