//! Durable authorization for a person's deletion of a removed project's data.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::{inventory, local, Scope};
use crate::client::RunnerClient;
use crate::context_db::ContextDb;
use crate::metadata_keys::project_leftovers::APPROVAL_PREFIX;

const VERSION: u8 = 1;

pub(crate) const GROUPS: [&str; 7] = [
    "memories_local",
    "memories_shared",
    "answers_local",
    "answers_shared",
    "chats",
    "notes",
    "records",
];

/// A successful `gone` lookup is the only evidence that permits deletion.
pub(crate) async fn project_exists(client: &impl RunnerClient, project: &str) -> Option<bool> {
    #[derive(Deserialize)]
    struct Reply {
        result: Resolution,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Resolution {
        project_id: String,
        via: String,
        gone: bool,
        unmanaged: Option<bool>,
    }
    // The registry otherwise hides personal projects. Versions that predate
    // personal projects ignore the flag and return their ordinary resolution.
    let request = cortexkit_agent_identity::Request::new(
        "resolve_project_id",
        serde_json::json!({"projectId": project, "include_unmanaged": true}),
    );
    let bytes = serde_json::to_vec(&request).ok()?;
    let identity = crate::agent_data::resolve::lookup_identity();
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.entorhinal_call(&identity, bytes),
    )
    .await
    .ok()??
    .ok()?;
    let reply: Reply = serde_json::from_slice(&answer).ok()?;
    let resolution = reply.result;
    match (resolution.via.as_str(), resolution.gone) {
        ("gone", true)
            if resolution.project_id == project && resolution.unmanaged != Some(true) =>
        {
            Some(false)
        }
        ("current", false) if resolution.project_id == project => Some(true),
        ("alias", false) if resolution.project_id.starts_with("pj-") => Some(true),
        ("unmanaged", false)
            if resolution.project_id == project && resolution.unmanaged == Some(true) =>
        {
            Some(true)
        }
        _ => None,
    }
}

pub(crate) struct Review {
    pub(crate) groups: Vec<GroupCount>,
}

pub(crate) struct GroupCount {
    pub(crate) group: String,
    pub(crate) scope: Scope,
    pub(crate) counts: Vec<(&'static str, usize)>,
}

fn reviewed(
    conn: &Connection,
    computer: &str,
    project: &str,
    digest: &str,
    groups: &[String],
    now: i64,
) -> rusqlite::Result<Result<Vec<local::ReviewedGroup>, &'static str>> {
    let Ok(mut kept) = local::reviewed_groups(conn, project, computer, digest, now)? else {
        return Ok(Err("review_expired"));
    };
    let mut selected = Vec::new();
    for group in groups {
        let Some(index) = kept.iter().position(|g| g.group == *group) else {
            return Ok(Err("review_mismatch"));
        };
        selected.push(kept.remove(index));
    }
    Ok(Ok(selected))
}

pub(crate) fn review(
    db: &ContextDb,
    computer: &str,
    project: &str,
    digest: &str,
    groups: &[String],
    now: i64,
) -> rusqlite::Result<Result<Review, &'static str>> {
    db.with_connection(|conn| {
        Ok(
            reviewed(conn, computer, project, digest, groups, now)?.map(|groups| Review {
                groups: groups.iter().map(count).collect(),
            }),
        )
    })
}

fn count(group: &local::ReviewedGroup) -> GroupCount {
    let mut counts = Vec::new();
    let mut add = |name, amount| {
        if let Some((_, count)) = counts.iter_mut().find(|(kind, _)| *kind == name) {
            *count += amount;
        } else {
            counts.push((name, amount));
        }
    };
    match group.group.as_str() {
        "notes" => add("notes", group.items.len()),
        "chats" => {
            add("chats", group.chats.len());
            for item in group.chats.iter().flat_map(|chat| &chat.items) {
                match item.kind.as_str() {
                    "compartments" | "recomp_compartments" => add("summaries", 1),
                    "session_notes" | "notes" => add("notes_in_chats", 1),
                    _ => {}
                }
            }
        }
        "records" => {
            for (table, _, key) in inventory::record_tables() {
                if let Some(key) = key {
                    add(
                        key,
                        group.items.iter().filter(|item| item.kind == table).count(),
                    );
                }
            }
        }
        _ => {
            for (table, _, key) in inventory::REPLICATED {
                let present = group.items.iter().filter(|item| item.kind == table).count();
                let primary = if group.group.starts_with("answers_") {
                    "answers"
                } else {
                    "memories"
                };
                if present != 0 || key == primary {
                    add(key, present);
                }
            }
        }
    }
    GroupCount {
        group: group.group.clone(),
        scope: group.scope,
        counts,
    }
}

