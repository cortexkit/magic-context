//! Join checked runner listings to the old store, and checkpoint the work.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rusqlite::{params, Connection, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::import::origins::hash_row;
use crate::import::projects::{move_folders, opencode1_chats};
use crate::import::scan::{ChatFolder, Feed, MoveListing};
use crate::legacy_projects::IMPORT_BATCH;

use super::state::{self, encode, now, Move};
use super::units::{self, Info, Key, Unit};
use super::wire::App;

#[cfg(test)]
#[path = "listing_tests.rs"]
mod tests;

pub(super) fn feeds(apps: &[App]) -> Vec<Feed> {
    apps.iter()
        .map(|app| match app {
            App::Opencode2 => Feed::Opencode2,
            App::Pi => Feed::Pi,
        })
        .collect()
}

fn waiting(key: Key, mark: String, info: Info, reason: Option<&str>) -> Unit {
    Unit {
        key,
        mark,
        info,
        targets: BTreeMap::new(),
        target: None,
        receipt: None,
        state: if reason.is_some() { "left" } else { "waiting" }.into(),
        reason: reason.map(str::to_owned),
    }
}

/// Old chat identities exist even if no current app says they do. Two
/// OpenCode generations can have rows for the same chat in the old store.
pub(super) const OLD_CHATS: &str = "
    SELECT CASE harness WHEN 'opencode' THEN 'opencode2' ELSE harness END AS app, session_id
      FROM (
           SELECT harness,session_id FROM session_meta
           UNION SELECT harness,session_id FROM session_projects
           UNION SELECT harness,session_id FROM compartments
           UNION SELECT harness,session_id FROM notes WHERE type='session' AND session_id IS NOT NULL
           UNION SELECT harness,session_id FROM tags
           UNION SELECT harness,session_id FROM pending_ops
           UNION SELECT harness,session_id FROM message_history_source)
      WHERE session_id IS NOT NULL AND session_id <> ''
      GROUP BY app, session_id";

pub(super) fn plan(
    old: &Connection,
    listing: &MoveListing,
    #[cfg(test)] trust_listed_folders: bool,
) -> rusqlite::Result<Vec<Unit>> {
    let project_keys = old
        .prepare(
            "SELECT owner_id FROM memories WHERE level='project'
         UNION SELECT COALESCE(project_path, '') FROM notes WHERE type IS NOT 'session'
         UNION SELECT project_path FROM primers ORDER BY 1",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let legacy_places = listing
        .opencode_file
        .as_deref()
        .map(opencode1_chats)
        .unwrap_or_default();
    let mut folders = move_folders(
        old,
        project_keys.iter().map(String::as_str),
        listing
            .chats()
            .map(|chat| chat.place)
            .chain(
                legacy_places
                    .iter()
                    .map(|(session, folder, updated)| ChatFolder {
                        harness: "opencode2",
                        session,
                        folder,
                        updated_ms: *updated,
                    }),
            ),
        #[cfg(test)]
        trust_listed_folders,
    )?;
    let mut planned = vec![waiting(
        Key::new("person", "", ""),
        mark(
            old,
            "SELECT * FROM app_move_old_user_memories WHERE ?1='' ORDER BY id",
            "",
        )?,
        Info {
            name: "Your memories".into(),
            ..Info::default()
        },
        None,
    )];
    for (key, folders) in &mut folders {
        let project = Key::new("project", "", key.as_str());
        let folders = std::mem::take(folders);
        let digest = project_mark(old, key, &folders)?;
        let reason = if key.is_empty() {
            Some("no_project")
        } else if folders.is_empty() {
            Some("folder_not_found")
        } else {
            None
        };
        planned.push(waiting(
            project,
            digest,
            Info {
                name: key.clone(),
                folder: folders.first().cloned(),
                folders,
                ..Info::default()
            },
            reason,
        ));
    }

    let listed: HashMap<_, _> = listing
        .chats()
        .map(|chat| ((chat.place.harness, chat.place.session), chat))
        .collect();
    let v1 = listing.opencode1_sessions();
    let mut statement = old.prepare(&format!(
        "SELECT app,session_id,
                EXISTS(SELECT 1 FROM session_meta m WHERE m.session_id=s.session_id AND m.is_subagent<>0
                 AND (CASE m.harness WHEN 'opencode' THEN 'opencode2' ELSE m.harness END)=s.app)
           FROM ({OLD_CHATS}) s ORDER BY app,session_id"
    ))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let app: String = row.get(0)?;
        let session: String = row.get(1)?;
        let chat = listed.get(&(app.as_str(), session.as_str()));
        let v1_only = app == "opencode2" && chat.is_none() && v1.contains(&session);
        let reason = if row.get::<_, bool>(2)? || chat.is_some_and(|chat| chat.subagent) {
            Some("subagent")
        } else if app == "omp" || v1_only {
            Some("other_app")
        } else if chat.is_some_and(|chat| chat.unsupported.is_some()) {
            Some("cannot_read")
        } else if chat.is_none() {
            Some("not_in_app")
        } else {
            None
        };
        let folder = chat
            .map(|c| c.place.folder.to_owned())
            .filter(|p| !p.is_empty())
            .or_else(|| {
                legacy_places
                    .iter()
                    .find(|(id, _, _)| app == "opencode2" && id == &session)
                    .map(|p| p.1.clone())
            });
        let info = Info {
            name: chat.and_then(|c| c.title).unwrap_or(&session).to_owned(),
            folder,
            messages: chat.map_or(0, |c| c.messages),
            unsupported: chat.and_then(|c| c.unsupported).map(str::to_owned),
            updated_ms: chat.map_or(0, |c| c.place.updated_ms),
            location: chat.and_then(|c| c.location).map(str::to_owned),
            eligible: reason.is_none(),
            ..Info::default()
        };
        let stamp = chat_mark(old, &app, &session)?;
        planned.push(waiting(Key::new("chat", app, session), stamp, info, reason));
    }
    Ok(planned)
}

