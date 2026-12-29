//! SQLite snapshot coverage and the message index's in-process generation.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};

use crate::context_migrations::storage_names_121::{CLEANUP_DONE, DEFERRED, DEFERRED_END, SCAN};
use crate::storage_name::{StorageId, StorageName};

pub const SCANNED: &str = "scanned";

/// One generation for a single ck-mc process's index writers and readers.
/// The schema fence keeps older plugin hosts from writing the store. A local
/// move can rewrite the index independently of the in-process generation.
/// The indexer's transaction checks the local move fence before writing.
/// A paired FTS/map append cannot change which FTS rows lack a mapping.
/// Pair commits that can change that set with the reader's first SQLite
/// read, so a WAL snapshot cannot cache coverage for a different generation.
#[derive(Default)]
pub struct IndexGeneration {
    generation: std::sync::Mutex<u64>,
    legacy: std::sync::Mutex<Option<LegacyIndex>>,
    rebuilds: std::sync::Mutex<Rebuilds>,
}

#[derive(Default)]
struct Rebuilds {
    newest: u64,
    forgotten_through: u64,
    recent: VecDeque<(StorageId, u64)>,
    unmixed: VecDeque<(StorageName, u64)>,
    replaced: u64,
}

impl Rebuilds {
    fn epoch(&self, id: &StorageId) -> u64 {
        self.recent
            .iter()
            .find(|(rebuilt, _)| rebuilt == id)
            .map_or(self.forgotten_through, |(_, epoch)| *epoch)
    }
}

impl IndexGeneration {
    fn rebuilds(&self) -> std::sync::MutexGuard<'_, Rebuilds> {
        self.rebuilds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take this before a snapshot begins, and give it to
    /// [`Self::mixed_owners`] for the checks made in that snapshot.
    pub fn owners_epoch(&self) -> u64 {
        self.rebuilds().newest
    }

