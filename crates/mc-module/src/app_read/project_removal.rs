//! Project removal reads. A review keeps identities and revisions, never the
//! text it reviewed. Status reads that record without acting on a receipt.

use std::collections::BTreeMap;
use std::path::Path;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{error, invalid, object, pages, reply_bytes, string};
use crate::context_db::ContextDb;
use crate::replica::sharing::State;

mod inventory;

pub(crate) const REVIEW: &str = "project.removal_review";
pub(crate) const STATUS: &str = "project.removal_status";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const KEEP_MS: i64 = 30 * DAY_MS;
const KEEP_ERASED_MS: i64 = 90 * DAY_MS;
const SWEEP_BATCH: i64 = 32;

pub(crate) enum Request {
    Review(String),
    Status(String),
}

impl Request {
    pub(crate) fn parse(method: &str, params: &Value) -> Result<Self, Refusal> {
        let field = if method == REVIEW {
            "project_id"
        } else {
            "removal_id"
        };
        let id = string(object(params, &[field])?, field)?.to_owned();
        if method == REVIEW
            && (id.strip_prefix("pj-").is_none_or(str::is_empty)
                || !id.bytes().all(|byte| byte.is_ascii_graphic()))
        {
            return Err(invalid(field));
        }
        Ok(if method == REVIEW {
            Self::Review(id)
        } else {
            Self::Status(id)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    ThisComputer,
    AllComputers,
}

#[derive(Clone)]
pub(crate) struct Selection {
    pub group: String,
    pub scope: Scope,
}

#[derive(Clone)]
pub(crate) struct ReceiptEntry {
    pub component: String,
    pub computer: String,
    pub review_digest: String,
    pub groups: Vec<Selection>,
}

/// Input to status, independent of how receipts arrive. Until receipt reads
/// are connected, production always passes `None`.
pub(crate) type Receipt = Vec<ReceiptEntry>;

#[derive(Serialize)]
struct Item {
    kind: &'static str,
    id: Value,
    revision: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    global_id: Option<String>,
}

#[derive(Serialize)]
struct Chat {
    harness: String,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<String>,
}

struct Group {
    id: &'static str,
    scope: Scope,
    counts: BTreeMap<&'static str, usize>,
    items: Vec<Item>,
    chats: Option<Vec<Chat>>,
}

impl Group {
    fn new(id: &'static str, scope: Scope, keys: &[&'static str]) -> Self {
        Self {
            id,
            scope,
            counts: keys.iter().map(|&kind| (kind, 0)).collect(),
            items: Vec::new(),
            chats: None,
        }
    }

    fn push(&mut self, item: Item, count: Option<&'static str>) {
        if let Some(key) = count {
            *self.counts.entry(key).or_default() += 1;
        }
        self.items.push(item);
    }

    fn reply(&self, synced_through: u64) -> Value {
        let label = match self.id {
            "memories_shared" | "memories_local" => counted(
                self.counts["memories"],
                "project memory",
                "project memories",
                self.scope,
            ),
            "answers_shared" | "answers_local" => counted(
                self.counts["answers"],
                "stored answer",
                "stored answers",
                self.scope,
            ),
            "chats" => {
                let count = self.counts["chats"];
                format!(
                    "Summaries and search index of {count} {}",
                    if count == 1 { "chat" } else { "chats" }
                )
            }
            "notes" => {
                let count = self.counts["notes"];
                format!(
                    "{count} project {}",
                    if count == 1 { "note" } else { "notes" }
                )
            }
            "records" => "Nightly-task records and code index".to_owned(),
            _ => unreachable!("unknown removal review group"),
        };
        let mut reply =
            json!({"group": self.id, "scope": self.scope, "label": label, "counts": self.counts});
        if self.scope == Scope::AllComputers {
            let mut ids = self
                .items
                .iter()
                .map(|item| {
                    (
                        item.global_id.as_deref().expect("shared item global id"),
                        item.revision.as_i64().expect("shared item revision"),
                    )
                })
                .collect::<Vec<_>>();
            ids.sort_unstable();
            reply["shared_view"] = json!({"count": ids.len(), "ids_digest": digest(&ids), "synced_through": synced_through});
        }
        if let Some(chats) = &self.chats {
            reply["chats"] = json!(chats);
        }
        reply
    }
}

fn counted(count: usize, one: &str, many: &str, scope: Scope) -> String {
    let noun = if count == 1 { one } else { many };
    match scope {
        Scope::ThisComputer => format!("{count} {noun} only on this computer"),
        // The count is this computer's view of the shared rows; Desktop
        // compares `shared_view` across computers before trusting it.
        Scope::AllComputers => format!("{count} shared {noun} on this computer"),
    }
}

fn digest(value: &impl Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_jcs::to_vec(value).expect("review values are JSON"))
    )
}