fn key(request_id: &str) -> String {
    format!("{APPROVAL_PREFIX}{request_id}")
}

// A committed Entorhinal receipt ID is exactly 32 lowercase hex digits.
fn progress_id(request_id: &str) -> String {
    format!("owner:{request_id}")
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Running,
    Finished,
    ProjectExists,
}

#[derive(Clone, Serialize, Deserialize)]
struct Header {
    version: u8,
    computer: String,
    request_id: String,
    project: String,
    review_digest: String,
    groups: Vec<String>,
    fingerprint: String,
    approved_at_ms: i64,
    state: State,
    finished_at_ms: Option<i64>,
    answer: Option<cortexkit_role_user_commands::RunReply>,
}

pub(crate) struct Job {
    header: Header,
    id: String,
}

impl Job {
    pub(crate) fn state(&self) -> State {
        self.header.state
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.header.request_id
    }

    pub(crate) fn computer(&self) -> &str {
        &self.header.computer
    }

    pub(crate) fn removal(&self) -> local::Removal<'_> {
        local::Removal {
            id: &self.id,
            project: &self.header.project,
        }
    }

    pub(crate) fn answer(
        &self,
        fingerprint: &str,
    ) -> Result<Option<cortexkit_role_user_commands::RunReply>, &'static str> {
        if self.header.fingerprint != fingerprint {
            return Err("request_conflict");
        }
        Ok(self.header.answer.clone())
    }

    pub(crate) fn apply(&self, db: &ContextDb) -> rusqlite::Result<Vec<local::GroupFailure>> {
        local::apply_person(db, self.removal(), self.computer())
    }
}

fn decode(record: &str) -> rusqlite::Result<Job> {
    let header: Header = serde_json::from_str(record).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    if header.version != VERSION {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(Job {
        id: progress_id(&header.request_id),
        header,
    })
}

fn read(conn: &Connection, computer: &str, request_id: &str) -> rusqlite::Result<Option<Job>> {
    conn.query_row(
        "SELECT value FROM context_store_meta WHERE key = ?1 AND json_extract(value, '$.computer') = ?2",
        params![key(request_id), computer], |row| decode(row.get_ref(0)?.as_str()?),
    ).optional()
}

pub(crate) fn load(
    db: &ContextDb,
    computer: &str,
    request_id: &str,
) -> rusqlite::Result<Option<Job>> {
    db.with_connection(|conn| read(conn, computer, request_id))
}

pub(crate) fn unfinished(db: &ContextDb, computer: &str) -> rusqlite::Result<Vec<Job>> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT value FROM context_store_meta WHERE key GLOB ?1
                      AND json_extract(value, '$.computer') = ?2
                      AND json_extract(value, '$.state') = 'running' ORDER BY key",
        )?
        .query_map(params![format!("{APPROVAL_PREFIX}*"), computer], |row| {
            decode(row.get_ref(0)?.as_str()?)
        })?
        .collect()
    })
}

fn write(conn: &Connection, header: &Header) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO context_store_meta(key,value) VALUES (?1,?2)
                  ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![
            key(&header.request_id),
            serde_json::to_string(header).expect("approval serializes")
        ],
    )?;
    Ok(())
}

pub(crate) struct Request<'a> {
    pub(crate) computer: &'a str,
    pub(crate) id: &'a str,
    pub(crate) project: &'a str,
    pub(crate) digest: &'a str,
    pub(crate) groups: &'a [String],
    pub(crate) fingerprint: &'a str,
}

/// Commit the approval and every group's exact work together before any deletion.
pub(crate) fn approve(
    db: &ContextDb,
    request: Request<'_>,
    approval: &crate::user_commands::delete_approval::LeftoversApproval<'_>,
    now: i64,
) -> rusqlite::Result<Result<Job, &'static str>> {
    if !approval.matches(request.id, request.project, request.digest, request.groups) {
        return Ok(Err("preview_stale"));
    }
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(job) = read(&tx, request.computer, request.id)? {
            return Ok(job.answer(request.fingerprint).map(|_| job));
        }
        let groups = match reviewed(
            &tx,
            request.computer,
            request.project,
            request.digest,
            request.groups,
            now,
        )? {
            Ok(groups) => groups,
            Err(reason) => return Ok(Err(reason)),
        };
        let id = progress_id(request.id);
        let header = Header {
            version: VERSION,
            computer: request.computer.to_owned(),
            request_id: request.id.to_owned(),
            project: request.project.to_owned(),
            review_digest: request.digest.to_owned(),
            groups: request.groups.to_vec(),
            fingerprint: request.fingerprint.to_owned(),
            approved_at_ms: now,
            state: State::Running,
            finished_at_ms: None,
            answer: None,
        };
        local::stage_person(&tx, &id, request.computer, &groups)?;
        write(&tx, &header)?;
        tx.commit()?;
        Ok(Ok(Job { header, id }))
    })
}