    /// Whether another harness's rows stand under the chat's name. `read`
    /// answers it by reading every row of the chat, which takes a quarter of
    /// a second in a chat of 400,000 messages. A guarded writer can't mix the
    /// rows of two harnesses, so a check that found none is remembered until
    /// the rows are rebuilt or replaced.
    pub fn mixed_owners(
        &self,
        name: &StorageName,
        epoch: u64,
        read: impl FnOnce() -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<bool> {
        const REMEMBERED: usize = 256;
        {
            let rebuilds = self.rebuilds();
            let rebuilt = rebuilds.epoch(name.id());
            if rebuilds
                .unmixed
                .iter()
                .any(|(unmixed, checked)| unmixed == name && *checked >= rebuilt)
            {
                return Ok(false);
            }
        }
        if read()? {
            return Ok(true);
        }
        let mut rebuilds = self.rebuilds();
        // A snapshot from before an install says nothing about the rows that
        // stand there now. A rebuild needs no check here: the epoch is kept
        // beside the name and compared with the rebuild's at the next use.
        if epoch >= rebuilds.replaced {
            rebuilds.unmixed.retain(|(unmixed, _)| unmixed != name);
            if rebuilds.unmixed.len() == REMEMBERED {
                rebuilds.unmixed.pop_front();
            }
            rebuilds.unmixed.push_back((name.clone(), epoch));
        }
        Ok(false)
    }

    /// An install can replace a chat's rows without the guard of an ordinary
    /// write. Installs are rare, so every chat is checked again, whatever
    /// name the replaced rows stood under.
    pub fn forget_owners(&self) {
        let mut rebuilds = self.rebuilds();
        rebuilds.newest += 1;
        rebuilds.replaced = rebuilds.newest;
        rebuilds.unmixed.clear();
    }

    pub fn note_rebuild(&self, id: &StorageId) {
        const RECENT_REBUILDS: usize = 256;
        let mut rebuilds = self.rebuilds();
        rebuilds.recent.retain(|(rebuilt, _)| rebuilt != id);
        if rebuilds.recent.len() == RECENT_REBUILDS {
            // A reader may still hold a check from before an evicted rebuild.
            // Give unlisted chats the latest evicted epoch, not their old one.
            rebuilds.forgotten_through =
                rebuilds.recent.pop_front().expect("full rebuild history").1;
        }
        rebuilds.newest += 1;
        let epoch = rebuilds.newest;
        rebuilds.recent.push_back((id.clone(), epoch));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn write_in_progress(&self) -> bool {
        self.generation.try_lock().is_err()
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.generation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Load the store's legacy rowids once, independently of the lock used
    /// to pair readers' generations with write commits.
    pub fn legacy_rows(&self, conn: &Connection, id: &StorageId) -> rusqlite::Result<LegacyRows> {
        if cleanup_done(conn)? {
            return Ok(LegacyRows::default());
        }
        let mut index = self
            .legacy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = match &mut *index {
            Some(index) => index,
            slot => slot.insert(LegacyIndex::read(conn)?),
        };
        Ok(index.for_chat(id))
    }

    pub fn snapshot<T>(&self, read_first: impl FnOnce() -> T) -> (u64, T) {
        let generation = self.lock();
        (*generation, read_first())
    }

    pub fn commit(
        &self,
        tx: rusqlite::Transaction<'_>,
        coverage_changed: bool,
    ) -> rusqlite::Result<()> {
        if !coverage_changed {
            return tx.commit();
        }
        let mut generation = self.lock();
        tx.commit()?;
        *generation += 1;
        Ok(())
    }
}

/// Above this many unmapped full-text rows the coverage proof gives up and
/// every session keeps the unscreened query. Finding a row's session reads
/// its stored row, and an older store can have millions of unmapped rows.
pub const UNMAPPED_LIMIT: usize = 10_000;

/// Which full-text rows of the store are missing from
/// `message_fts_rowid_map`, and whose they are, as last proven on one
/// connection. This is the TypeScript plugin's coverage check
/// (`message-fts-session-filter.ts`), which screens a session by its mapped
/// rowids only when no physical row of the store whose rowid the map lacks
/// belongs to it. The background row-map cleanup checks chat and ordinal
/// mismatches; search deliberately checks only rowids. A session that owns
/// missing rowids is screened by
/// its mapped rowids and those rows' rowids (`Reach::Partly`). The plugin
/// finds those rows with SQL `EXCEPT`, which takes about two seconds on a
/// store of two million messages; here the map's rowids are sorted and
/// merged with the row-size table's rowids, which are already in order.
///
/// A proof is reused only for snapshots from the same index generation.
/// Compute a new proof if the reader did not capture an index generation
/// when it acquired its SQLite snapshot.
#[derive(Default)]
pub struct Coverage {
    generation: Option<u64>,
    proof: Option<Proof>,
    scans: u64,
    owners: Option<(Arc<IndexGeneration>, u64)>,
}

struct Proof {
    generation: Option<u64>,
    incomplete: Incomplete,
}

enum Incomplete {
    /// The rowids the map lacks, in ascending order, by the session whose
    /// row each is.
    Sessions(HashMap<String, Arc<[i64]>>),
    /// Too many unmapped rows to prove coverage for any session.
    All,
}

impl Coverage {
    pub fn for_snapshot(&mut self, generation: u64) {
        self.generation = Some(generation);
    }

    /// Remember this snapshot's owner checks in `index`. `epoch` is its
    /// [`IndexGeneration::owners_epoch`] from before the snapshot began.
    pub fn remember_owners(&mut self, index: &Arc<IndexGeneration>, epoch: u64) {
        self.owners = Some((Arc::clone(index), epoch));
    }

    /// [`IndexGeneration::mixed_owners`], or a plain `read` for a snapshot
    /// without an index.
    pub fn mixed_owners(
        &self,
        name: &StorageName,
        read: impl FnOnce() -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<bool> {
        match &self.owners {
            Some((index, epoch)) => index.mixed_owners(name, *epoch, read),
            None => read(),
        }
    }

    /// Whether every full-text row stored under `id` has its rowid in the map.
    pub fn complete(&mut self, conn: &Connection, id: &StorageId) -> bool {
        self.unmapped(conn, id)
            .is_some_and(|rowids| rowids.is_empty())
    }

    /// The rowids of the full-text rows stored under `id` that the map
    /// lacks, in ascending order (empty when the map has them all), or `None` when no
    /// proof could be made.
    pub fn unmapped(&mut self, conn: &Connection, id: &StorageId) -> Option<Arc<[i64]>> {
        if self.generation.is_none()
            || self
                .proof
                .as_ref()
                .is_none_or(|proof| proof.generation != self.generation)
        {
            self.scans += 1;
            self.proof = unmapped_sessions(conn).ok().map(|incomplete| Proof {
                generation: self.generation,
                incomplete,
            });
        }
        match self.proof.as_ref().map(|proof| &proof.incomplete) {
            Some(Incomplete::Sessions(sessions)) => Some(
                sessions
                    .get(id.as_str())
                    .cloned()
                    .unwrap_or_else(|| Arc::from([])),
            ),
            _ => None,
        }
    }

    /// How many times the store has been scanned for unmapped rows.
    pub fn scans(&self) -> u64 {
        self.scans
    }
}

/// The full-text rows whose rowid the map lacks, by the session owning each.
fn unmapped_sessions(conn: &Connection) -> rusqlite::Result<Incomplete> {
    let _snapshot = conn
        .is_autocommit()
        .then(|| conn.unchecked_transaction())
        .transpose()?;
    let first = unscanned_start(conn)?;
    let mut missing = Vec::new();
    if let Some(first) = first {
        // The size table and the rowid index are narrow; visiting the text
        // table for every paired row would dominate a search on cold pages.
        let mut map = conn.prepare_cached(
            "SELECT fts_rowid FROM message_fts_rowid_map
            WHERE fts_rowid>=?1 ORDER BY fts_rowid",
        )?;
        let mut docsize = conn.prepare_cached(
            "SELECT id FROM message_history_fts_docsize
            WHERE id>=?1 ORDER BY id",
        )?;
        let mut mapped = map.query([first])?;
        let mut docs = docsize.query([first])?;
        let mut next = mapped.next()?.map(|row| row.get::<_, i64>(0)).transpose()?;
        while let Some(row) = docs.next()? {
            let id = row.get::<_, i64>(0)?;
            while next.is_some_and(|rowid| rowid < id) {
                next = mapped.next()?.map(|row| row.get(0)).transpose()?;
            }
            if next != Some(id) {
                if missing.len() == UNMAPPED_LIMIT {
                    return Ok(Incomplete::All);
                }
                missing.push(id);
            }
        }
    }
    let deferred = deferred_rowids(conn)?;
    if !deferred.is_empty() {
        let mut check = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM message_history_fts_docsize
            WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map WHERE fts_rowid=?1))",
        )?;
        for id in deferred {
            if first.is_some_and(|first| id >= first) {
                continue;
            }
            if check.query_row([id], |row| row.get::<_, bool>(0))? {
                if missing.len() == UNMAPPED_LIMIT {
                    return Ok(Incomplete::All);
                }
                missing.push(id);
            }
        }
    }
    if missing.is_empty() {
        return Ok(Incomplete::Sessions(HashMap::new()));
    }
    missing.sort_unstable();
    let mut owner =
        conn.prepare_cached("SELECT c0 FROM message_history_fts_content WHERE id=?1")?;
    let mut sessions: HashMap<String, Vec<i64>> = HashMap::new();
    for id in missing {
        let mut rows = owner.query([id])?;
        if let Some(row) = rows.next()? {
            if let Ok(session) = row.get_ref(0)?.as_str() {
                sessions.entry(session.to_owned()).or_default().push(id);
            }
        }
    }
    Ok(Incomplete::Sessions(
        sessions
            .into_iter()
            .map(|(session, rowids)| (session, Arc::from(rowids)))
            .collect(),
    ))
}

// FTS5's content table has the chat and message number at c0 and c1. Its
// integer primary key is the FTS rowid; the query never reads the text column.
pub const FIND_UNPAIRED: &str = "SELECT c.id, c.c0, CAST(c.c1 AS INTEGER)
    FROM message_history_fts_docsize d CROSS JOIN message_history_fts_content c
    WHERE c.id=d.id AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map m
        WHERE m.session_id=c.c0 AND m.message_ordinal=CAST(c.c1 AS INTEGER) AND m.fts_rowid=d.id)";

