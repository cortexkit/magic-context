use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;

use super::{cleanup_done, data_version, CLEANUP_DONE, FIND_UNPAIRED};
use crate::search::messages::IndexGeneration;
use crate::storage_name::{chat_stored_at, StorageId};
use mc_db::closed_chats::{closed_chat, unfinished_plans};

use crate::context_db::message_index::{meta, SCANNED};
pub use crate::context_migrations::storage_names_121::{DEFERRED, DEFERRED_END, RETRY, SCAN};
pub use crate::metadata_keys::row_map_cleanup::REVISION;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{Connection, IndexGeneration};

    pub const PAGE: usize = super::PAGE;
    pub const FIND_MISSING: &str = super::FIND_MISSING;
    pub const FTS_OWNER: &str = super::FTS_OWNER;
    pub const DUPLICATE_NUMBER: &str = super::DUPLICATE_NUMBER;

    type BeforeApply = Box<dyn FnOnce(&Connection)>;
    thread_local! {
        static BEFORE_APPLY: std::cell::RefCell<Option<BeforeApply>> = const { std::cell::RefCell::new(None) };
    }

    pub fn before_next_apply(hook: BeforeApply) {
        BEFORE_APPLY.with_borrow_mut(|next| *next = Some(hook));
    }

    pub(super) fn before_apply(conn: &Connection) {
        if let Some(hook) = BEFORE_APPLY.with_borrow_mut(Option::take) {
            hook(conn);
        }
    }

    pub fn batch(
        conn: &mut Connection,
        generation: &IndexGeneration,
        limit: usize,
    ) -> rusqlite::Result<bool> {
        super::batch(conn, generation, limit)
    }

    pub fn run_round(
        conn: &mut Connection,
        generation: &IndexGeneration,
    ) -> rusqlite::Result<bool> {
        super::run_round(conn, generation)
    }

    pub fn deferred_key(rowid: i64) -> String {
        super::deferred_key(rowid)
    }

    pub fn write_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
        super::write_meta(conn, key, value)
    }

    pub fn remove_meta(conn: &Connection, key: &str) -> rusqlite::Result<()> {
        super::remove_meta(conn, key)
    }
}
const PAGE: usize = 32;
// Cover the ordinary store in one round without making upkeep unbounded.
const PAGES_PER_ROUND: usize = 160;
const WALK_ROWS: i64 = 20_000;
const VALIDATION_ATTEMPTS: usize = 4;
const WRITE_WINDOW: Duration = Duration::from_millis(20);

const WALK_END: &str = "SELECT MAX(id) FROM (
    SELECT id FROM message_history_fts_docsize WHERE id>=?1 ORDER BY id LIMIT ?2)";
const FIND_MISSING: &str = " AND d.id BETWEEN ?1 AND ?2 ORDER BY d.id LIMIT ?3";
const FTS_OWNER: &str =
    "SELECT f.session_id, f.message_id, CAST(f.message_ordinal AS INTEGER) FROM message_history_fts f
    WHERE f.rowid=?1 AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map m
        WHERE m.session_id=f.session_id AND m.message_ordinal=CAST(f.message_ordinal AS INTEGER) AND m.fts_rowid=f.rowid)";
const DUPLICATE_NUMBER: &str = "SELECT EXISTS(SELECT 1 FROM message_fts_rowid_map m
    CROSS JOIN message_history_fts f WHERE m.session_id=?1 AND m.message_ordinal=?2
      AND f.rowid=m.fts_rowid AND f.session_id=?1 AND CAST(f.message_ordinal AS INTEGER)=?2)";
const DUPLICATE_ID: &str = "SELECT EXISTS(SELECT 1 FROM message_history_source s
    CROSS JOIN message_fts_rowid_map m CROSS JOIN message_history_fts f
    WHERE s.session_id=?1 AND s.message_id=?2 AND m.session_id=?1 AND m.message_ordinal=s.message_ordinal
      AND f.rowid=m.fts_rowid AND f.session_id=?1 AND CAST(f.message_ordinal AS INTEGER)=m.message_ordinal
      AND f.message_id=?2 AND f.content=(SELECT content FROM message_history_fts WHERE rowid=?3))";

