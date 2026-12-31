//! Move checkpoints are separate from the knowledge and chats they describe.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use super::state::{encode, json_column, now};
use super::wire::{Left, LeftItem, Page, Report};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Key {
    pub kind: &'static str,
    pub app: String,
    pub source: String,
}

impl Key {
    pub fn new(kind: &'static str, app: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            kind,
            app: app.into(),
            source: source.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct Info {
    pub name: String,
    pub folder: Option<String>,
    pub folders: Vec<String>,
    pub messages: u64,
    pub unsupported: Option<String>,
    pub left: Vec<Left>,
    #[serde(default)]
    pub updated_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default)]
    pub eligible: bool,
    #[serde(default)]
    pub old_rows_changed: bool,
    #[serde(default)]
    pub vanished: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Ensure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ensured_folder: Option<String>,
    /// An accounting reference, never a target this move may clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switched_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_chat: Option<SwitchedChat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<super::replacement::Replacement>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ChatReceipt {
    pub source_version: String,
    pub list_id: String,
    pub session_ref: String,
    pub tag_checkpoint: u64,
    pub summaries_left_out: u64,
    pub summaries: u64,
    pub notes: u64,
    pub dismissed_notes: u64,
    pub messages: u64,
    pub tail_messages: u64,
    pub queued_drops_applied: u64,
    pub tags_left_out: u64,
    pub tags_unresolved: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_rows_mark: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Creation {
    Created,
    Existing,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Ensure {
    Started,
    Refused(String),
    Project { project: String, created: Creation },
}

#[derive(Clone, Debug)]
pub(super) struct Unit {
    pub key: Key,
    pub state: String,
    pub reason: Option<String>,
    pub mark: String,
    pub info: Info,
    pub targets: BTreeMap<String, Ensure>,
    pub target: Option<String>,
    pub receipt: Option<ChatReceipt>,
}

const COLUMNS: &str = "kind,app,source_key,state,reason,old_rows_mark,counts,coalesce(target,'{}'),target,saved_result";

fn decode(row: &Row<'_>) -> rusqlite::Result<Unit> {
    let kind = match row.get_ref(0)?.as_str()? {
        "person" => "person",
        "project" => "project",
        "chat" => "chat",
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Unit {
        key: Key::new(kind, row.get::<_, String>(1)?, row.get::<_, String>(2)?),
        state: row.get(3)?,
        reason: row.get(4)?,
        mark: row.get(5)?,
        info: json_column(row, 6)?,
        targets: if kind == "project" {
            json_column(row, 7)?
        } else {
            BTreeMap::new()
        },
        target: if kind == "chat" { row.get(8)? } else { None },
        receipt: if kind == "chat" {
            super::state::json_optional(row, 9)?
        } else {
            None
        },
    })
}

pub(super) fn all(conn: &Connection, id: &str) -> rusqlite::Result<BTreeMap<Key, Unit>> {
    conn.prepare(&format!(
        "SELECT {COLUMNS} FROM app_move_units WHERE move_id=?1"
    ))?
    .query_map([id], |row| decode(row).map(|unit| (unit.key.clone(), unit)))?
    .collect()
}

pub(super) fn next_project(conn: &Connection, id: &str) -> rusqlite::Result<Option<Unit>> {
    conn.query_row(
        &format!(
            "SELECT {COLUMNS} FROM app_move_units
          WHERE move_id=?1 AND kind IN ('person','project') AND state IN ('waiting','copying')
          ORDER BY kind,app,source_key LIMIT 1"
        ),
        [id],
        decode,
    )
    .optional()
}

pub(super) fn put(conn: &Connection, id: &str, unit: &Unit) -> rusqlite::Result<()> {
    let target = match unit.key.kind {
        "project" => Some(encode(&unit.targets)?),
        "chat" => unit.target.clone(),
        _ => None,
    };
    conn.execute(
        "INSERT INTO app_move_units
          (move_id,kind,app,source_key,target,state,reason,counts,old_rows_mark,updated_at_ms,saved_result)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT (move_id,kind,app,source_key) DO UPDATE SET
           target=excluded.target,state=excluded.state,reason=excluded.reason,
           counts=excluded.counts,old_rows_mark=excluded.old_rows_mark,updated_at_ms=excluded.updated_at_ms,
           saved_result=excluded.saved_result",
        params![id, unit.key.kind, unit.key.app, unit.key.source, target,
            unit.state, unit.reason, encode(&unit.info)?, unit.mark, now(), unit.receipt.as_ref().map(encode).transpose()?],
    )?;
    Ok(())
}

pub(super) fn next_chat(conn: &Connection, id: &str) -> rusqlite::Result<Option<Unit>> {
    conn.query_row(&format!(
        "SELECT {COLUMNS} FROM app_move_units WHERE move_id=?1 AND kind='chat' AND state IN ('waiting','copying')
          ORDER BY json_extract(counts,'$.updated_ms') DESC,app,source_key LIMIT 1"
    ), [id], decode).optional()
}

pub(super) fn chat_targets(conn: &Connection, id: &str) -> rusqlite::Result<Vec<Unit>> {
    conn.prepare(&format!("SELECT {COLUMNS} FROM app_move_units WHERE move_id=?1 AND kind='chat' AND target IS NOT NULL ORDER BY app,source_key"))?
        .query_map([id], decode)?.collect()
}

pub(super) fn closed_replacements(conn: &Connection) -> rusqlite::Result<Vec<(String, Unit)>> {
    conn.prepare(&format!(
        "SELECT {COLUMNS},move_id FROM app_move_units
        WHERE kind='chat' AND json_type(counts,'$.replacement')='object'
          AND move_id IN (SELECT move_id FROM app_moves WHERE state='switched')"
    ))?
    .query_map([], |row| Ok((row.get(10)?, decode(row)?)))?
    .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct SwitchedChat {
    pub move_id: String,
    pub target: String,
    pub old_rows_mark: String,
}

pub(super) fn switched_chats(conn: &Connection) -> rusqlite::Result<BTreeMap<Key, SwitchedChat>> {
    conn.prepare(
        "SELECT u.app,u.source_key,u.target,u.old_rows_mark,m.move_id
        FROM app_move_units u JOIN app_moves m USING (move_id)
        WHERE m.state='switched' AND u.kind='chat' AND u.state='done'
          AND u.target IS NOT NULL AND u.saved_result IS NOT NULL
         ORDER BY m.rowid",
    )?
    .query_map([], |row| {
        Ok((
            Key::new("chat", row.get::<_, String>(0)?, row.get::<_, String>(1)?),
            SwitchedChat {
                move_id: row.get(4)?,
                target: row.get(2)?,
                old_rows_mark: row.get(3)?,
            },
        ))
    })?
    .collect()
}

pub(super) fn delete(conn: &Connection, id: &str, key: &Key) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM app_move_units WHERE move_id=?1 AND kind=?2 AND app=?3 AND source_key=?4",
        params![id, key.kind, key.app, key.source],
    )?;
    Ok(())
}

pub(super) fn report(conn: &Connection, page: &Page) -> rusqlite::Result<Report> {
    type Cursor = (String, String, String, i64);
    let after: Cursor = match &page.after {
        Some(value) => serde_json::from_str(value).map_err(|_| rusqlite::Error::InvalidQuery)?,
        None => Cursor::default(),
    };
    let mut statement = conn.prepare(
        "SELECT u.kind,u.app,u.source_key,l.key,l.value,json_extract(u.counts,'$.name'),
                json_extract(u.counts,'$.folder'),json_extract(u.counts,'$.unsupported')
           FROM app_move_units u, json_each(u.counts,'$.left') l
          WHERE move_id=?1 AND (u.kind,u.app,u.source_key,l.key) > (?2,?3,?4,?5)
          ORDER BY u.kind,u.app,u.source_key,l.key LIMIT ?6",
    )?;
    let mut entries: Vec<(Cursor, LeftItem)> = statement
        .query_map(
            params![
                page.move_id,
                after.0,
                after.1,
                after.2,
                after.3,
                u32::from(page.limit) + 1
            ],
            |r| {
                let app: String = r.get(1)?;
                Ok((
                    (r.get(0)?, app.clone(), r.get(2)?, r.get(3)?),
                    LeftItem {
                        left: json_column(r, 4)?,
                        app: (!app.is_empty()).then_some(app),
                        name: r.get(5)?,
                        folder: r.get(6)?,
                        detail_code: r.get(7)?,
                    },
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let next = if entries.len() > usize::from(page.limit) {
        entries.pop();
        entries.last().map(|(key, _)| encode(key)).transpose()?
    } else {
        None
    };
    Ok(Report {
        left: entries.into_iter().map(|(_, item)| item).collect(),
        next,
    })
}
