use rusqlite::{params, Connection, OptionalExtension};

use super::is_live;

/// The fact a memory holds, as the store's unique key counts it: its
/// level, owner, category and normalized text.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fact {
    level: String,
    owner: String,
    category: String,
    hash: String,
}

impl Fact {
    pub(crate) fn from_body(fields: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        let text = |key| fields.get(key)?.as_str().map(str::to_owned);
        Some(Self {
            level: text("level")?,
            owner: text("owner_id")?,
            category: text("category")?,
            hash: text("normalized_hash")?,
        })
    }

    pub(crate) fn change(&self) -> crate::context_db::Change {
        crate::context_db::Change::Memories {
            level: self.level.clone(),
            owner: self.owner.clone(),
        }
    }
}

pub fn fact_of(tx: &Connection, local: i64) -> rusqlite::Result<Option<Fact>> {
    tx.prepare_cached(
        "SELECT level, owner_id, category, normalized_hash FROM memories WHERE id = ?1",
    )?
    .query_row([local], |row| {
        Ok(Fact {
            level: row.get(0)?,
            owner: row.get(1)?,
            category: row.get(2)?,
            hash: row.get(3)?,
        })
    })
    .optional()
}

/// One memory holding a fact, live by its own state.
struct Holder {
    id: i64,
    /// Its global id, once a message of it was read from the stream here:
    /// `None` for a memory that only has an id given to it here, which no
    /// other computer may ever hold (one too large to send, or one never
    /// sent yet).
    global: Option<String>,
    /// Live as the row stands, not archived here for another row.
    live_here: bool,
    /// Archived here for another row, its own state kept aside.
    aside: bool,
}

/// Leave one live memory for `fact`: of the memories whose own state holds
/// it live, the one with the lowest global id; a memory never read from the
/// stream here loses to any that was. In the shared store the row's visible
/// version needs a shared slot instead: those are what other computers hold.
/// The others are archived, superseded by it, with their own
/// state kept aside to be sent and put back if the fact frees up. Every
/// computer derives the same from the ids, so nothing of it is sent.
/// Losers are archived before the survivor is made live, so the store's
/// unique key never sees two. Returns whether anything changed.
pub fn settle_fact(tx: &Connection, fact: &Fact, shared: bool) -> rusqlite::Result<bool> {
    // Each memory holding the fact: its id, its global id when the stream
    // decided its row here, its status, whether its own state is kept
    // aside, and that own status.
    type Row = (i64, Option<String>, Option<String>, bool, Option<String>);
    let rows: Vec<Row> = tx
        .prepare_cached(&format!(
            "SELECT m.id, CASE WHEN {peers} THEN m.global_id END, m.status,
                    d.local_id IS NOT NULL, d.status
               FROM memories m LEFT JOIN replica_derived d ON d.local_id = m.id
                    LEFT JOIN {versions} r ON {identity}
              WHERE m.level = ?1 AND m.owner_id = ?2 AND m.category = ?3 AND m.normalized_hash = ?4
              ORDER BY m.id",
            peers = if shared {
                "r.shared_rank IS NOT NULL AND r.private_rank IS NULL"
            } else {
                "r.seq IS NOT NULL"
            },
            versions = if shared { "shared_rows" } else { "replica_ids" },
            identity = if shared {
                "r.id = m.global_id"
            } else {
                "r.global_id = m.global_id"
            },
        ))?
        .query_map(
            params![fact.level, fact.owner, fact.category, fact.hash],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = false;
    let mut holders = Vec::new();
    for (id, global, status, aside, own_status) in rows {
        let own = if aside {
            own_status.as_deref()
        } else {
            status.as_deref()
        };
        if is_live(own) {
            holders.push(Holder {
                id,
                global,
                live_here: !aside && is_live(status.as_deref()),
                aside,
            });
        } else if aside {
            // Its own state no longer holds the fact: nothing to keep aside.
            changed |= put_back(tx, id)?;
        }
    }
    let survivor = holders
        .iter()
        .filter(|holder| holder.global.is_some())
        .min_by(|a, b| a.global.cmp(&b.global))
        .or_else(|| holders.iter().find(|holder| holder.live_here))
        .or_else(|| holders.first())
        .map(|holder| holder.id);
    let Some(survivor) = survivor else {
        return Ok(changed);
    };
    for holder in holders.iter().filter(|holder| holder.id != survivor) {
        changed |= set_aside(tx, holder.id, survivor)?;
    }
    if holders
        .iter()
        .any(|holder| holder.id == survivor && holder.aside)
    {
        changed |= put_back(tx, survivor)?;
    }
    Ok(changed)
}

/// Archive memory `id` for `survivor`, keeping its own state aside.
fn set_aside(tx: &Connection, id: i64, survivor: i64) -> rusqlite::Result<bool> {
    tx.execute(
        "INSERT INTO replica_derived (local_id, survivor, status, superseded_by)
         SELECT id, ?2, status, superseded_by_memory_id FROM memories WHERE id = ?1
         ON CONFLICT (local_id) DO UPDATE SET survivor = excluded.survivor",
        params![id, survivor],
    )?;
    let changed = tx.execute(
        "UPDATE memories SET status = 'archived', superseded_by_memory_id = ?2
          WHERE id = ?1 AND (status IS NOT 'archived' OR superseded_by_memory_id IS NOT ?2)",
        params![id, survivor],
    )?;
    Ok(changed > 0)
}

/// Give memory `id` back its own status and successor.
fn put_back(tx: &Connection, id: i64) -> rusqlite::Result<bool> {
    let changed = tx.execute(
        "UPDATE memories
            SET status = (SELECT status FROM replica_derived WHERE local_id = ?1),
                superseded_by_memory_id =
                    (SELECT superseded_by FROM replica_derived WHERE local_id = ?1)
          WHERE id = ?1 AND EXISTS (SELECT 1 FROM replica_derived WHERE local_id = ?1)",
        [id],
    )?;
    tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [id])?;
    Ok(changed > 0)
}