/// Short commits advance a durable cursor. Running operations have their own
/// retry keys, so a single held chat cannot restart the store-wide walk.
pub fn run(path: &Path, generation: &IndexGeneration) -> Result<bool, String> {
    let db = crate::context_db::ContextDb::open_background(path)?;
    db.with_connection(|conn| run_round(conn, generation))
        .map_err(|error| error.to_string())
}

fn run_round(conn: &mut Connection, generation: &IndexGeneration) -> rusqlite::Result<bool> {
    for _ in 0..PAGES_PER_ROUND {
        if !batch(conn, generation, PAGE)? {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    cleanup_done(conn)
}

pub fn revision(conn: &Connection) -> rusqlite::Result<i64> {
    conn.prepare_cached("SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key=?1")?
        .query_row([REVISION], |r| r.get(0))
        .optional()
        .map(|value| value.unwrap_or(0))
}

fn write_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)
        ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}

fn remove_meta(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM schema_migrations_meta WHERE key=?1")?
        .execute([key])?;
    Ok(())
}

fn deferred_key(rowid: i64) -> String {
    format!("{DEFERRED}{rowid}")
}

#[derive(PartialEq, Eq)]
struct Cursor {
    scan: Option<String>,
    retry: Option<String>,
}

#[derive(Default)]
struct Page {
    ids: Vec<i64>,
    // The highest rowid examined, even if the whole interval was mapped.
    through: Option<i64>,
}

