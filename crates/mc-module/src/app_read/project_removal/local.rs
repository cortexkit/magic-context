//! Authorize selected groups from the stored project-removal review, then delete in small batches.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::inventory;
use super::local_delete::{delete_local, LocalOutcome};
use super::receipt::Receipt;
use super::Scope;
use crate::context_db::ContextDb;

const BATCH_ROWS: usize = 32;
const BATCH_WINDOW: Duration = Duration::from_millis(18);

struct AuthorizedGroup {
    id: String,
    scope: Scope,
    shared_delete: SharedDelete,
}

enum SharedDelete {
    Receipt(Vec<String>),
    Person,
}

/// Identity needed by the batch and chat writers, regardless of who approved it.
#[derive(Clone, Copy)]
pub(crate) struct Removal<'a> {
    pub(crate) id: &'a str,
    pub(crate) project: &'a str,
}

impl<'a> From<&'a Receipt> for Removal<'a> {
    fn from(receipt: &'a Receipt) -> Self {
        Self {
            id: &receipt.removal_id,
            project: &receipt.project_id,
        }
    }
}

pub(crate) struct GroupFailure {
    pub(crate) group: String,
    pub(crate) error: rusqlite::Error,
}

pub(crate) fn discard_foreign(db: &ContextDb, computer: &str) -> rusqlite::Result<Vec<String>> {
    let (release, discarded) = db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let release = tx.prepare("SELECT session FROM project_removal_chats WHERE state = 'started' AND computer <> ?1")?
            .query_map([computer], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut discarded = Vec::new();
        for table in ["project_removal_chats", "project_removal_groups", "project_removal_tombstones"] {
            let rows = tx.prepare(&format!("DELETE FROM {table} WHERE computer <> ?1 RETURNING removal_id, computer"))?
                .query_map([computer], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            discarded.extend(rows.into_iter().map(|(removal, issuer)| (table, removal, issuer)));
        }
        super::leftovers::discard_foreign(&tx, computer)?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>((release, discarded))
    })?;
    for (table, removal_id, issuer) in discarded {
        tracing::info!(%table, %removal_id, %issuer, "ck-mc: discarded project removal progress from another computer");
    }
    Ok(release)
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;

#[derive(Deserialize)]
pub(super) struct ReviewedGroup {
    pub(super) group: String,
    pub(super) scope: Scope,
    pub(super) items: Vec<ReviewedItem>,
    #[serde(default)]
    pub(super) chats: Vec<ReviewedChat>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct ReviewedItem {
    pub(super) kind: String,
    id: Value,
    revision: Value,
    #[serde(default)]
    global_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ReviewedChat {
    pub(crate) harness: String,
    pub(crate) session_id: String,
    pub(crate) runner: Option<String>,
    pub(super) items: Vec<ReviewedItem>,
}

#[cfg(test)]
fn apply(db: &ContextDb, receipt: &Receipt, computer: &str, now: i64) -> rusqlite::Result<()> {
    match apply_with_sharing(db, receipt, computer, now, || false)?
        .into_iter()
        .next()
    {
        Some(failure) => Err(failure.error),
        None => Ok(()),
    }
}

pub(crate) fn apply_with_sharing(
    db: &ContextDb,
    receipt: &Receipt,
    computer: &str,
    now: i64,
    sharing_on: impl Fn() -> bool,
) -> rusqlite::Result<Vec<GroupFailure>> {
    let mut failures = Vec::new();
    let active = authorize(db, receipt, computer, now, sharing_on(), &mut failures)?;
    apply_authorized(
        db,
        receipt.into(),
        computer,
        active,
        sharing_on,
        &mut failures,
    );
    Ok(failures)
}

fn apply_authorized(
    db: &ContextDb,
    removal: Removal<'_>,
    computer: &str,
    active: Vec<AuthorizedGroup>,
    sharing_on: impl Fn() -> bool,
    failures: &mut Vec<GroupFailure>,
) {
    let generation = || {
        db.with_connection(|conn| mc_db::shared_store::erasure_generation(conn))
            .ok()
    };
    let before = generation();
    for AuthorizedGroup {
        id: group,
        scope,
        shared_delete,
    } in active
    {
        let action = Action {
            removal,
            group: &group,
            scope,
            computer,
            shared_delete: &shared_delete,
        };
        while scope == Scope::ThisComputer
            || matches!(shared_delete, SharedDelete::Person)
            || sharing_on()
        {
            match batch(db, &action) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    failures.push(GroupFailure {
                        group: group.clone(),
                        error,
                    });
                    break;
                }
            }
        }
        use crate::app_read::Change;
        match group.as_str() {
            "memories_local" | "memories_shared" => {
                db.changed(Change::project_memories(removal.project))
            }
            "notes" => db.changed(Change::Notes {
                project: removal.project.to_owned(),
                session: None,
            }),
            _ => {}
        }
    }
    if matches!((before, generation()), (Some(before), Some(after)) if before != after) {
        crate::retire::wal::reset_erased_context(&db.path);
    }
}

fn authorize(
    db: &ContextDb,
    receipt: &Receipt,
    computer: &str,
    now: i64,
    sharing_on: bool,
    failures: &mut Vec<GroupFailure>,
) -> rusqlite::Result<Vec<AuthorizedGroup>> {
    db.with_connection(|conn| {
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let was_open = open(&tx, &receipt.removal_id, computer)?;
        let mut active = Vec::new();
        for owner in receipt
            .owners
            .iter()
            .filter(|owner| owner.computer == computer && owner.module == crate::MODULE_ID)
        {
            let groups = reviewed_groups(
                &tx,
                &receipt.project_id,
                computer,
                &owner.review_digest,
                now,
            )?;
            let groups = groups.and_then(|groups| {
                owner
                    .selected
                    .iter()
                    .all(|selected| {
                        groups
                            .iter()
                            .any(|g| g.group == *selected && g.scope == owner.scope)
                    })
                    .then_some(groups)
                    .ok_or("review_mismatch")
            });
            for group in &owner.selected {
                // A failed group write must not undo the decision for any other group.
                let save = tx.savepoint()?;
                let setup = authorize_group(
                    &save,
                    &receipt.removal_id,
                    computer,
                    group,
                    owner.scope,
                    groups
                        .as_ref()
                        .map(|items| {
                            items
                                .iter()
                                .find(|item| item.group == *group && item.scope == owner.scope)
                                .expect("selections checked")
                        })
                        .map_err(|reason| *reason),
                    sharing_on,
                );
                match setup.and_then(|group| {
                    save.commit()?;
                    Ok(group)
                }) {
                    Ok(true) => active.push(AuthorizedGroup {
                        id: group.clone(),
                        scope: owner.scope,
                        shared_delete: SharedDelete::Receipt(
                            owner.shared_with.clone().unwrap_or_default(),
                        ),
                    }),
                    Ok(false) => {}
                    Err(error) => failures.push(GroupFailure {
                        group: group.clone(),
                        error,
                    }),
                }
            }
        }
        if was_open {
            // A group that waited for sharing can expire here as the last one.
            forget_imports(&tx, receipt.into(), computer)?;
        }
        tx.commit()?;
        Ok(active)
    })
}

pub(super) fn reviewed_groups(
    conn: &Connection,
    project: &str,
    computer: &str,
    digest: &str,
    now: i64,
) -> rusqlite::Result<Result<Vec<ReviewedGroup>, &'static str>> {
    let kept = conn
        .query_row(
            "SELECT expires_at_ms, groups_json, computer FROM project_removal_reviews
         WHERE review_digest = ?1 AND project_id = ?2",
            params![digest, project],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    Ok(match kept {
        None => Err("not_reviewed_here"),
        Some((expires, ..)) if expires <= now => Err("review_expired"),
        Some((_, None, _) | (_, _, None)) => Err("review_expired"),
        Some((_, _, Some(issuer))) if issuer != computer => Err("not_reviewed_here"),
        Some((_, Some(groups), Some(_))) => {
            serde_json::from_str(&groups).map_err(|_| "review_mismatch")
        }
    })
}

/// Whether a group of the removal still has work on this computer.
fn open(conn: &Connection, removal_id: &str, computer: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_removal_groups
          WHERE removal_id = ?1 AND computer = ?2 AND state IN ('pending', 'deleting'))",
        [removal_id, computer],
        |row| row.get(0),
    )
}