pub(crate) fn review(
    db: &ContextDb,
    store: Option<&Path>,
    project_id: &str,
    computer: &str,
    sharing: State,
    now: i64,
) -> Result<Value, Refusal> {
    // An unreachable or moving hub doesn't turn an already-sent row local.
    // Desktop checks the digest and applied position to detect a stale view.
    let sharing = !matches!(sharing, State::Disabled | State::NotSetUp);
    let (review_id, synced_through, groups) = (|| {
        let mut context = Connection::open_with_flags(&db.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let context = context.transaction()?;
        let (review_id, through) = context.query_row(
            "SELECT lower(hex(randomblob(16))), stream_seq FROM replica_state WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    crate::store::read_unsigned(row, 1)?,
                ))
            },
        )?;
        let mut sessions = store
            .map(|path| Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY))
            .transpose()?;
        let sessions = sessions.as_mut().map(Connection::transaction).transpose()?;
        let groups = inventory::read(&context, sessions.as_deref(), project_id, sharing)?;
        Ok::<_, rusqlite::Error>((review_id, through, groups))
    })()
    .map_err(pages::store_error)?;
    let mut group_replies = Vec::new();
    let mut digest_groups = Vec::new();
    let mut kept_groups = Vec::new();
    for mut group in groups {
        if group.items.is_empty() && group.scope == Scope::ThisComputer {
            continue;
        }
        group
            .items
            .sort_by_cached_key(|item| (item.kind, item.id.to_string()));
        let reply = group.reply(synced_through);
        let mut digest_group = reply.clone();
        digest_group["items"] = json!(group
            .items
            .iter()
            .map(|item| json!({"kind": item.kind, "id": item.id, "revision": item.revision}))
            .collect::<Vec<_>>());
        digest_groups.push(digest_group);
        group_replies.push(reply);
        kept_groups.push(json!({"group": group.id, "scope": group.scope, "items": group.items}));
    }
    let review_digest = digest(
        &json!({"review_id": review_id, "project_id": project_id, "computer": computer, "created_at_ms": now, "groups": digest_groups}),
    );
    let expires_at = now + KEEP_MS;
    let reply = json!({"review_id": review_id, "review_digest": review_digest, "computer": computer,
        "sharing": if sharing { "on" } else { "off" }, "created_at_ms": now, "expires_at_ms": expires_at, "groups": group_replies});
    // Don't keep a review the app cannot receive.
    reply_bytes(REVIEW, reply.clone())?;
    db.with_connection(|conn| {
        let tx = conn.transaction()?;
        sweep(&tx, now)?;
        tx.execute("INSERT INTO project_removal_reviews (review_digest, project_id, expires_at_ms, groups_json) VALUES (?1, ?2, ?3, ?4)",
            params![review_digest, project_id, expires_at, Value::Array(kept_groups).to_string()])?;
        tx.commit()
    }).map_err(pages::store_error)?;
    Ok(reply)
}

pub(crate) fn status(
    db: &ContextDb,
    removal_id: &str,
    computer: &str,
    receipt: Option<Receipt>,
    now: i64,
) -> Result<Value, Refusal> {
    let receipt_state = if receipt.is_some() { "known" } else { "none" };
    let groups = db.with_connection(|conn| {
        let tx = conn.transaction()?;
        sweep(&tx, now)?;
        let mut rows = Vec::new();
        for entry in receipt.into_iter().flatten().filter(|entry| entry.component == "magic-context" && entry.computer == computer) {
            for selection in entry.groups {
                // Check membership for a live review, not just possession of
                // its digest. An expired review no longer holds any groups.
                let state = tx.query_row(
                    "SELECT CASE
                         WHEN expires_at_ms <= ?2 THEN 'review_expired'
                         WHEN EXISTS (SELECT 1 FROM json_each(groups_json)
                             WHERE json_extract(value, '$.group') = ?3 AND json_extract(value, '$.scope') = ?4)
                         THEN 'pending'
                         ELSE 'not_reviewed_here' END
                     FROM project_removal_reviews WHERE review_digest = ?1 AND expires_at_ms > ?5",
                    params![entry.review_digest, now, selection.group, json!(selection.scope).as_str(), now - KEEP_ERASED_MS],
                    |row| row.get::<_, String>(0),
                ).optional()?.unwrap_or_else(|| "not_reviewed_here".to_owned());
                rows.push(json!({"group": selection.group, "scope": selection.scope, "status": state}));
            }
        }
        tx.commit()?;
        Ok::<_, rusqlite::Error>(rows)
    }).map_err(pages::store_error)?;
    Ok(
        json!({"removal_id": removal_id, "computer": computer, "receipt": receipt_state, "groups": groups}),
    )
}

pub(crate) fn sweep(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE project_removal_reviews SET groups_json = NULL WHERE review_digest IN (
            SELECT review_digest FROM project_removal_reviews
            WHERE groups_json IS NOT NULL AND expires_at_ms <= ?1
            ORDER BY expires_at_ms, review_digest LIMIT ?2)",
        params![now, SWEEP_BATCH],
    )?;
    conn.execute(
        "DELETE FROM project_removal_reviews WHERE review_digest IN (
            SELECT review_digest FROM project_removal_reviews
            WHERE groups_json IS NULL AND expires_at_ms <= ?1
            ORDER BY expires_at_ms, review_digest LIMIT ?2)",
        params![now - KEEP_ERASED_MS, SWEEP_BATCH],
    )?;
    Ok(())
}

pub(crate) fn computer_unavailable() -> Refusal {
    error(
        "computer_unavailable",
        "Magic Context could not read this computer's id from the daemon.",
    )
}