impl Cursor {
    fn read(conn: &Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            scan: meta(conn, SCAN)?,
            retry: meta(conn, RETRY)?,
        })
    }

    fn scanning(&self) -> bool {
        self.scan.as_deref() != Some(SCANNED)
    }

    fn next_page(&self, conn: &Connection, size: usize) -> rusqlite::Result<Page> {
        let size = mc_base::storage_values::bind_unsigned(size)?;
        if self.scanning() {
            let first = self
                .scan
                .as_deref()
                .and_then(|value| value.parse::<i64>().ok());
            // When the highest SQLite rowid was scanned, no later row exists.
            if first == Some(i64::MAX) {
                return Ok(Page::default());
            }
            let first = first.map_or(i64::MIN, |last| last + 1);
            let Some(end) = conn
                .prepare_cached(WALK_END)?
                .query_row(params![first, WALK_ROWS], |r| r.get::<_, Option<i64>>(0))?
            else {
                return Ok(Page::default());
            };
            let ids: Vec<i64> = conn
                .prepare_cached(&format!("{FIND_UNPAIRED}{FIND_MISSING}"))?
                .query_map(params![first, end, size], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let through = if ids.len() as i64 == size {
                ids.last().copied()
            } else {
                Some(end)
            };
            return Ok(Page { ids, through });
        }
        let ids = conn
            .prepare_cached(
                "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta
            WHERE key>?1 AND key<?2 ORDER BY key LIMIT ?3",
            )?
            .query_map(
                params![
                    self.retry.as_deref().unwrap_or(DEFERRED),
                    DEFERRED_END,
                    size
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        Ok(Page { ids, through: None })
    }
}

type Owner = (Option<String>, Option<String>, Option<i64>);

fn owner(conn: &Connection, rowid: i64) -> rusqlite::Result<Option<Owner>> {
    conn.prepare_cached(FTS_OWNER)?
        .query_row([rowid], |r| {
            let session = r
                .get_ref(0)?
                .as_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mid = r.get_ref(1)?.as_str().ok().map(str::to_owned);
            let ordinal = r.get::<_, Option<i64>>(2)?.filter(|&n| n > 0);
            Ok((session, mid, ordinal))
        })
        .optional()
}

fn duplicate(
    conn: &Connection,
    rowid: i64,
    session: &str,
    number: i64,
    mid: Option<&str>,
) -> rusqlite::Result<bool> {
    if conn
        .prepare_cached(DUPLICATE_NUMBER)?
        .query_row(params![session, number], |r| r.get::<_, bool>(0))?
    {
        return Ok(true);
    }
    match mid.filter(|mid| !mid.is_empty()) {
        Some(mid) => conn
            .prepare_cached(DUPLICATE_ID)?
            .query_row(params![session, mid, rowid], |r| r.get(0)),
        None => Ok(false),
    }
}

fn batch(
    conn: &mut Connection,
    generation: &IndexGeneration,
    size: usize,
) -> rusqlite::Result<bool> {
    let read = conn.transaction()?;
    if cleanup_done(&read)? {
        return Ok(false);
    }
    let cursor = Cursor::read(&read)?;
    let page = cursor.next_page(&read, size)?;
    read.rollback()?;

    // The walk is only a list of rowids to check. A commit during it does
    // not invalidate that list; only the decisions in the next read need
    // validation before being written.
    let mut limit = page.ids.len().max(1);
    let mut retries = VALIDATION_ATTEMPTS;
    loop {
        if let Some(more) = apply_page(conn, generation, &cursor, &page, limit)? {
            return Ok(more);
        }
        // Reduce the time another writer has to invalidate the snapshot.
        if limit > 1 {
            limit /= 2;
        } else {
            retries -= 1;
            if retries == 0 {
                return Ok(false);
            }
        }
    }
}

fn apply_page(
    conn: &mut Connection,
    generation: &IndexGeneration,
    cursor: &Cursor,
    page: &Page,
    limit: usize,
) -> rusqlite::Result<Option<bool>> {
    let ids = &page.ids[..page.ids.len().min(limit)];
    let decisions = if ids.is_empty() {
        None
    } else {
        let version = data_version(conn)?;
        let read = conn.transaction()?;
        let mut fences = MoveFences::read(&read, ids)?;
        // Both duplicate probes start at an exact key. Read the bodies only
        // when a source id and its map entry point to a candidate duplicate.
        let mut duplicates = BTreeSet::new();
        for &rowid in ids {
            if let Some((Some(session), mid, Some(number))) = owner(&read, rowid)? {
                if fences.state(&read, &session)? == MoveState::Local
                    && duplicate(&read, rowid, &session, number, mid.as_deref())?
                {
                    duplicates.insert(rowid);
                }
            }
        }
        // Read the holds again after taking the writer, never reuse them.
        fences.states.clear();
        read.rollback()?;
        Some((version, fences, duplicates))
    };

    #[cfg(any(test, feature = "test-support"))]
    test_support::before_apply(conn);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if cleanup_done(&tx)? || *cursor != Cursor::read(&tx)? {
        return Ok(Some(false));
    }
    let Some((version, mut fences, duplicates)) = decisions else {
        if let Some(last) = page.through {
            write_meta(&tx, SCAN, &last.to_string())?;
            tx.commit()?;
            return Ok(Some(true));
        }
        if cursor.scanning() {
            write_meta(&tx, SCAN, SCANNED)?;
        } else {
            remove_meta(&tx, RETRY)?;
        }
        // Operations that temporarily unpair rows below the cursor restore
        // the pairing themselves before releasing their hold. Only legacy
        // rows actually deferred by the walk need to be revisited.
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key>?1 AND key<?2)",
            params![DEFERRED, DEFERRED_END],
            |r| r.get(0),
        )?;
        if !pending {
            // Unlike the plugin store, this store has no independent map
            // backfill worker. The completed walk proves the backfill here.
            tx.execute(
                "INSERT INTO message_fts_rowid_map_backfill_state(id,completed) VALUES (1,1)
                ON CONFLICT(id) DO UPDATE SET completed=1 WHERE completed=0",
                [],
            )?;
            write_meta(&tx, CLEANUP_DONE, "1")?;
            remove_meta(&tx, SCAN)?;
        }
        tx.commit()?;
        return Ok(Some(false));
    };
    if version != data_version(&tx)? {
        return Ok(None);
    }
    let started = Instant::now();
    let mut changed = false;
    let mut last = ids[0];
    for &rowid in ids {
        let repaired = repair(&tx, &mut fences, rowid, duplicates.contains(&rowid))?;
        let key = deferred_key(rowid);
        match repaired {
            Repair::Changed => changed = true,
            Repair::Gone => (),
            Repair::Defer => write_meta(&tx, &key, &rowid.to_string())?,
        }
        if !cursor.scanning() && repaired != Repair::Defer {
            remove_meta(&tx, &key)?;
        }
        last = rowid;
        if started.elapsed() >= WRITE_WINDOW {
            break;
        }
    }
    if cursor.scanning() {
        if Some(&last) == page.ids.last() {
            last = page.through.unwrap_or(last);
        }
        write_meta(&tx, SCAN, &last.to_string())?;
    } else {
        write_meta(&tx, RETRY, &deferred_key(last))?;
    }
    if changed {
        let next = revision(&tx)? + 1;
        write_meta(&tx, REVISION, &next.to_string())?;
    }
    generation.commit(tx, changed)?;
    Ok(Some(true))
}

