//! Writer names and frozen snapshots in the replica outbox.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};

use crate::context_migrations::replica_schema as schema;
use crate::memory_writes::replica_ids::global_id;

mod base64url;
pub mod snapshot;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use base64url::{decode, encode};

/// The replicated table of `kind`.
pub fn table(kind: &str) -> &'static schema::Table {
    match kind {
        "observation" => &schema::OBSERVATIONS,
        "primer" => &schema::PRIMERS,
        _ => &schema::MEMORIES,
    }
}

/// The id this store's global ids are formed under.
pub fn store_id(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT store_id FROM replica_state WHERE id = 1",
        [],
        |row| row.get(0),
    )
}

/// Name the writer of the changes `tx` makes from here until
/// [`unname_writer`], so their outbox rows say who made them. Only the
/// dreamer's change lists name themselves: every other change is recorded
/// as its row's source type (a create) or `ck-mc`. `epochs` are the
/// generations of the dreamer leases the run holds, by role
/// as defined by the dreamer lease. Each captured change carries the
/// epoch of its own row's role ([`schema`]), and none when the run doesn't
/// hold that role; a receiver skips a dreamer change older than the fence
/// of the row it changes when it applies the row.
///
/// A run that names epochs first freezes every change of another writer
/// still waiting to be sent for a row of a role it holds: that change goes
/// out as its own message, with the row as it stands now, and the run's
/// change of the row becomes a message of its own at the next revision. A
/// receiver that fences the run's change then still applies the other
/// writer's, and a run's stale change never travels inside a message that
/// carries no epoch. A run without epochs (no lease, or a build without
/// `memory-replica`) writes changes no receiver fences, so they join the
/// waiting ones as any change does.
pub fn name_writer(
    tx: &Connection,
    actor: &str,
    run_id: Option<i64>,
    epochs: &[(String, i64)],
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM replica_writer", [])?;
    if epochs.is_empty() {
        tx.execute(
            "INSERT INTO replica_writer (actor, run_id) VALUES (?1, ?2)",
            params![actor, run_id],
        )?;
    }
    for (role, epoch) in epochs {
        tx.execute(
            "INSERT INTO replica_writer (actor, run_id, role, epoch) VALUES (?1, ?2, ?3, ?4)",
            params![actor, run_id, role, epoch],
        )?;
        if !crate::shared_changes::installed(tx)? {
            freeze_waiting(tx, Some((actor, role, *epoch)))?;
        }
    }
    Ok(())
}

/// End [`name_writer`]'s naming, before the transaction commits, so no
/// other writer is ever named by it. The changes a run that named epochs
/// made are frozen as they stand, so a change another writer makes before
/// they are sent becomes a message of its own. That later message carries
/// the run's change too, as the row stood when that writer changed it:
/// the writer changed the row it saw, and its message is not fenced.
pub fn unname_writer(tx: &Connection) -> rusqlite::Result<()> {
    let epochs: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM replica_writer WHERE epoch IS NOT NULL)",
        [],
        |row| row.get(0),
    )?;
    if epochs && !crate::shared_changes::installed(tx)? {
        freeze_waiting(tx, None)?;
    }
    tx.execute("DELETE FROM replica_writer", [])?;
    Ok(())
}

