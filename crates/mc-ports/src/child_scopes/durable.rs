//! Ordinary scopes and their side-chat bindings are resumed. Lab Worker
//! scopes are deliberately not stored, so a later sync cannot revive them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mc_db::startup_error::{Damage, Sign, StartupError, StoreFile};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use subc_protocol::scope::{ScopeKind, ScopeRecord};

use super::{Kind, Record, SavedScope, ScopeError, ScopeKey};

pub(crate) use crate::metadata_keys::child_scopes::KEY_PREFIX;
use crate::metadata_keys::child_scopes::{BINDINGS_PREFIX, LINKS_PREFIX};

pub(super) struct OrdinaryStore {
    path: PathBuf,
    key: String,
    bindings: String,
    links: String,
}

impl OrdinaryStore {
    pub(super) fn new(path: &Path, module_id: &str) -> Self {
        Self {
            path: path.to_owned(),
            key: format!("{KEY_PREFIX}{module_id}"),
            bindings: format!("{BINDINGS_PREFIX}{module_id}"),
            links: format!("{LINKS_PREFIX}{module_id}"),
        }
    }

    fn connect(&self) -> Result<Connection, ScopeError> {
        self.connect_db().map_err(store_error)
    }

    fn connect_db(&self) -> rusqlite::Result<Connection> {
        let conn = crate::context_db::open_connection(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)?;
        Ok(conn)
    }