/// Once the removal's last group has ended, forget which old rows were
/// imported into the project, so that `import.projects` offers those the
/// removal took again. Each entry is decided on its own: one whose memory or
/// note the person still has stays, or the row would be offered, and copied, a
/// second time. The person also still has a memory that the dreamer moved to
/// the project's workspace; it names the project it came from.
///
/// A removal without memories or notes forgets nothing, and one with only
/// notes leaves the memories' entries. A memory the person deleted by hand
/// leaves its entry, which is why it does not come back; it must not come back
/// because the project's chats were removed later.
///
/// Call it only in the transaction that ends a group. The receipts are read
/// again at every start, and a later call would also forget an import made
/// into the same project since.
pub(crate) fn forget_imports(
    conn: &Connection,
    removal: Removal<'_>,
    computer: &str,
) -> rusqlite::Result<()> {
    if open(conn, removal.id, computer)? {
        return Ok(());
    }
    let project = removal.project;
    let (memories, notes): (bool, bool) = conn.query_row(
        "SELECT COALESCE(MAX(group_id IN ('memories_local', 'memories_shared')), 0),
                COALESCE(MAX(group_id = 'notes'), 0)
           FROM project_removal_groups WHERE removal_id = ?1 AND computer = ?2",
        [removal.id, computer],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !memories && !notes {
        return Ok(());
    }
    // A fleet join gives a project a new id, but a memory moved to the
    // workspace before it still names the old one.
    let mut names: Vec<String> = crate::legacy_projects::joins::project_aliases(conn)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, new)| new == project)
        .map(|(old, _)| old)
        .collect();
    names.push(project.to_owned());
    // A kept memory's history, evidence, vectors and file checks keep their
    // entries too: the import would insert them a second time under the same
    // memory, which their unique keys refuse. What the import copies from the
    // other tables it leaves out by itself when the row is there.
    conn.execute(
        "DELETE FROM mc_import_origins
          WHERE namespace = ?1 AND CASE
            WHEN source_table = 'notes' THEN ?3 AND NOT EXISTS (
                SELECT 1 FROM notes
                 WHERE notes.id = CAST(mc_import_origins.destination_key AS INTEGER)
                   AND notes.project_path = ?1)
            WHEN source_table IN ('memories', 'memory_history', 'memory_clause_evidence',
                                  'memory_embeddings', 'memory_verifications')
            THEN ?2 AND NOT EXISTS (
                SELECT 1 FROM memories
                 WHERE memories.id = CASE mc_import_origins.source_table
                         WHEN 'memories' THEN CAST(mc_import_origins.destination_key AS INTEGER)
                         WHEN 'memory_history' THEN (
                             SELECT memory_id FROM memory_history
                              WHERE id = CAST(mc_import_origins.destination_key AS INTEGER))
                         ELSE json_extract(mc_import_origins.destination_key, '$[0]') END
                   AND ((memories.level = 'project' AND memories.owner_id = ?1)
                        OR memories.source_project_id IN (SELECT value FROM json_each(?4))))
            ELSE 1 END",
        params![
            project,
            memories,
            notes,
            serde_json::to_string(&names).expect("project ids serialize")
        ],
    )?;
    conn.execute(
        "DELETE FROM mc_import_decisions WHERE namespace = ?1",
        [project],
    )?;
    Ok(())
}