/// Freeze the outbox rows waiting to be sent for rows already sent once:
/// with `Some((actor, role, epoch))`, those of rows of `role` written by
/// another actor or under another epoch; with `None`, those that carry an
/// epoch (a run's own changes). A row never sent travels as a create, and
/// no receiver holds an earlier change of it to fence it by, so its
/// changes stay joined.
fn freeze_waiting(tx: &Connection, other_than: Option<(&str, &str, i64)>) -> rusqlite::Result<()> {
    let mut waiting: Vec<(i64, String, i64)> = Vec::new();
    for table in schema::TABLES {
        let role = schema::row_role(table, "t");
        let (condition, values): (String, Vec<rusqlite::types::Value>) = match other_than {
            Some((actor, role_held, epoch)) => (
                format!("{role} = ?1 AND NOT (o.actor = ?2 AND o.epoch IS ?3)"),
                vec![
                    role_held.to_owned().into(),
                    actor.to_owned().into(),
                    epoch.into(),
                ],
            ),
            None => ("o.epoch IS NOT NULL".to_owned(), Vec::new()),
        };
        let mut statement = tx.prepare(&format!(
            "SELECT o.id, o.kind, o.local_id FROM replica_outbox o JOIN {name} t ON t.id = o.local_id
              WHERE o.kind = '{kind}' AND o.state = 'pending' AND o.frozen IS NULL
                AND o.change <> 'delete' AND t.global_id IS NOT NULL AND {condition}",
            name = table.name,
            kind = table.kind,
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        for row in rows {
            waiting.push(row?);
        }
    }
    if waiting.is_empty() {
        return Ok(());
    }
    let store = store_id(tx)?;
    for (outbox_id, kind, local_id) in waiting {
        freeze(tx, outbox_id, &kind, local_id, &store)?;
    }
    Ok(())
}

/// A message's fixed content: the row's global id and revision, the level
/// and owner its subject names, and its snapshot (none for a delete).
pub struct Frozen {
    pub global_id: String,
    pub revision: i64,
    pub level: Option<String>,
    pub owner: String,
    pub snapshot: Option<Map<String, Value>>,
}

/// Fix outbox row `outbox_id`'s message to row `local_id` of `kind` as it
/// stands now, storing its snapshot with the outbox row, its revision, and
/// the global id, level and owner it is sent under. A row never sent gets
/// its global id now when `assign`; otherwise it is left as it is and
/// `None` returned, as it is when the row is gone.
pub fn fix(
    tx: &Connection,
    outbox_id: i64,
    kind: &str,
    local_id: i64,
    store_id: &str,
    assign: bool,
) -> rusqlite::Result<Option<Frozen>> {
    let Some(current) = current(tx, kind, local_id)? else {
        return Ok(None);
    };
    let global = match current.global_id {
        Some(global) => global,
        None if assign => {
            let global = global_id(store_id, kind, local_id);
            snapshot::assign(tx, kind, local_id, &global)?;
            global
        }
        None => return Ok(None),
    };
    let snapshot = snapshot::read(tx, kind, store_id, local_id)?;
    tx.execute(
        "UPDATE replica_outbox SET frozen = ?2, revision = ?3, global_id = ?4, level = ?5, owner = ?6
          WHERE id = ?1",
        params![
            outbox_id,
            serde_json::to_string(&snapshot).expect("a snapshot serializes"),
            current.revision,
            global,
            current.level,
            current.owner
        ],
    )?;
    Ok(Some(Frozen {
        global_id: global,
        revision: current.revision,
        level: current.level,
        owner: current.owner,
        snapshot,
    }))
}

/// Freeze outbox row `outbox_id`, a change of row `local_id` of `kind`
/// that was sent once before, as the row stands now
/// ([`name_writer`]). From here on it carries this snapshot, and a
/// further change of the row is an outbox row of its own.
pub fn freeze(
    tx: &Connection,
    outbox_id: i64,
    kind: &str,
    local_id: i64,
    store_id: &str,
) -> rusqlite::Result<()> {
    fix(tx, outbox_id, kind, local_id, store_id, false)?;
    Ok(())
}

/// A row's global id, revision, and the level and owner its subject names.
pub struct Current {
    pub global_id: Option<String>,
    pub revision: i64,
    pub level: Option<String>,
    pub owner: String,
}

pub fn current(conn: &Connection, kind: &str, id: i64) -> rusqlite::Result<Option<Current>> {
    let (level, owner) = match kind {
        "memory" => ("level", "owner_id"),
        "primer" => ("NULL", "project_path"),
        _ => ("NULL", "'all'"),
    };
    conn.query_row(
        &format!(
            "SELECT global_id, revision, {level}, {owner} FROM {} WHERE id = ?1",
            table(kind).name
        ),
        [id],
        |row| {
            Ok(Current {
                global_id: row.get(0)?,
                revision: row.get(1)?,
                level: row.get(2)?,
                owner: row.get(3)?,
            })
        },
    )
    .optional()
}
