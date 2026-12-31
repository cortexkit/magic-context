//! A project stays local until its registry owner confirms it is managed.

use crate::client::RunnerClient;
use crate::context_db::ContextDb;
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const PREFIX: &str = mc_db::shared_changes::LOCAL_PROJECT_MARK;

#[derive(Default)]
pub(crate) struct Checks {
    managed: Mutex<HashSet<String>>,
    pending: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Checks {
    pub(crate) fn confirmed_managed(&self, project: &str) -> bool {
        self.managed
            .lock()
            .expect("managed project checks")
            .contains(project)
    }

    pub(crate) async fn refresh(&self, db: &ContextDb, client: &impl RunnerClient, project: &str) {
        let pending = self
            .pending
            .lock()
            .expect("pending project checks")
            .entry(project.to_owned())
            .or_default()
            .clone();
        let _check = pending.lock().await;
        let key = format!("{PREFIX}{project}");
        let unchecked = db.with_connection(|conn| conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1 AND value = 'unchecked')",
            [&key], |row| row.get::<_, bool>(0),
        )).unwrap_or(false);
        if !unchecked {
            return;
        }
        let answer =
            match tokio::time::timeout(Duration::from_secs(5), lookup_root(client, project, false))
                .await
            {
                Ok(answer) => answer,
                Err(_) => return,
            };
        let saved = db.with_connection(|conn| match answer {
            UnmanagedRoot::Unmanaged(_) => conn.execute(
                "UPDATE context_store_meta SET value = 'unmanaged' WHERE key = ?1",
                [&key],
            ),
            UnmanagedRoot::NotUnmanaged => {
                conn.execute("DELETE FROM context_store_meta WHERE key = ?1", [&key])
            }
            UnmanagedRoot::Unknown => Ok(0),
        });
        if matches!(answer, UnmanagedRoot::NotUnmanaged) && saved.is_ok() {
            self.managed
                .lock()
                .expect("managed project checks")
                .insert(project.to_owned());
        }
        if matches!(saved, Ok(rows) if rows > 0) {
            db.sharing_registry_changed();
        }
    }

    pub(crate) async fn refresh_for_catalog(
        &self,
        db: &ContextDb,
        client: &impl RunnerClient,
        project: &str,
    ) {
        let _ =
            tokio::time::timeout(Duration::from_secs(2), self.refresh(db, client, project)).await;
    }
}

pub(crate) fn held(conn: &Connection, project: &str) -> rusqlite::Result<bool> {
    mc_db::shared_changes::project_held(conn, project)
}

pub(crate) fn unmanaged(conn: &Connection, project: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key = ?1 AND value = 'unmanaged')",
        [format!("{PREFIX}{project}")],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

pub(crate) fn hold(conn: &Connection, project: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO context_store_meta(key, value) VALUES (?1, 'unchecked')",
        [format!("{PREFIX}{project}")],
    )?;
    Ok(())
}

pub(crate) fn hold_without_agent(
    conn: &Connection,
    project: &str,
    current: &cortexkit_role_compaction::read::SessionRef,
) -> rusqlite::Result<()> {
    let has_agent = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_projects p JOIN session_agent a
                        ON a.harness = p.harness AND a.session = p.session_id
                       WHERE p.project_path = ?1
                         AND NOT (a.runner = ?2 AND a.harness = ?3 AND a.session = ?4))",
        rusqlite::params![project, current.runner, current.harness, current.session],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_agent {
        hold(conn, project)?;
    }
    Ok(())
}

pub(crate) fn recheck_on_managed_setup(db: &ContextDb, project: &str) -> rusqlite::Result<()> {
    let changed = db.with_connection(|conn| {
        conn.execute(
            "UPDATE context_store_meta SET value = 'unchecked' WHERE key = ?1 AND value = 'unmanaged'",
            [format!("{PREFIX}{project}")],
        )
    })?;
    if changed != 0 {
        db.sharing_registry_changed();
    }
    Ok(())
}

pub(crate) fn held_projects(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    conn.prepare("SELECT substr(key, ?1) FROM context_store_meta WHERE key GLOB ?2")?
        .query_map(
            rusqlite::params![PREFIX.len() as i64 + 1, format!("{PREFIX}*")],
            |row| row.get(0),
        )?
        .collect()
}

/// A recent managed chat is enough to keep the project on its ordinary
/// schedule. Recency of a personal chat, by itself, is not that evidence.
pub(crate) fn recently_managed(
    conn: &Connection,
    candidates: &BTreeSet<String>,
    personal: &std::collections::HashSet<(&str, &str)>,
    cutoff: i64,
) -> rusqlite::Result<BTreeSet<String>> {
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let projects = serde_json::json!(candidates).to_string();
    let mut statement = conn.prepare_cached(&format!(
        "SELECT p.project_path, p.harness, p.session_id FROM session_projects p
         WHERE p.project_path IN (SELECT value FROM json_each(?1)) AND p.updated_at >= ?2
           AND NOT {} AND NOT EXISTS (SELECT 1 FROM project_removal_chats r
                                      WHERE r.session = p.session_id AND r.state = 'started')",
        mc_db::closed_chats::closed_sql("p.session_id"),
    ))?;
    let mut managed = BTreeSet::new();
    for row in statement.query_map(rusqlite::params![projects, cutoff], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })? {
        let (project, harness, session) = row?;
        if !personal.contains(&(harness.as_str(), session.as_str())) {
            managed.insert(project);
        }
    }
    Ok(managed)
}

#[derive(Debug, PartialEq, Eq)]
enum UnmanagedRoot {
    Unmanaged(String),
    NotUnmanaged,
    Unknown,
}

async fn lookup_root(
    client: &impl RunnerClient,
    project: &str,
    unknown_method_is_absent: bool,
) -> UnmanagedRoot {
    let body =
        serde_json::json!({"method":"project.unmanaged_root", "params":{"project_id":project}});
    let response = client.catalog_call(body.to_string().into_bytes()).await;
    let bytes = match response {
        Some(Ok(bytes)) => bytes,
        Some(Err(refusal)) if unknown_method_is_absent && refusal.code == "unknown_method" => {
            return UnmanagedRoot::NotUnmanaged;
        }
        _ => return UnmanagedRoot::Unknown,
    };
    #[derive(Deserialize)]
    struct Reply {
        result: Project,
    }
    #[derive(Deserialize)]
    struct Project {
        project_id: String,
        unmanaged: bool,
        root: Option<String>,
    }
    match serde_json::from_slice::<Reply>(&bytes) {
        Ok(Reply { result }) if result.project_id == project => {
            match (result.unmanaged, result.root) {
                (true, Some(root)) if std::path::Path::new(&root).is_absolute() => {
                    UnmanagedRoot::Unmanaged(root)
                }
                (false, None) => UnmanagedRoot::NotUnmanaged,
                _ => UnmanagedRoot::Unknown,
            }
        }
        _ => UnmanagedRoot::Unknown,
    }
}

pub(crate) async fn refresh_unchecked(checks: &Checks, db: &ContextDb, client: &impl RunnerClient) {
    let projects = db.with_connection(|conn| -> rusqlite::Result<Vec<String>> {
        conn.prepare(
            "SELECT key FROM context_store_meta WHERE key GLOB ?1 AND value = 'unchecked'",
        )?
        .query_map([format!("{PREFIX}*")], |row| row.get(0))?
        .collect()
    });
    for key in projects.unwrap_or_default() {
        if let Some(project) = key.strip_prefix(PREFIX) {
            checks.refresh(db, client, project).await;
        }
    }
}