fn authorize_group(
    conn: &Connection,
    removal_id: &str,
    computer: &str,
    group: &str,
    scope: Scope,
    reviewed: Result<&ReviewedGroup, &str>,
    sharing_on: bool,
) -> rusqlite::Result<bool> {
    let active_scope = scope == Scope::ThisComputer || sharing_on;
    let mut work = None;
    let state = match reviewed {
        Err(reason) => reason,
        Ok(_) if !active_scope => "pending",
        Ok(reviewed) => {
            if group == "chats" {
                let chats =
                    serde_json::to_string(&reviewed.chats).expect("reviewed chats serialize");
                conn.execute(
                    "INSERT INTO project_removal_groups (removal_id, computer, group_id, scope, state, work_json)
                     VALUES (?1, ?2, ?3, 'this_computer', 'deleting', ?4) ON CONFLICT DO NOTHING",
                    params![removal_id, computer, group, chats],
                )?;
                return Ok(false);
            }
            let mut items: Vec<_> = reviewed.items.iter().collect();
            if group == "records" {
                items.sort_by_key(|item| inventory::record_order(&item.kind));
            }
            work = Some(serde_json::to_string(&items).expect("reviewed items serialize"));
            "deleting"
        }
    };
    conn.execute(
        "INSERT INTO project_removal_groups (removal_id, computer, group_id, scope, state, work_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (removal_id, computer, group_id, scope) DO UPDATE
         SET state = excluded.state, work_json = excluded.work_json
         WHERE project_removal_groups.state = 'pending'",
        params![removal_id, computer, group, scope.as_str(), state, work],
    )?;
    Ok(group != "chats"
        && active_scope
        && conn.query_row(
            "SELECT state = 'deleting' FROM project_removal_groups
         WHERE removal_id = ?1 AND group_id = ?2 AND scope = ?3 AND computer = ?4",
            params![removal_id, group, scope.as_str(), computer],
            |row| row.get::<_, bool>(0),
        )?)
}