pub fn visit_strict_unpaired(
    conn: &Connection,
    held: bool,
    limit: i64,
    mut visit: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
) -> rusqlite::Result<i64> {
    // A move or import with a durable hold can leave a temporary hole below
    // the cursor between phases. Ordinary writers only remove holes.
    let first = if held {
        Some(i64::MIN)
    } else {
        unscanned_start(conn)?
    };
    let mut visited = 0;
    if let Some(first) = first {
        let mut tail = conn.prepare_cached(&format!(
            "{FIND_UNPAIRED} AND d.id>=?1 ORDER BY d.id LIMIT ?2"
        ))?;
        let mut rows = tail.query(params![first, limit])?;
        while let Some(row) = rows.next()? {
            visit(row)?;
            visited += 1;
        }
    }
    if !held && visited < limit {
        let mut probe = conn.prepare_cached(&format!("{FIND_UNPAIRED} AND d.id=?1"))?;
        for id in deferred_rowids(conn)? {
            if first.is_some_and(|first| id >= first) {
                continue;
            }
            let mut rows = probe.query([id])?;
            if let Some(row) = rows.next()? {
                visit(row)?;
                visited += 1;
                if visited == limit {
                    break;
                }
            }
        }
    }
    Ok(visited)
}
const STILL_UNMAPPED: &str = "rowid=?1 AND session_id=?2 AND CAST(message_ordinal AS INTEGER)=?3
    AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map
        WHERE session_id=?2 AND message_ordinal=?3 AND fts_rowid=?1)";