#[derive(PartialEq, Eq)]
enum Repair {
    Changed,
    Gone,
    Defer,
}

fn repair(
    conn: &Connection,
    fences: &mut MoveFences,
    rowid: i64,
    duplicate: bool,
) -> rusqlite::Result<Repair> {
    let Some((session, mid, ordinal)) = owner(conn, rowid)? else {
        return Ok(Repair::Gone);
    };
    let Some(session) = session else {
        return Ok(Repair::Gone);
    };
    let state = fences.state(conn, &session)?;
    let keep_number = match (state, ordinal) {
        (MoveState::Held, _) => return Ok(Repair::Defer),
        // Earlier repairs in this same transaction can have mapped a
        // previously unmapped sibling for this message.
        (MoveState::Local, Some(ordinal))
            if !duplicate
                && !fences
                    .added
                    .contains(conn, &session, ordinal, mid.as_deref(), rowid)? =>
        {
            Some(ordinal)
        }
        _ => None,
    };
    if let Some(ordinal) = keep_number {
        // A conflicting pointer can only be stale: a live row would have
        // matched the duplicate check. Do not invent a timestamp for old text.
        conn.prepare_cached(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
            VALUES (?1,?2,?3) ON CONFLICT(session_id,message_ordinal) DO UPDATE SET
                fts_rowid=excluded.fts_rowid, message_time_ms=NULL",
        )?
        .execute(params![session, ordinal, rowid])?;
        fences.added.record(session, ordinal, mid, rowid);
    } else if state == MoveState::Retired {
        crate::search::retired_text::delete_retired_text(conn, rowid, &StorageId::stored(session))?;
    } else {
        conn.prepare_cached("DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2")?
            .execute(params![rowid, session])?;
    }
    Ok(Repair::Changed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MoveState {
    Local,
    Away,
    Retired,
    Held,
}

struct MoveFences {
    keys: BTreeMap<String, Vec<(String, String)>>,
    states: BTreeMap<String, MoveState>,
    added: Added,
}

#[derive(Default)]
struct Added {
    numbers: BTreeSet<(String, i64)>,
    ids: BTreeMap<(String, String), Vec<i64>>,
}

impl Added {
    fn contains(
        &self,
        conn: &Connection,
        session: &str,
        number: i64,
        mid: Option<&str>,
        rowid: i64,
    ) -> rusqlite::Result<bool> {
        if self.numbers.contains(&(session.to_owned(), number)) {
            return Ok(true);
        }
        let Some(siblings) =
            mid.and_then(|mid| self.ids.get(&(session.to_owned(), mid.to_owned())))
        else {
            return Ok(false);
        };
        let mut equal = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM message_history_fts WHERE rowid=?1
            AND content=(SELECT content FROM message_history_fts WHERE rowid=?2))",
        )?;
        for sibling in siblings {
            if equal.query_row(params![sibling, rowid], |r| r.get::<_, bool>(0))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn record(&mut self, session: String, number: i64, mid: Option<String>, rowid: i64) {
        self.numbers.insert((session.clone(), number));
        if let Some(mid) = mid.filter(|mid| !mid.is_empty()) {
            self.ids.entry((session, mid)).or_default().push(rowid);
        }
    }
}

impl MoveFences {
    fn read(conn: &Connection, rowids: &[i64]) -> rusqlite::Result<Self> {
        use mc_db::metadata_keys::move_in::FENCE_PREFIX;

        let mut keys = BTreeMap::new();
        for &rowid in rowids {
            if let Some((Some(session), _, _)) = owner(conn, rowid)? {
                keys.entry(session).or_insert_with(Vec::new);
            }
        }
        // The FTS row has no harness, and a vacated name can lack other
        // owner metadata. Collect possible fence keys off-lock and read
        // the actual holds again inside the validated transaction.
        if !keys.is_empty() {
            let end = format!("{};", FENCE_PREFIX.trim_end_matches(':'));
            let mut query = conn.prepare_cached(
                "SELECT key FROM schema_migrations_meta WHERE key>=?1 AND key<?2",
            )?;
            for key in query.query_map(params![FENCE_PREFIX, end], |r| r.get::<_, String>(0))? {
                let key = key?;
                if let Some((harness, session)) = key
                    .strip_prefix(FENCE_PREFIX)
                    .and_then(|name| name.split_once(':'))
                {
                    if let Some(found) = keys.get_mut(session) {
                        found.push((harness.to_owned(), key));
                    }
                }
            }
        }
        Ok(Self {
            keys,
            states: BTreeMap::new(),
            added: Added::default(),
        })
    }

    fn state(&mut self, conn: &Connection, session: &str) -> rusqlite::Result<MoveState> {
        if let Some(&state) = self.states.get(session) {
            return Ok(state);
        }
        let mut state = self.read_state(conn, session)?;
        // The rows can belong to a chat that goes by another name now. The
        // name they carry was left behind, so a move or a retire recorded for
        // it says nothing about them, except that work still going on under
        // it holds them.
        if state != MoveState::Held {
            if let Some((harness, chat)) =
                chat_stored_at(conn, &StorageId::stored(session.to_owned()))?
            {
                let fence = mc_db::metadata_keys::move_in::fence_key(&harness, &chat);
                state = Self {
                    keys: BTreeMap::from([(chat.clone(), vec![(harness, fence)])]),
                    states: BTreeMap::new(),
                    added: Added::default(),
                }
                .read_state(conn, &chat)?;
            }
        }
        self.states.insert(session.to_owned(), state);
        Ok(state)
    }

    fn read_state(&self, conn: &Connection, session: &str) -> rusqlite::Result<MoveState> {
        let keys = self
            .keys
            .get(session)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let importing = mc_db::import_holds::search_import_holds(conn, session, true)?;
        let deleting: bool = conn
            .prepare_cached(
                "SELECT
            EXISTS(SELECT 1 FROM retire_chats WHERE session=?1 AND state='deleting') OR
            EXISTS(SELECT 1 FROM project_removal_chats WHERE session=?1 AND state='started')",
            )?
            .query_row([session], |r| r.get(0))?;
        if importing || deleting || !unfinished_plans(conn, session)?.is_empty() {
            return Ok(MoveState::Held);
        }
        if closed_chat(conn, session)? {
            return Ok(MoveState::Retired);
        }
        let mut away = BTreeSet::new();
        let mut ambiguous = false;
        let mut local = false;
        for (harness, key) in keys {
            let Some(raw) = meta(conn, key)? else {
                continue;
            };
            let record: Value = serde_json::from_str(&raw).unwrap_or_default();
            match record["state"].as_str() {
                Some("moving" | "prepared" | "relocating") => return Ok(MoveState::Held),
                Some("moved")
                    if record["session"] == session && record["harness"] == harness.as_str() =>
                {
                    local = true
                }
                Some("moved")
                    if record["version"] == 3
                        && record["source_runner_entries"] == true
                        && record["source_session"] == session
                        && record["source_harness"] == harness.as_str()
                        && record["session"].as_str().is_some_and(|s| !s.is_empty())
                        && record["harness"].as_str().is_some_and(|h| !h.is_empty())
                        && (record["session"] != session
                            || keys
                                .iter()
                                .any(|(target, _)| record["harness"] == target.as_str()))
                        && record["runner"].as_str().is_some_and(|r| !r.is_empty()) =>
                {
                    away.insert(harness.as_str());
                }
                _ => ambiguous = true,
            }
        }
        // An unreadable fence is not evidence that a name was vacated.
        if local || ambiguous || away.is_empty() {
            return Ok(MoveState::Local);
        }
        // A Setup under a different, non-vacated harness can use this chat
        // id. Rows left by the old worker under the vacated harness do not
        // reopen the name; its outgoing record takes precedence.
        let mut setups =
            conn.prepare_cached("SELECT harness FROM session_meta WHERE session_id=?1")?;
        for harness in setups.query_map([session], |r| r.get::<_, String>(0))? {
            let harness = harness?;
            if !keys.iter().any(|(known, _)| *known == harness) {
                return Ok(MoveState::Local);
            }
        }
        Ok(MoveState::Away)
    }
}