pub(super) fn stage_person(
    tx: &Connection,
    removal_id: &str,
    computer: &str,
    groups: &[ReviewedGroup],
) -> rusqlite::Result<()> {
    for group in groups {
        authorize_group(
            tx,
            removal_id,
            computer,
            &group.group,
            group.scope,
            Ok(group),
            true,
        )?;
    }
    Ok(())
}

pub(super) fn apply_person(
    db: &ContextDb,
    removal: Removal<'_>,
    computer: &str,
) -> rusqlite::Result<Vec<GroupFailure>> {
    let groups = db.with_connection(|conn| {
        conn.prepare("SELECT group_id, scope FROM project_removal_groups
                      WHERE removal_id = ?1 AND computer = ?2 AND state = 'deleting' AND group_id <> 'chats'
                      ORDER BY group_id")?
            .query_map([removal.id, computer], |row| {
                let scope: String = row.get(1)?;
                Ok(AuthorizedGroup {
                    id: row.get(0)?,
                    scope: if scope == "all_computers" { Scope::AllComputers } else { Scope::ThisComputer },
                    shared_delete: SharedDelete::Person,
                })
            })?.collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let mut failures = Vec::new();
    apply_authorized(db, removal, computer, groups, || true, &mut failures);
    Ok(failures)
}

pub(crate) enum ChatRevision {
    Gone,
    Matches,
    Changed,
}

impl ReviewedChat {
    pub(crate) fn unchanged(
        &self,
        tx: &rusqlite::Transaction<'_>,
        sessions: Option<&Connection>,
        project: &str,
    ) -> rusqlite::Result<ChatRevision> {
        let current =
            match inventory::read_chat(tx, sessions, project, &self.harness, &self.session_id)? {
                inventory::CurrentChat::Unowned => return Ok(ChatRevision::Changed),
                inventory::CurrentChat::Gone => return Ok(ChatRevision::Gone),
                inventory::CurrentChat::Rows(rows) => rows,
            };
        let pairs = |items: &[ReviewedItem]| {
            let mut rows: Vec<_> = items
                .iter()
                .map(|one| {
                    (
                        one.kind.clone(),
                        one.id.to_string(),
                        one.revision.to_string(),
                    )
                })
                .collect();
            rows.sort_unstable();
            rows
        };
        let mut current: Vec<_> = current
            .into_iter()
            .map(|one| {
                (
                    one.kind.to_owned(),
                    one.id.to_string(),
                    one.revision.to_string(),
                )
            })
            .collect();
        current.sort_unstable();
        Ok(if current == pairs(&self.items) {
            ChatRevision::Matches
        } else {
            ChatRevision::Changed
        })
    }
}

/// Whether neither store holds any content of the chat. What a finished
/// retire keeps on purpose to say whose chat it was doesn't count.
pub(crate) fn chat_gone(
    context: &Connection,
    sessions: Option<&std::path::Path>,
    harness: &str,
    session: &str,
) -> rusqlite::Result<bool> {
    let sessions = sessions
        .map(|path| Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY))
        .transpose()?;
    // A chat that is gone belongs to no project, so none is named.
    let left = inventory::read_chat(context, sessions.as_ref(), "", harness, session)?;
    Ok(matches!(left, inventory::CurrentChat::Gone))
}

pub(crate) fn reviewed_chats(
    db: &ContextDb,
    removal: Removal<'_>,
    computer: &str,
) -> rusqlite::Result<Option<Vec<ReviewedChat>>> {
    let Some((_, work)) =
        db.with_connection(|conn| work(conn, removal, "chats", Scope::ThisComputer, computer))?
    else {
        return Ok(None);
    };
    serde_json::from_str(&work).map(Some).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(crate) fn count_added_chats(
    context: &Connection,
    sessions: Option<&std::path::Path>,
    project: &str,
    reviewed: &std::collections::BTreeSet<(String, String)>,
) -> rusqlite::Result<usize> {
    let sessions = sessions
        .map(|path| Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY))
        .transpose()?;
    let (chats, _) = inventory::eligible_chats(context, sessions.as_ref(), project)?;
    Ok(chats
        .into_iter()
        .map(|chat| (chat.harness, chat.session_id))
        .filter(|key| !reviewed.contains(key))
        .count())
}

fn work(
    conn: &Connection,
    removal: Removal<'_>,
    group: &str,
    scope: Scope,
    computer: &str,
) -> rusqlite::Result<Option<(i64, String)>> {
    conn.query_row(
        "SELECT next_item, work_json FROM project_removal_groups
         WHERE removal_id = ?1 AND group_id = ?2 AND scope = ?3 AND computer = ?4 AND state = 'deleting'",
        params![removal.id, group, scope.as_str(), computer],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

struct Action<'a> {
    removal: Removal<'a>,
    group: &'a str,
    scope: Scope,
    computer: &'a str,
    shared_delete: &'a SharedDelete,
}

fn batch(db: &ContextDb, action: &Action<'_>) -> rusqlite::Result<bool> {
    let (removal, group, scope) = (action.removal, action.group, action.scope);
    let Some((start, work_json)) =
        db.with_connection(|conn| work(conn, removal, group, scope, action.computer))?
    else {
        return Ok(false);
    };
    let items = serde_json::from_str::<Vec<ReviewedItem>>(&work_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let start_index = usize::try_from(start).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if start_index == items.len() {
        let added = count_added(db, action, &items)?;
        db.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let ended = tx.execute(
                "UPDATE project_removal_groups SET state = 'done', work_json = NULL,
                        kept_changed = kept_changed + ?3
                 WHERE removal_id = ?1 AND group_id = ?2 AND scope = ?4 AND computer = ?5 AND state = 'deleting'",
                params![removal.id, group, added as i64, scope.as_str(), action.computer],
            )?;
            if ended > 0 {
                forget_imports(&tx, removal, action.computer)?;
                release_project_side_chats(&tx, removal.project)?;
            }
            tx.commit()
        })?;
        return Ok(false);
    }
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx.query_row(
            "SELECT next_item FROM project_removal_groups WHERE removal_id = ?1 AND group_id = ?2
             AND scope = ?3 AND computer = ?4 AND state = 'deleting'",
            params![removal.id, group, scope.as_str(), action.computer],
            |row| row.get::<_, i64>(0),
        ).optional()?;
        if current != Some(start) {
            return Ok(current.is_some());
        }
        let mut next = start;
        let mut deleted = 0;
        let mut kept = 0;
        let mut approved_memories = Vec::new();
        let begun = Instant::now();
        for item in items
            .get(start_index..)
            .ok_or(rusqlite::Error::InvalidQuery)?
            .iter()
            .take(BATCH_ROWS)
        {
            let outcome = if scope == Scope::ThisComputer {
                delete_local(
                    &tx,
                    removal.project,
                    group,
                    &item.kind,
                    &item.id,
                    &item.revision,
                )?
            } else if let SharedDelete::Receipt(roster) = action.shared_delete {
                use crate::replica::removal::{self, Reviewed};
                let global = item
                    .global_id
                    .as_deref()
                    .ok_or(rusqlite::Error::InvalidQuery)?;
                let digest = item
                    .revision
                    .as_str()
                    .ok_or(rusqlite::Error::InvalidQuery)?;
                match removal::delete_reviewed(
                    &tx,
                    Reviewed {
                        removal: removal.id,
                        project: removal.project,
                        computer: action.computer,
                        shared_with: roster,
                        table: &item.kind,
                        global,
                        digest,
                    },
                )? {
                    Some(true) => LocalOutcome::Deleted,
                    Some(false) => LocalOutcome::Kept,
                    None => LocalOutcome::Gone,
                }
            } else {
                delete_person_shared(&tx, removal.project, item, &mut approved_memories)?
            };
            match outcome {
                LocalOutcome::Deleted => deleted += 1,
                LocalOutcome::Kept => kept += 1,
                LocalOutcome::Gone => {}
            }
            next += 1;
            if begun.elapsed() >= BATCH_WINDOW {
                break;
            }
        }
        if !approved_memories.is_empty() {
            use crate::memory_writes::person::{purge_approved, ReviewedDelete};
            purge_approved(
                &tx,
                ReviewedDelete::from_approved_review(removal.project, &approved_memories),
            )?;
        }
        if deleted > 0 {
            release_project_side_chats(&tx, removal.project)?;
        }
        tx.execute(
            "UPDATE project_removal_groups SET next_item = ?3, deleted = deleted + ?4,
                    kept_changed = kept_changed + ?5
             WHERE removal_id = ?1 AND group_id = ?2 AND scope = ?6 AND computer = ?7",
            params![
                removal.id,
                group,
                next,
                deleted,
                kept,
                scope.as_str(),
                action.computer
            ],
        )?;
        tx.commit()?;
        Ok(true)
    })
}

