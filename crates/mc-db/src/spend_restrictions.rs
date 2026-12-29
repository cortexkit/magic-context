//! Spending restrictions stay on this computer when a chat moves to another.

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::context_db::ContextDb;
use crate::metadata_keys::spend_restrictions::PREFIX;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Limit {
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub period: String,
    pub resets_at_ms: u64,
    pub room_nanos: u64,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Record {
    #[serde(flatten)]
    pub limit: Limit,
    pub asked_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Key(String);

impl Key {
    pub fn summary(harness: &str, session: &str) -> Self {
        Self::of(("summary", harness, session))
    }

    pub fn stretch(harness: &str, session: &str, index: i64) -> Self {
        Self::of(("stretch", harness, session, index))
    }

    pub fn nightly(level: &str, owner: &str, task: &str) -> Self {
        Self::of(("nightly", level, owner, task))
    }

    fn of(name: impl Serialize) -> Self {
        // A tuple frames fields without relying on what a harness or id may contain.
        let bytes = serde_json::to_vec(&name).expect("work name serializes");
        Self(format!("{PREFIX}{:x}", Sha256::digest(bytes)))
    }

    pub fn get(&self, db: &ContextDb) -> rusqlite::Result<Option<Record>> {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM context_store_meta WHERE key = ?1",
                [&self.0],
                |row| {
                    let value: String = row.get(0)?;
                    serde_json::from_str(&value).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
                },
            )
            .optional()
        })
    }

    pub fn save(&self, db: &ContextDb, record: &Record, now_ms: i64) -> rusqlite::Result<()> {
        db.with_connection(|conn| {
            let tx = conn.transaction()?;
            prune_expired(&tx, now_ms)?;
            let value = serde_json::to_string(record).expect("spending restriction serializes");
            tx.execute(
                "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                (&self.0, value),
            )?;
            tx.commit()
        })
    }

    pub fn remove(&self, db: &ContextDb) -> rusqlite::Result<()> {
        db.with_connection(|conn| self.remove_from(conn))
    }

    pub fn remove_from(&self, conn: &Connection) -> rusqlite::Result<()> {
        conn.execute("DELETE FROM context_store_meta WHERE key = ?1", [&self.0])?;
        Ok(())
    }
}

pub fn prune_expired(conn: &Connection, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM context_store_meta WHERE key GLOB ?1
         AND CASE WHEN json_valid(value) THEN json_extract(value, '$.resets_at_ms') END <= ?2",
        (format!("{PREFIX}*"), now_ms),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_restrictions_use_private_distinct_keys_and_prune_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let keys = [
            Key::summary("pi", "a:chat"),
            Key::summary("pi:a", "chat"),
            Key::summary("opencode", "a:chat"),
            Key::stretch("pi", "a:chat", 1),
            Key::stretch("pi", "a:chat", 2),
            Key::nightly("project", "a:chat", "one"),
            Key::nightly("project", "a:chat", "two"),
            Key::nightly("project", "other", "one"),
            Key::nightly("workspace", "a:chat", "one"),
        ];
        for (i, key) in keys.iter().enumerate() {
            let hash = key.0.strip_prefix(PREFIX).unwrap();
            assert_eq!(hash.len(), 64);
            assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(key.get(&db).unwrap().is_none(), "work names must not alias");
            assert!(
                crate::metadata_keys::class(&key.0) == Some(crate::metadata_keys::Class::Global)
            );
            key.save(
                &db,
                &Record {
                    limit: Limit {
                        scope: "overall".into(),
                        id: None,
                        period: "day".into(),
                        resets_at_ms: 10 + i as u64,
                        room_nanos: 1,
                    },
                    asked_at_ms: None,
                },
                1,
            )
            .unwrap();
        }
        let mut last = keys[8].get(&db).unwrap().unwrap();
        last.asked_at_ms = Some(13);
        keys[8].save(&db, &last, 13).unwrap();
        for key in &keys[..4] {
            assert!(key.get(&db).unwrap().is_none());
        }
        for key in &keys[4..] {
            assert!(key.get(&db).unwrap().is_some());
        }
        assert_eq!(keys[8].get(&db).unwrap(), Some(last));
    }
}
