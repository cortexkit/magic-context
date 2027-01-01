//! Replacing an unopened copy is reversible until the installer switches.

use std::{path::Path, sync::Arc};

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use rusqlite::{config::DbConfig, params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::chats::{clear, hold, key, recorded};
use super::engine::{blocking, Backend};
use super::{
    personal, state,
    units::{self, Unit},
};
use crate::agent_data::gate::Gate;
use crate::import::wire::Destination;
use crate::store::Store;

const PRIVATE_PROJECT: &str = "app-move-private:";

pub(super) fn private_project(project: &str) -> String {
    format!("{PRIVATE_PROJECT}{project}")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Phase {
    Staging,
    Forward,
    Installed,
    Back,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Replacement {
    pub phase: Phase,
    pub previous: String,
    pub target: String,
    pub staging: String,
    pub backup: String,
}

impl Replacement {
    pub fn new(conn: &Connection, previous: String, target: String) -> rusqlite::Result<Self> {
        let salt: String =
            conn.query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))?;
        Ok(Self {
            phase: Phase::Staging,
            previous,
            target,
            staging: format!("app-move:{salt}:staging"),
            backup: format!("app-move:{salt}:backup"),
        })
    }

    pub fn forward(
        &self,
        conn: &mut Connection,
        id: &str,
        unit: &mut Unit,
    ) -> rusqlite::Result<()> {
        exchange(
            conn,
            id,
            unit,
            Phase::Forward,
            [
                (&self.previous, &self.backup, Visibility::Hide),
                (&self.staging, &self.target, Visibility::Show),
            ],
        )
    }

    pub fn back(&self, conn: &mut Connection, id: &str, unit: &mut Unit) -> rusqlite::Result<()> {
        exchange(
            conn,
            id,
            unit,
            Phase::Back,
            [
                (&self.target, &self.staging, Visibility::Hide),
                (&self.backup, &self.previous, Visibility::Show),
            ],
        )
    }

    pub fn forward_state(&self, store: &Store, app: &str) -> rusqlite::Result<()> {
        store.swap_held(
            &store_key(app, &self.staging),
            &store_key(app, &self.previous),
            &self.backup,
            &self.target,
        )
    }

    pub fn back_state(&self, store: &Store, app: &str) -> rusqlite::Result<()> {
        store.swap_held(
            &store_key(app, &self.backup),
            &store_key(app, &self.target),
            &self.staging,
            &self.previous,
        )
    }
}

fn store_key(app: &str, session: &str) -> SessionRef {
    SessionRef::new(super::personal::RUNNER, app, session)
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
enum Visibility {
    Hide,
    Show,
}

fn exchange(
    conn: &mut Connection,
    id: &str,
    unit: &mut Unit,
    phase: Phase,
    changes: [(&str, &str, Visibility); 2],
) -> rusqlite::Result<()> {
    // No authored row changes here. Updating the name must not create tag,
    // history or collection revisions for either chat.
    let enabled = conn.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    let result = (|| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.pragma_update(None, "defer_foreign_keys", true)?;
        for (from, to, visibility) in changes {
            rename(&tx, &unit.key.app, from, to, visibility)?;
        }
        unit.info
            .replacement
            .as_mut()
            .expect("replacement receipt")
            .phase = phase;
        units::put(&tx, id, unit)?;
        tx.commit()
    })();
    let reset = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, enabled);
    result.and(reset.map(|_| ()))
}