fn mark(conn: &Connection, sql: &str, arg: &str) -> rusqlite::Result<String> {
    let mut digest = Sha256::new();
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query([arg])?;
    while let Some(row) = rows.next()? {
        digest.update([0xff]);
        hash_row(&mut digest, row)?;
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn project_mark(conn: &Connection, key: &str, folders: &[String]) -> rusqlite::Result<String> {
    let stamps = [
        mark(conn, "SELECT id,revision,status,expires_at,updated_at,content FROM memories WHERE level='project' AND owner_id=?1 ORDER BY id", key)?,
        mark(conn, "SELECT id,updated_at,status,content FROM notes WHERE COALESCE(project_path,'')=?1 AND type IS NOT 'session' ORDER BY id", key)?,
        mark(conn, "SELECT id,updated_at,status,question,answer FROM primers WHERE project_path=?1 ORDER BY id", key)?,
        mark(conn, "SELECT sha,indexed_at FROM git_commits WHERE project_path=?1 ORDER BY sha", key)?,
    ];
    Ok(serde_json::json!([stamps, folders]).to_string())
}

fn chat_mark(conn: &Connection, app: &str, session: &str) -> rusqlite::Result<String> {
    let mut digest = Sha256::new();
    let harness = "AND (harness=?2 OR (?2='opencode2' AND harness='opencode'))";
    // Include copied rows even when they are updated in place.
    // Do not hash identities that an older schema randomly assigns while its
    // private snapshot is upgraded; those do not enter the copy.
    // Source rows track search text edits; FTS text without a source row is a
    // derived leftover and does not start another copy.
    for (table, columns, scoped, extra, order) in [
        ("compartments", "*", true, "", "id"),
        ("compartment_events", "*", true, "", "id"),
        ("compartment_chunk_embeddings", "*", true, "", "id"),
        ("compartment_score_revisions", "*", false, "", "id"),
        ("compartment_score_selections", "*", false, "", "sequence"),
        ("compartment_history_versions", "version,rewrite_version,seeded", false, "", "session_id"),
        ("tags", "*", false, "", "id"),
        ("pending_ops", "*", true, "", "id"),
        ("session_meta", "harness,is_subagent", false, "", "harness"),
        ("session_meta_chunks", "*", false, "", "column_name,chunk"),
        ("notes", "id,harness,anchor_ordinal,anchor_block_id,status,content,surface_condition,created_at,updated_at,last_checked_at,
          ready_at,ready_reason,compiled_provider,compiled_config,compiled_at,compile_status,
          compiled_check,manifest_json,check_hash,check_cron,check_version,check_status,check_failure_count,
          check_network_failure_count,check_quarantined_until,check_next_due_at,check_compiled_at,
          check_false_since_at,check_last_liveness_at,policy_version", true, "AND type='session'", "id"),
        ("message_history_source", "*", false, "", "harness,message_ordinal,message_id"),
        ("message_history_index", "*", true, "", "harness"),
        ("message_fts_rowid_map", "*", false, "", "message_ordinal,fts_rowid"),
    ] {
        let scope = if scoped { harness } else { "AND ?2 IS NOT NULL" };
        let sql = format!(
            "SELECT {columns} FROM {table} WHERE session_id=?1 {scope} {extra} ORDER BY {order}"
        );
        digest.update(table.as_bytes());
        let mut statement = conn.prepare_cached(&sql)?;
        let mut rows = statement.query(params![session, app])?;
        while let Some(row) = rows.next()? {
            digest.update([0xff]);
            hash_row(&mut digest, row)?;
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) fn reconcile(path: &Path, record: &Move, planned: Vec<Unit>) -> rusqlite::Result<()> {
    let read = state::read(path)?;
    let mut prior = units::all(&read, &record.id)?;
    let switched = units::switched_chats(&read)?;
    let mut changed = Vec::new();
    let mut replaced_projects = Vec::new();
    for mut unit in planned {
        let old = prior.remove(&unit.key);
        if let Some(previous) = switched.get(&unit.key) {
            unit.info.earlier_chat = Some(previous.clone());
            // Even when the runner no longer lists it, an earlier copy may
            // have been opened. The chat worker checks before clearing rows.
            unit.state = "waiting".into();
        }
        if let Some(old) = old {
            if unit.key.kind == "chat" {
                let same_rows = old.mark == unit.mark;
                if same_rows
                    && old.info.updated_ms == unit.info.updated_ms
                    && old.info.folder == unit.info.folder
                    && old.info.location == unit.info.location
                    && (old.reason == unit.reason || (old.info.eligible && unit.info.eligible))
                    && !old.info.vanished
                {
                    continue;
                }
                unit.target = old.target.filter(|target| target != &unit.key.source);
                unit.receipt = old.receipt;
                unit.info.replacement = old.info.replacement;
                unit.info.old_rows_changed = !same_rows
                    || old.info.old_rows_changed
                    || old.info.location != unit.info.location;
                if old.info.folder == unit.info.folder {
                    unit.info.project = old.info.project;
                    unit.info.ensured_folder = old.info.ensured_folder;
                }
                if unit.target.is_some() {
                    // Keep the old ownership and version until the worker has
                    // checked the replacement; an unchanged reply needs no write.
                    unit.state = if old.state == "copying" {
                        "copying"
                    } else {
                        "waiting"
                    }
                    .into();
                }
                changed.push(unit);
                continue;
            }
            if old.mark == unit.mark {
                continue;
            }
            replaced_projects.push(unit.key.clone());
            // The previously confirmed project-creation results still apply to these ids.
            unit.targets = old.targets;
        }
        changed.push(unit);
    }
    prior.retain(|_, unit| {
        if unit.key.kind != "chat" || unit.target.is_none() {
            return true;
        }
        if unit.info.vanished && unit.state == "left" {
            // The chat is still absent. The previous comparison settled its
            // rows and retained the outcome for give-up.
            return false;
        }
        let mut unit = unit.clone();
        unit.info.vanished = true;
        unit.info.eligible = false;
        unit.reason = Some("not_in_app".into());
        unit.state = "waiting".into();
        changed.push(unit);
        false
    });
    if !changed.is_empty() || !prior.is_empty() {
        // Save the comparison result before replacing any units. Replaying a
        // partially applied listing can find fewer differences after restart.
        state::work_writer(path)?.execute(
            "UPDATE app_moves SET totals=json_set(totals,'$.clean_look',json('false'))
             WHERE move_id=?1 AND state='running' AND step='listing'",
            [&record.id],
        )?;
    }
    for replaced in &replaced_projects {
        super::cleanup::remove_scope(path, &record.id, Some(replaced))?;
    }
    for vanished in prior.keys() {
        super::cleanup::remove_scope(path, &record.id, Some(vanished))?;
    }
    let mut conn = state::work_writer(path)?;
    for batch in changed.chunks(IMPORT_BATCH) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for unit in batch {
            units::put(&tx, &record.id, unit)?;
        }
        tx.commit()?;
    }
    for batch in prior.into_keys().collect::<Vec<_>>().chunks(IMPORT_BATCH) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for key in batch {
            units::delete(&tx, &record.id, key)?;
        }
        tx.commit()?;
    }
    let mut current =
        state::load(&conn, &record.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    current.totals.listed = true;
    conn.execute(
        "UPDATE app_moves SET step='projects',totals=?2,updated_at_ms=?3
         WHERE move_id=?1 AND state='running' AND step='listing'",
        params![record.id, encode(&current.totals)?, now()],
    )?;
    Ok(())
}