pub(crate) struct Progress {
    pub(crate) group: String,
    pub(crate) scope: Scope,
    pub(crate) finished: bool,
    pub(crate) deleted: i64,
    pub(crate) kept_changed: i64,
}

fn progress(conn: &Connection, job: &Job) -> rusqlite::Result<Vec<Progress>> {
    let mut query = conn.prepare_cached(
        "SELECT group_id, scope, state = 'done', deleted, kept_changed
        FROM project_removal_groups WHERE removal_id = ?1 AND computer = ?2 ORDER BY group_id",
    )?;
    let rows = query.query_map(params![job.id, job.computer()], |row| {
        let scope: String = row.get(1)?;
        Ok(Progress {
            group: row.get(0)?,
            scope: if scope == "all_computers" {
                Scope::AllComputers
            } else {
                Scope::ThisComputer
            },
            finished: row.get(2)?,
            deleted: row.get(3)?,
            kept_changed: row.get(4)?,
        })
    })?;
    rows.collect()
}

pub(crate) fn progress_for(db: &ContextDb, job: &Job) -> rusqlite::Result<Vec<Progress>> {
    db.with_connection(|conn| progress(conn, job))
}

pub(super) fn status(
    conn: &Connection,
    computer: &str,
    request_id: &str,
) -> rusqlite::Result<Option<(State, Vec<Progress>)>> {
    read(conn, computer, request_id)?
        .map(|job| Ok((job.state(), progress(conn, &job)?)))
        .transpose()
}

pub(crate) fn update(
    db: &ContextDb,
    job: &mut Job,
    stop: bool,
    answer: Option<cortexkit_role_user_commands::RunReply>,
    now: i64,
) -> rusqlite::Result<Vec<String>> {
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut release = Vec::new();
        let mut header = job.header.clone();
        if header.state == State::Running {
            let rows = progress(&tx, job)?;
            if rows.len() == header.groups.len() && rows.iter().all(|row| row.finished) {
                header.state = State::Finished;
            } else if stop {
                header.state = State::ProjectExists;
                release = tx.prepare("UPDATE project_removal_chats SET state = 'kept'
                    WHERE removal_id = ?1 AND computer = ?2 AND state = 'started' RETURNING session")?
                    .query_map(params![job.id, job.computer()], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<_>>()?;
                // This review no longer authorizes unfinished work. The
                // header supplies the more specific reason to status readers.
                tx.execute("UPDATE project_removal_groups SET state = 'review_mismatch', work_json = NULL
                    WHERE removal_id = ?1 AND computer = ?2 AND state = 'deleting'", params![job.id, job.computer()])?;
            }
            if header.state != State::Running {
                header.finished_at_ms = Some(now);
            }
        }
        if header.state != job.header.state || (header.answer.is_none() && answer.is_some()) {
            if header.answer.is_none() { header.answer = answer; }
            write(&tx, &header)?;
        }
        tx.commit()?;
        job.header = header;
        Ok(release)
    })
}

pub(super) fn sweep(conn: &Connection, before: i64, limit: i64) -> rusqlite::Result<()> {
    let expired = conn
        .prepare(
            "SELECT key, value FROM context_store_meta WHERE key GLOB ?1
         AND json_extract(value, '$.finished_at_ms') <= ?2 ORDER BY key LIMIT ?3",
        )?
        .query_map(
            params![format!("{APPROVAL_PREFIX}*"), before, limit],
            |row| Ok((row.get::<_, String>(0)?, decode(row.get_ref(1)?.as_str()?)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (key, job) in expired {
        conn.execute(
            "DELETE FROM project_removal_chats WHERE removal_id = ?1 AND computer = ?2",
            params![job.id, job.computer()],
        )?;
        conn.execute(
            "DELETE FROM project_removal_groups WHERE removal_id = ?1 AND computer = ?2",
            params![job.id, job.computer()],
        )?;
        conn.execute("DELETE FROM context_store_meta WHERE key = ?1", [key])?;
    }
    Ok(())
}

pub(super) fn discard_foreign(conn: &Connection, computer: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM context_store_meta WHERE key GLOB ?1
        AND json_extract(value, '$.computer') <> ?2",
        params![format!("{APPROVAL_PREFIX}*"), computer],
    )?;
    Ok(())
}