#[derive(Default)]
pub struct LegacyIndex(HashMap<StorageId, LegacyRows>);

impl LegacyIndex {
    /// Once the paired writers are running, a legacy row can disappear or
    /// get a map entry. A move or import can temporarily unpair more rows,
    /// but its hold stays in place until it has paired them again.
    pub fn read(conn: &Connection) -> rusqlite::Result<Self> {
        let read = conn.unchecked_transaction()?;
        let mut sessions: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        visit_strict_unpaired(&read, false, i64::MAX, |row| {
            let id = row.get::<_, i64>(0)?;
            if let (Ok(session), Some(number)) = (
                row.get_ref(1)?.as_str(),
                row.get::<_, Option<i64>>(2)?.filter(|&n| n > 0),
            ) {
                sessions
                    .entry(session.to_owned())
                    .or_default()
                    .push((number, id));
            }
            Ok(())
        })?;
        // A read snapshot publishes no index rows and should not be counted
        // by the transaction timing probes.
        read.rollback()?;
        Ok(Self(
            sessions
                .into_iter()
                .map(|(session, mut rows)| {
                    rows.sort_unstable();
                    (StorageId::stored(session), LegacyRows(rows.into()))
                })
                .collect(),
        ))
    }

    pub(crate) fn for_chat(&self, id: &StorageId) -> LegacyRows {
        self.0.get(id).cloned().unwrap_or_default()
    }
}

#[derive(Clone, Default)]
pub struct LegacyRows(Arc<[(i64, i64)]>);

impl LegacyRows {
    /// Ignore stale candidates before truncation uses the count to decide
    /// whether to queue another batch. The write still rechecks each row.
    pub fn truncation_page(
        &self,
        conn: &Connection,
        chat: &StorageId,
        from: i64,
        limit: usize,
    ) -> rusqlite::Result<Self> {
        let start = self.0.partition_point(|&(number, _)| number < from);
        if start == self.0.len() {
            return Ok(Self::default());
        }
        let mut check = conn.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM message_history_fts WHERE {STILL_UNMAPPED})"
        ))?;
        let mut rows = Vec::new();
        for &(number, id) in &self.0[start..] {
            if check.query_row(params![id, chat, number], |r| r.get::<_, bool>(0))? {
                rows.push((number, id));
                if rows.len() > limit {
                    break;
                }
            }
        }
        Ok(Self(rows.into()))
    }

    pub fn has_after(&self, through: i64) -> bool {
        self.0.last().is_some_and(|&(number, _)| number > through)
    }

    /// Delete only rows still belonging to this chat and number. A paged
    /// truncate can carry the rest into its next discovery.
    pub fn delete(
        &self,
        conn: &Connection,
        chat: &StorageId,
        from: i64,
        through: i64,
        limit: usize,
    ) -> rusqlite::Result<(bool, bool)> {
        let start = self.0.partition_point(|&(number, _)| number < from);
        let end = self.0.partition_point(|&(number, _)| number <= through);
        if start == end {
            return Ok((false, false));
        }
        let mut delete = conn.prepare_cached(&format!(
            "DELETE FROM message_history_fts WHERE {STILL_UNMAPPED}"
        ))?;
        let mut changed = false;
        for &(number, id) in self.0[start..end].iter().take(limit) {
            changed |= delete.execute(params![id, chat, number])? > 0;
        }
        Ok((end - start > limit, changed))
    }
}

pub fn cleanup_done(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key=?1)")?
        .query_row([CLEANUP_DONE], |row| row.get(0))
}

/// Rowid at which ordinary discovery must start. The cursor and deferred
/// keys must be read in the same snapshot as the rows they describe.
pub(crate) fn unscanned_start(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    Ok(match meta(conn, SCAN)?.as_deref() {
        Some(SCANNED) => None,
        last => match last.and_then(|id| id.parse::<i64>().ok()) {
            Some(id) => id.checked_add(1),
            None => Some(i64::MIN),
        },
    })
}

pub(crate) fn deferred_rowids(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached(
        "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta
         INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key>?1 AND key<?2",
    )?
    .query_map(params![DEFERRED, DEFERRED_END], |row| row.get(0))?
    .collect()
}

pub fn meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT value FROM schema_migrations_meta WHERE key=?1")?
        .query_row([key], |r| r.get(0))
        .optional()
}