    fn read(&self, key: &str) -> Result<Option<String>, StartupError> {
        let sqlite = |error| StoreFile::Context.sqlite(error, |error| error.to_string());
        self.connect_db()
            .map_err(sqlite)?
            .query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite)
    }

    pub(super) fn load_folders(&self) -> Result<BTreeMap<ScopeKey, Record>, StartupError> {
        let Some(saved) = self.read(&self.key)? else {
            return Ok(BTreeMap::new());
        };
        let saved: Vec<ScopeRecord> = parse(&saved)?;
        let mut refs = BTreeSet::new();
        let mut records = BTreeMap::new();
        for wire in saved {
            let folder = wire
                .workdir
                .as_ref()
                .filter(|folder| Path::new(folder).is_absolute())
                .ok_or_else(|| load_error("an ordinary record has no absolute workdir"))?;
            if wire.kind != ScopeKind::Ephemeral
                || wire.billed_to_parent
                || wire.scope_epoch == 0
                || wire.scope_ref.is_empty()
                || !refs.insert(wire.scope_ref.clone())
                || records.contains_key(&(folder.clone(), Kind::Folder))
            {
                return Err(load_error("invalid or duplicate ordinary scope record"));
            }
            records.insert(
                (folder.clone(), Kind::Folder),
                Record { wire, worker: None },
            );
        }
        Ok(records)
    }

    pub(super) fn load_bindings(
        &self,
        records: &mut BTreeMap<ScopeKey, Record>,
    ) -> Result<Vec<SavedScope>, StartupError> {
        let Some(saved) = self.read(&self.bindings)? else {
            return Ok(Vec::new());
        };
        let (projects, chats): (Vec<ScopeRecord>, Vec<SavedScope>) = parse(&saved)?;
        let mut refs: BTreeSet<_> = records
            .values()
            .map(|record| record.wire.scope_ref.clone())
            .collect();
        for wire in projects {
            let folder = wire
                .workdir
                .as_ref()
                .filter(|folder| Path::new(folder).is_absolute());
            let (Some(folder), Some(project)) = (folder, wire.project_id.as_ref()) else {
                return Err(load_error("a named scope has no workdir or project"));
            };
            let key = (folder.clone(), Kind::Project(project.clone()));
            if wire.kind != ScopeKind::Ephemeral
                || wire.billed_to_parent
                || wire.scope_epoch == 0
                || wire.scope_ref.is_empty()
                || !refs.insert(wire.scope_ref.clone())
                || records.contains_key(&key)
            {
                return Err(load_error("invalid or duplicate named scope"));
            }
            records.insert(key, Record { wire, worker: None });
        }
        let mut names = BTreeSet::new();
        for chat in &chats {
            let name = (
                &chat.session.runner,
                &chat.session.harness,
                &chat.session.session,
            );
            if !refs.contains(&chat.scope_ref) || !names.insert(name) {
                return Err(load_error("unknown scope or duplicate side chat"));
            }
        }
        Ok(chats)
    }

    pub(super) fn open_stages(&self) -> Result<BTreeSet<String>, ScopeError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT child_session_id FROM memory_stage_attempts
              WHERE state IN ('reserved', 'sending', 'dispatched', 'replied', 'resting')
               AND child_session_id IS NOT NULL
             UNION
             SELECT CASE WHEN json_valid(request_json) THEN
                        CASE WHEN json_type(request_json, '$.childSession') = 'text'
                             THEN json_extract(request_json, '$.childSession') END END
             FROM memory_check_attempts WHERE state = 'in_flight'",
            )
            .map_err(store_error)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .map_err(store_error)?;
        rows.filter_map(Result::transpose)
            .collect::<Result<_, _>>()
            .map_err(store_error)
    }

    pub(super) fn save_folders<'a>(
        &self,
        records: impl Iterator<Item = &'a ScopeRecord>,
    ) -> Result<(), ScopeError> {
        self.write(&self.key, &records.collect::<Vec<_>>())
    }

    // Older builds load the entire folder set and reject multiple records for
    // one folder. Keep project-specific scopes out of that row.
    pub(super) fn save_bindings<'a>(
        &self,
        projects: impl Iterator<Item = &'a ScopeRecord>,
        chats: &[SavedScope],
    ) -> Result<(), ScopeError> {
        let ordinary: Vec<_> = chats.iter().filter(|chat| chat.link.is_none()).collect();
        self.write(&self.bindings, &(projects.collect::<Vec<_>>(), ordinary))
    }

    // Keep linked records out of the rows read by builds that cannot publish
    // them. Each linked binding and its record are saved in the same write.
    pub(super) fn save_links<'a>(
        &self,
        links: impl Iterator<Item = (&'a ScopeRecord, &'a SavedScope)>,
    ) -> Result<(), ScopeError> {
        self.write(&self.links, &links.collect::<Vec<_>>())
    }

    pub(super) fn load_links(
        &self,
        records: &mut BTreeMap<ScopeKey, Record>,
        chats: &mut Vec<SavedScope>,
    ) -> Result<(), StartupError> {
        let Some(saved) = self.read(&self.links)? else {
            return Ok(());
        };
        let linked: Vec<(ScopeRecord, SavedScope)> = parse(&saved)?;
        for (wire, chat) in linked {
            let folder = wire
                .workdir
                .clone()
                .filter(|folder| Path::new(folder).is_absolute());
            let Some(folder) = folder else {
                return Err(load_error("a linked record has no absolute workdir"));
            };
            if wire.kind != ScopeKind::Ephemeral
                || !wire.billed_to_parent
                || wire.parent.is_none()
                || wire.project_id.is_some()
                || wire.scope_epoch != 1
                || wire.scope_ref.is_empty()
                || wire.scope_ref != chat.scope_ref
                || chat.link.is_none()
                || records
                    .values()
                    .any(|record| record.wire.scope_ref == wire.scope_ref)
            {
                return Err(load_error("invalid or duplicate linked side chat"));
            }
            if chats
                .iter()
                .any(|other| other.session == chat.session && other.link.is_some())
            {
                return Err(load_error("duplicate linked side chat"));
            }
            // Older ck-mc can save an ordinary binding while the linked row
            // is invisible to it. Prefer the original link on a later upgrade.
            chats.retain(|other| other.session != chat.session);
            let key = (folder, Kind::Linked(wire.scope_ref.clone()));
            records.insert(key, Record { wire, worker: None });
            chats.push(chat);
        }
        Ok(())
    }

    fn write(&self, key: &str, value: &impl serde::Serialize) -> Result<(), ScopeError> {
        let value = serde_json::to_string(value).map_err(store_error)?;
        let conn = self.connect()?;
        // The daemon can acknowledge a scope before the database's next
        // checkpoint. Don't let a power loss erase the ordinary scope then.
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(store_error)?;
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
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

fn parse<T: serde::de::DeserializeOwned>(saved: &str) -> Result<T, StartupError> {
    serde_json::from_str(saved).map_err(|error| {
        if serde_json::from_str::<serde::de::IgnoredAny>(saved).is_err() {
            let damage = Damage {
                store: StoreFile::Context,
                sign: Sign::Text,
            };
            StartupError::Damaged(damage, error.to_string())
        } else {
            // JSON of another shape can come from a newer version. The file
            // is whole, and a backup wouldn't help.
            load_error(error)
        }
    })
}

fn load_error(error: impl std::fmt::Display) -> StartupError {
    error.to_string().into()
}

#[cfg(test)]
mod tests {
    use super::super::ChildScopes;

    #[test]
    fn a_text_that_is_not_json_is_damage_and_json_of_another_shape_is_not() {
        for (text, damaged) in [("[{\"kind\":", true), ("[{\"kind\":\"later\"}]", false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mc.db");
            let db = crate::context_db::ContextDb::create(&path).unwrap();
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
                    [&format!("{}test", super::KEY_PREFIX), text],
                )
                .unwrap();
            });
            let error = ChildScopes::open_for_start("test", &path).err().unwrap();
            assert_eq!(error.damage().is_some(), damaged, "{error}");
        }
    }
}