fn rename(
    conn: &Connection,
    app: &str,
    from: &str,
    to: &str,
    visibility: Visibility,
) -> rusqlite::Result<()> {
    // Both complete copies mapped every FTS row. Follow the rowids before the
    // map itself is renamed, instead of scanning the whole index for each chat.
    conn.execute(
        "UPDATE message_history_fts SET session_id=?2 WHERE rowid IN
           (SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id=?1) AND session_id=?1",
        params![from, to],
    )?;
    for table in crate::move_batches::session_id_tables(conn, false)? {
        if table == "message_history_fts" {
            continue;
        }
        let (has_harness, has_project): (bool, bool) = conn.query_row(
            "SELECT count(*) FILTER (WHERE name='harness')>0,
                    count(*) FILTER (WHERE name='project_path')>0 FROM pragma_table_info(?1)",
            [&table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let scope = if has_harness {
            "AND harness=?3"
        } else {
            "AND ?3 IS NOT NULL"
        };
        let project = match (has_project, visibility) {
            (true, Visibility::Hide) => ",project_path=?4 || project_path",
            (true, Visibility::Show) => {
                ",project_path=CASE WHEN substr(project_path,1,length(?4))=?4
                 THEN substr(project_path,length(?4)+1) ELSE project_path END"
            }
            (false, _) => "",
        };
        // The FTS triggers are off during the exchange; preserve the key of
        // the postings that already exist, and let backfill handle any others.
        let keep_words = if table == "compartments" {
            format!(
                ",{}",
                crate::context_migrations::summary_words_128::keep_key_on_rename()
            )
        } else {
            String::new()
        };
        let table = crate::move_batches::quoted(&table);
        let sql = format!(
            "UPDATE {table} SET session_id=?2{project}{keep_words} WHERE session_id=?1 {scope}"
        );
        if has_project {
            conn.execute(&sql, params![from, to, app, PRIVATE_PROJECT])?;
        } else {
            conn.execute(&sql, params![from, to, app])?;
        }
    }
    crate::import::session_note_origins::rename(conn, from, to)
}

fn replacement_name(unit: &Unit, session: &str) -> Destination {
    Destination {
        runner: personal::RUNNER.into(),
        harness: unit.key.app.clone(),
        session: session.into(),
        session_ref: String::new(),
    }
}

pub(super) fn finish_replacement(
    writer: &mut Connection,
    store: &Store,
    id: &str,
    unit: &mut Unit,
    service: &dyn Backend,
) -> Result<(), Refusal> {
    let exchange = unit.info.replacement.as_mut().expect("replacement receipt");
    exchange
        .forward_state(store, &unit.key.app)
        .map_err(super::database)?;
    #[cfg(test)]
    service.chat_checkpoint("sessions_swapped")?;
    let target = exchange.target.clone();
    let previous = exchange.previous.clone();
    exchange.phase = Phase::Installed;
    unit.state = "done".into();
    units::put(writer, id, unit).map_err(super::database)?;
    service.removed(&key(&replacement_name(unit, &previous)));
    service.installed(&key(&replacement_name(unit, &target)));
    Ok(())
}

pub(super) async fn recover_replacement(
    path: &Path,
    id: &str,
    store: &Arc<Store>,
    mut unit: Unit,
    service: Arc<dyn Backend>,
) -> Result<(), Refusal> {
    let target = recorded(&unit).ok_or_else(|| super::internal("replacement lacks a target"))?;
    let mut held = hold(service.as_ref(), id, &unit, &target)?;
    held.preserve = true;
    let (path, store, id) = (path.to_owned(), store.clone(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let mut writer = state::work_writer(&path).map_err(super::database)?;
        finish_replacement(&mut writer, &store, &id, &mut unit, service.as_ref())
    })
    .await
    .map_err(super::internal)?
}

pub(super) async fn rollback_replacement(
    path: &Path,
    id: &str,
    store: &Arc<Store>,
    unit: &mut Unit,
    service: Arc<dyn Backend>,
) -> Result<(), Refusal> {
    let exchange = unit.info.replacement.clone().expect("replacement receipt");
    let actual = replacement_name(unit, &exchange.target);
    let previous = replacement_name(unit, &exchange.previous);
    let staged_name = replacement_name(unit, &exchange.staging);
    let mut held = if exchange.phase != Phase::Staging {
        let mut held = hold(service.as_ref(), id, unit, &actual)?;
        held.preserve = true;
        Some(held)
    } else {
        None
    };
    let (path, id, store, mut staged) =
        (path.to_owned(), id.to_owned(), store.clone(), unit.clone());
    let was_installed = exchange.phase != Phase::Staging;
    #[cfg(test)]
    let checkpoints = service.clone();
    let revised = tokio::task::spawn_blocking(move || {
        let mut writer = state::work_writer(&path).map_err(super::database)?;
        if matches!(exchange.phase, Phase::Forward | Phase::Installed) {
            exchange
                .back(&mut writer, &id, &mut staged)
                .map_err(super::database)?;
            #[cfg(test)]
            checkpoints.chat_checkpoint("context_reverted")?;
        }
        if was_installed {
            exchange
                .back_state(&store, &staged.key.app)
                .map_err(super::database)?;
            #[cfg(test)]
            checkpoints.chat_checkpoint("sessions_reverted")?;
        }
        clear(&path, &store, &staged_name)?;
        staged.state = "waiting".into();
        staged.target = None;
        staged.receipt = None;
        staged.info.replacement = None;
        units::put(&writer, &id, &staged).map_err(super::database)?;
        Ok::<_, Refusal>(staged)
    })
    .await
    .map_err(super::internal)??;
    if let Some(held) = held.take() {
        held.done();
    }
    if was_installed {
        service.removed(&key(&actual));
        service.installed(&key(&previous));
    }
    *unit = revised;
    Ok(())
}

pub(super) async fn settle_replacements(
    path: &Path,
    store: &Arc<Store>,
    service: Arc<dyn Backend>,
) -> Result<(), Refusal> {
    let lookup = path.to_owned();
    let pending = blocking(move || {
        let conn = state::read(&lookup)?;
        let Some(id) = state::open_id(&conn)? else {
            return Ok(None);
        };
        let record = state::load(&conn, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        Ok(Some((record, units::chat_targets(&conn, &id)?)))
    })
    .await?;
    if let Some((record, units)) = pending {
        for mut unit in units {
            let Some(exchange) = &unit.info.replacement else {
                continue;
            };
            match exchange.phase {
                Phase::Forward if record.step != "removing" => {
                    recover_replacement(path, &record.id, store, unit, service.clone()).await?;
                }
                Phase::Staging | Phase::Back => {
                    rollback_replacement(path, &record.id, store, &mut unit, service.clone())
                        .await?;
                }
                _ => (),
            }
        }
    }
    discard_backups(path, store, service).await
}

pub(super) fn restore_holds(conn: &Connection, gate: &Gate) -> rusqlite::Result<()> {
    let fence = |unit: &Unit, replacement: &Replacement| {
        let previous =
            (replacement.previous != replacement.target).then(|| replacement.previous.clone());
        gate.load_orphan_replacement(
            super::chats::hold_name(&unit.key),
            replacement.target.clone(),
            previous,
        );
    };
    // A restore may close an interrupted move before the view swap was
    // replayed. A closed move with an installed view no longer needs a fence.
    for (_, unit) in units::closed_replacements(conn)? {
        let replacement = unit
            .info
            .replacement
            .as_ref()
            .expect("closed replacement receipt");
        if matches!(replacement.phase, Phase::Forward | Phase::Back) {
            fence(&unit, replacement);
        }
    }
    if let Some(id) = state::open_id(conn)? {
        for unit in units::chat_targets(conn, &id)? {
            if let Some(replacement) = &unit.info.replacement {
                if replacement.phase != Phase::Staging {
                    fence(&unit, replacement);
                }
            } else if let Some(target) = unit
                .target
                .filter(|target| unit.state == "copying" && target != &unit.key.source)
            {
                gate.load_orphan_import(super::chats::hold_name(&unit.key), target);
            }
        }
    }
    Ok(())
}

async fn discard_backups(
    path: &Path,
    store: &Arc<Store>,
    service: Arc<dyn Backend>,
) -> Result<(), Refusal> {
    let lookup = path.to_owned();
    let closed = blocking(move || units::closed_replacements(&state::read(&lookup)?)).await?;
    for (id, mut unit) in closed {
        match unit
            .info
            .replacement
            .as_ref()
            .expect("closed replacement receipt")
            .phase
        {
            Phase::Forward => {
                recover_replacement(path, &id, store, unit.clone(), service.clone()).await?;
            }
            Phase::Staging | Phase::Back => {
                rollback_replacement(path, &id, store, &mut unit, service.clone()).await?;
                continue;
            }
            Phase::Installed => (),
        }
        let exchange = unit
            .info
            .replacement
            .take()
            .expect("closed replacement receipt");
        unit.state = "done".into();
        let target = replacement_name(&unit, &exchange.target);
        match hold(service.as_ref(), &id, &unit, &target) {
            Ok(held) => held.done(),
            Err(error) if error.code == "already_open" => (),
            Err(error) => return Err(error),
        }
        let (path, store) = (path.to_owned(), store.clone());
        tokio::task::spawn_blocking(move || {
            clear(&path, &store, &replacement_name(&unit, &exchange.backup))?;
            units::put(
                &state::work_writer(&path).map_err(super::database)?,
                &id,
                &unit,
            )
            .map_err(super::database)
        })
        .await
        .map_err(super::internal)??;
    }
    Ok(())
}