pub(crate) fn release_project_side_chats(
    tx: &rusqlite::Transaction<'_>,
    project: &str,
) -> rusqlite::Result<()> {
    mc_db::side_chats::deleted(
        tx,
        &[mc_db::side_chats::Scope::Project(project)],
        crate::memory_writes::now_ms(),
    )
}

fn delete_person_shared(
    tx: &Connection,
    project: &str,
    item: &ReviewedItem,
    approved_memories: &mut Vec<i64>,
) -> rusqlite::Result<LocalOutcome> {
    use crate::replica::removal::{settled_digest, table_for_store};
    let table = table_for_store(&item.kind).ok_or(rusqlite::Error::InvalidQuery)?;
    let selection = inventory::REPLICATED
        .iter()
        .find(|(name, ..)| *name == table.name)
        .ok_or(rusqlite::Error::InvalidQuery)?
        .1;
    let global = item
        .global_id
        .as_deref()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let digest = item
        .revision
        .as_str()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let local: Option<i64> = tx
        .query_row(
            &format!(
                "SELECT id FROM {} WHERE ({selection}) AND global_id = ?2",
                table.name
            ),
            params![project, global],
            |row| row.get(0),
        )
        .optional()?;
    let Some(local) = local else {
        return Ok(LocalOutcome::Gone);
    };
    if settled_digest(tx, table.kind, local, global)?.as_deref() != Some(digest) {
        return Ok(LocalOutcome::Kept);
    }
    // Leave the ordinary delete trigger on so a shared row queues the same
    // tombstone as a permanent delete of one memory or stored answer.
    if table.kind == "memory" {
        approved_memories.push(local);
    } else {
        mc_db::shared_store::overwriting(tx, || {
            tx.execute(
                &format!("DELETE FROM {} WHERE id = ?1", table.name),
                [local],
            )?;
            mc_db::shared_store::erase(tx, global)
        })?;
    }
    Ok(LocalOutcome::Deleted)
}

fn count_added(
    db: &ContextDb,
    action: &Action<'_>,
    items: &[ReviewedItem],
) -> rusqlite::Result<usize> {
    let reviewed: HashSet<_> = items
        .iter()
        .map(|item| (item.kind.as_str(), item.id.to_string()))
        .collect();
    let conn = Connection::open_with_flags(&db.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let groups = inventory::read(
        &conn,
        None,
        action.removal.project,
        action.scope == Scope::AllComputers,
    )?;
    Ok(groups
        .iter()
        .find(|current| current.id == action.group)
        .map_or(0, |current| {
            current
                .items
                .iter()
                .filter(|item| !reviewed.contains(&(item.kind, item.id.to_string())))
                .count()
        }))
}
