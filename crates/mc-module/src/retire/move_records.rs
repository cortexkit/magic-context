//! Move metadata has no owner column. Recover ownership from the records,
//! not by splitting keys: a chat id may itself contain a colon.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::move_in::{fence_key, rekey_progress_key, runner_progress_key};
use crate::move_renumber;

struct Candidate {
    raw: String,
    value: Value,
    owner: Option<(String, bool)>,
}

struct Record {
    key: String,
    raw: String,
    finished: bool,
    progress_owners: Option<Vec<String>>,
}

/// A read made before a round decides the chats that may be deleted.
/// The proof for a progress row and the fence it depends on are captured
/// together, so both can be deleted in the same transaction.
#[derive(Default)]
pub(crate) struct MoveRecords {
    by_chat: HashMap<String, Vec<Record>>,
    unfinished: HashMap<String, Vec<String>>,
    unowned: BTreeMap<&'static str, usize>,
    unowned_legacy_fences: BTreeSet<String>,
    pub(crate) saw_scratch: bool,
}

impl MoveRecords {
    pub(crate) fn read(conn: &Connection) -> rusqlite::Result<Self> {
        // A single SQLite statement keeps the five indexed reads in the
        // same snapshot, even when an offline move is committing elsewhere.
        // The metadata table also holds unrelated families. Do not let
        // SQLite choose to walk it when it has sparse planner statistics.
        let mut stmt = conn.prepare_cached(
            "SELECT key, value, 0 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?1 AND key < ?2
             UNION ALL SELECT key, value, 1 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?3 AND key < ?4
             UNION ALL SELECT key, value, 2 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?5 AND key < ?6
             UNION ALL SELECT key, value, 3 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?7 AND key < ?8
             UNION ALL SELECT key, value, 4 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?9 AND key < ?10",
        )?;
        let families = super::metadata::move_families();
        let bounds = families.map(|prefix| {
            let end = format!("{};", prefix.strip_suffix(':').expect("move key prefix"));
            (prefix, end)
        });
        let mut candidates: [HashMap<String, Candidate>; 5] = Default::default();
        let mut rows = stmt.query(rusqlite::params_from_iter(
            bounds
                .iter()
                .flat_map(|(start, end)| [*start, end.as_str()]),
        ))?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            // A non-text or malformed value is not proof of ownership.
            let raw = row.get_ref(1)?.as_str().unwrap_or_default().to_owned();
            let family = row.get::<_, u8>(2)? as usize;
            let value: Value = serde_json::from_str(&raw).unwrap_or_default();
            candidates[family].insert(
                key,
                Candidate {
                    raw,
                    value,
                    owner: None,
                },
            );
        }
        let [fences, runner, renumber, rekey, switch] = &mut candidates;
        let mut snapshot = Self::default();
        for (key, progress) in runner.iter() {
            // Staging is scratch: it can be abandoned without moving a chat.
            if progress.value["state"] == "applying" {
                if let Some((_, id)) = pair(&progress.value["target"], "harness", "session") {
                    snapshot.hold(id, key);
                }
            }
        }
        for (key, fence) in fences.iter_mut() {
            let record = &fence.value;
            if record["version"] == 2 {
                // The old OpenCode mover is gone. Its relocation images can
                // hold summary text even when the move never committed.
                if let Some((harness, chat)) = pair(record, "harness", "session") {
                    if *key == fence_key(harness, chat)
                        && matches!(text(record, "state"), Some("relocating" | "moved"))
                    {
                        fence.owner = Some((chat.to_owned(), true));
                        continue;
                    }
                }
                snapshot.unowned_legacy_fences.insert(key.clone());
                continue;
            }
            let Some((to, target)) = pair(record, "harness", "session") else {
                continue;
            };
            if record["version"] != 3
                || !matches!(text(record, "state"), Some("moving" | "prepared" | "moved"))
            {
                continue;
            }
            let finished = record["state"] == "moved";
            if record["source_runner_entries"] == true {
                if let Some((from, source)) = pair(record, "source_harness", "source_session") {
                    if *key == fence_key(from, source) {
                        fence.owner = Some((source.to_owned(), finished));
                        if let Some(progress) = runner.get_mut(&runner_progress_key(from, source)) {
                            let destination = &progress.value["target"];
                            if pair(destination, "harness", "session") == Some((to, target))
                                && text(destination, "runner").is_some()
                                && destination["runner"] == record["runner"]
                            {
                                // The fence has a view checksum, not the
                                // transcript-list checksum held by progress.
                                associate(progress, source, finished);
                            }
                        }
                    }
                }
            }
            if *key == fence_key(to, target) {
                fence.owner = Some((target.to_owned(), finished));
            }
            if !finished && fence.owner.is_some() {
                // A surviving provisional fence is enough to protect both
                // names, including when a previous build omitted the index.
                snapshot.hold(target, key);
                if record["source_runner_entries"] == true {
                    if let Some((_, source)) = pair(record, "source_harness", "source_session") {
                        snapshot.hold(source, key);
                    }
                }
            }
        }
        plugin_aliases(fences, renumber, rekey);
        // The harness switch's record for an old chat name belongs to
        // whatever owns the mover's fence for that same name: the two keys
        // differ only in their prefix, so no chat name is split out of a
        // key. With no owned fence (a crash before the mover's first
        // write) the record stays unowned.
        for (key, record) in switch.iter_mut() {
            let fence = key
                .strip_prefix(crate::harness_switch::RECORD_PREFIX)
                .map(|name| format!("{}{name}", crate::move_in::FENCE_PREFIX));
            record.owner = fence
                .and_then(|fence| fences.get(&fence))
                .and_then(|fence| fence.owner.clone());
        }
        for (family, records) in families.into_iter().zip(candidates) {
            // Only the mover's progress families prove the names a plan
            // took and the batches it wrote.
            let progress = family != crate::move_in::FENCE_PREFIX
                && family != crate::harness_switch::RECORD_PREFIX;
            for (key, entry) in records {
                snapshot.saw_scratch |= progress && entry.value["state"] == "staging";
                if progress && entry.value["state"] == "staging" {
                    continue;
                }
                if let Some((chat, finished)) = entry.owner {
                    let progress_owners = progress.then(|| {
                        let mut owners = crate::move_batches::guarded_of(&entry.value);
                        owners.push(chat.clone());
                        if let Some((_, target)) =
                            pair(&entry.value["target"], "harness", "session")
                        {
                            owners.push(target.to_owned());
                        }
                        owners.sort_unstable();
                        owners.dedup();
                        owners
                    });
                    snapshot.by_chat.entry(chat).or_default().push(Record {
                        key,
                        raw: entry.raw,
                        finished,
                        progress_owners,
                    });
                } else {
                    *snapshot.unowned.entry(family).or_default() += 1;
                }
            }
        }
        // A restart also needs source harnesses for batches whose progress
        // record is already gone. Check just the batch key family's range.
        if !snapshot.saw_scratch {
            let prefix = crate::move_batches::BATCH_PREFIX;
            let end = format!("{};", prefix.trim_end_matches(':'));
            snapshot.saw_scratch = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key >= ?1 AND key < ?2)",
                params![prefix, end], |row| row.get(0),
            )?;
        }
        Ok(snapshot)
    }

    fn hold(&mut self, chat: &str, key: &str) {
        self.unfinished
            .entry(chat.to_owned())
            .or_default()
            .push(key.to_owned());
    }

    pub(crate) fn unfinished_keys(&self, chat: &str) -> impl Iterator<Item = &str> {
        self.unfinished
            .get(chat)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    pub(crate) fn unowned(&self) -> impl Iterator<Item = (&'static str, usize)> + '_ {
        self.unowned.iter().map(|(family, count)| (*family, *count))
    }

    pub(crate) fn unowned_legacy_count(&self) -> usize {
        self.unowned_legacy_fences.len()
    }

    #[cfg(test)]
    pub(crate) fn unowned_legacy_at(&self, key: &str) -> bool {
        self.unowned_legacy_fences.contains(key)
    }

    #[cfg(test)]
    pub(crate) fn progress_keys(&self, chat: &str) -> impl Iterator<Item = &str> {
        self.by_chat
            .get(chat)
            .into_iter()
            .flatten()
            .filter(|r| r.progress_owners.is_some())
            .map(|r| r.key.as_str())
    }

    pub(crate) fn keys(&self, chat: &str) -> impl Iterator<Item = &str> {
        self.by_chat
            .get(chat)
            .into_iter()
            .flatten()
            .map(|r| r.key.as_str())
    }

    /// The harnesses under which a move's own record names chat id `chat`.
    pub(crate) fn harnesses(&self, chat: &str) -> Vec<String> {
        let suffix = format!(":{chat}");
        self.keys(chat)
            .filter_map(|key| {
                key.strip_prefix(crate::move_in::FENCE_PREFIX)?
                    .strip_suffix(&suffix)
            })
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn remove(&self, tx: &Connection, chat: &str) -> Result<u64, String> {
        let mut deleted = 0;
        for record in self.by_chat.get(chat).into_iter().flatten() {
            if !record.finished {
                tracing::error!(key = %record.key, "ck-mc: retire: found an unfinished move record for a closed chat");
                continue;
            }
            let changed = tx
                .execute(
                    "DELETE FROM schema_migrations_meta WHERE key = ?1 AND value = ?2",
                    params![record.key, record.raw],
                )
                .map_err(|error| error.to_string())?;
            if changed == 0
                && tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1)",
                        [&record.key],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| error.to_string())?
            {
                // Retry from a fresh snapshot; do not remove a fence and
                // leave behind the changed progress it proves, or vice versa.
                return Err(format!(
                    "move record {} changed during the delete",
                    record.key
                ));
            }
            deleted += changed as u64;
            if changed > 0 {
                if let Some(owners) = &record.progress_owners {
                    crate::move_batches::release_progress_names(tx, &record.key, owners)?;
                    deleted += crate::move_batches::erase_plan_batches(tx, &record.key)
                        .map_err(|error| error.to_string())?;
                }
            }
        }
        Ok(deleted)
    }
}

/// A pre-start plan holds no chat. Once the source id is closed, retire can
/// remove its scratch before deleting the rows that identify its harnesses.
pub(crate) fn remove_staging(
    conn: &mut Connection,
    chat: &str,
    harnesses: &std::collections::BTreeSet<String>,
) -> Result<RemovedStaging, String> {
    let mut removed = RemovedStaging::default();
    let result = sweep_staging(conn, chat, harnesses, &mut removed);
    if removed.orphan_batches > 0 {
        tracing::warn!(session = %chat, batches = removed.orphan_batches, "ck-mc: retire: overwrote prepared move batches with no progress record for the closed chat");
    }
    result.map(|()| removed)
}

#[derive(Default)]
pub(crate) struct RemovedStaging {
    pub(crate) rows: u64,
    pub(crate) orphan_batches: u64,
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_ORPHAN_BATCH_ERASE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

fn sweep_staging(
    conn: &mut Connection,
    chat: &str,
    harnesses: &BTreeSet<String>,
    removed: &mut RemovedStaging,
) -> Result<(), String> {
    use crate::move_batches::{discard_staging, erase_orphan_batches, OrphanBatches};

    let candidates = progress_candidates(chat, harnesses);
    let mut open = BTreeSet::new();
    // A competing discard can take over between our read and first write,
    // or between chunks. Re-read all candidate keys before calling it done.
    for _ in 0..3 {
        let pending = pending_scratch(conn, &candidates, &open)?;
        if pending.is_empty() {
            return Ok(());
        }
        for (key, record) in pending {
            if let Some(record) = record {
                removed.rows += discard_staging(conn, key, Some(&record))?;
            } else {
                #[cfg(test)]
                if let Some(hook) = BEFORE_ORPHAN_BATCH_ERASE.with_borrow_mut(Option::take) {
                    hook();
                }
                match erase_orphan_batches(conn, key, chat)? {
                    OrphanBatches::Removed(count) => {
                        removed.rows += count;
                        removed.orphan_batches += count;
                    }
                    OrphanBatches::ChatOpen => {
                        open.insert(key);
                    }
                    OrphanBatches::PlanAppeared => (),
                }
            }
        }
    }
    if pending_scratch(conn, &candidates, &open)?.is_empty() {
        return Ok(());
    }
    Err("prepared move records or batches remain after three cleanup passes".into())
}

fn pending_scratch<'a>(
    conn: &Connection,
    candidates: &'a [(String, Option<String>)],
    open: &BTreeSet<&str>,
) -> Result<Vec<(&'a str, Option<Value>)>, String> {
    let mut pending = Vec::new();
    for (key, fence) in candidates {
        match crate::move_batches::record(conn, key)? {
            Some(record) if record["state"] == "staging" => {
                if move_holds_stage(conn, fence.as_deref())? {
                    return Err(format!("prepared move {key} still has a moving fence"));
                }
                pending.push((key.as_str(), Some(record)));
            }
            None if !open.contains(key.as_str())
                && crate::move_batches::has_plan_batches(conn, key)
                    .map_err(|error| error.to_string())? =>
            {
                pending.push((key.as_str(), None));
            }
            _ => (),
        }
    }
    Ok(pending)
}

fn move_holds_stage(conn: &Connection, fence: Option<&str>) -> Result<bool, String> {
    let Some(fence) = fence else {
        return Ok(false);
    };
    Ok(crate::move_batches::record(conn, fence)?
        .is_some_and(|fence| matches!(text(&fence, "state"), Some("moving" | "prepared"))))
}

#[cfg(test)]
pub(crate) fn staging_records(
    conn: &Connection,
    chat: &str,
    harnesses: &BTreeSet<String>,
) -> Result<Vec<(String, Value)>, String> {
    let mut records = Vec::new();
    for (key, fence) in progress_candidates(chat, harnesses) {
        if let Some(record) =
            crate::move_batches::record(conn, &key)?.filter(|v| v["state"] == "staging")
        {
            if move_holds_stage(conn, fence.as_deref())? {
                continue;
            }
            records.push((key, record));
        }
    }
    Ok(records)
}

pub(crate) fn progress_candidates(
    chat: &str,
    harnesses: &BTreeSet<String>,
) -> Vec<(String, Option<String>)> {
    let mut keys = vec![(rekey_progress_key(chat), None)];
    for harness in harnesses {
        keys.push((
            runner_progress_key(harness, chat),
            Some(fence_key(harness, chat)),
        ));
        keys.push((move_renumber::record_key(harness, chat), None));
    }
    keys
}

/// Older runner moves did not write a separate record naming the source.
/// Their progress names the destination but only its key identifies the source.
pub(crate) fn source_is_applying<'a>(
    conn: &Connection,
    chat: &str,
    harnesses: impl IntoIterator<Item = &'a str>,
) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1
         AND CASE WHEN json_valid(value) THEN json_extract(value, '$.state') = 'applying' ELSE 0 END)",
    )?;
    for harness in harnesses {
        if statement.query_row([runner_progress_key(harness, chat)], |row| {
            row.get::<_, bool>(0)
        })? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The names, as `(harness, session)`, that the chat `harness`/`chat` had
/// before moves to another harness on this computer. A move leaves the state
/// saved under the old name in `sessions.db`, so an erase asks here for the
/// names to clear, before it deletes the move records themselves.
///
/// The new name's record names the old one, and holds the record of the move
/// before it. That alone does not prove that the old name is still this
/// chat's: once it was erased, a new chat can have it. So a name counts only
/// while its own record says that it left in this very move. The two are
/// written together and alike, except that the old name's can also list rows
/// that arrived late.
pub(crate) fn earlier_names(
    conn: &Connection,
    harness: &str,
    chat: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut names = Vec::new();
    let mut arrival = name_record(conn, harness, chat)?;
    if pair(&arrival, "harness", "session") != Some((harness, chat)) {
        // The chat never moved, or this is the name it left.
        return Ok(names);
    }
    while arrival["state"] == "moved" && arrival["source_runner_entries"] == true {
        let Some((from, source)) = pair(&arrival, "source_harness", "source_session") else {
            break;
        };
        let mut left = name_record(conn, from, source)?;
        if let Some(left) = left.as_object_mut() {
            left.remove("late_source");
        }
        if (from, source) != (harness, chat) && left == arrival {
            names.push((from.to_owned(), source.to_owned()));
        }
        arrival = arrival["previous_move"].take();
    }
    Ok(names)
}

/// The name, as `(harness, session)`, that the chat `harness`/`chat` got when
/// it moved to another harness on this computer. `None` when it kept its name.
/// [`earlier_names`] looks the other way, from a chat's present name back.
pub(crate) fn left_for(
    conn: &Connection,
    harness: &str,
    chat: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    let record = name_record(conn, harness, chat)?;
    let left = record["state"] == "moved"
        && record["source_runner_entries"] == true
        && pair(&record, "source_harness", "source_session") == Some((harness, chat));
    Ok(pair(&record, "harness", "session")
        .filter(|name| left && *name != (harness, chat))
        .map(|(harness, chat)| (harness.to_owned(), chat.to_owned())))
}

/// Whether the name `harness`/`chat` is one a chat on this computer had
/// before it moved to another harness: its record says that the chat went on
/// under another name.
pub(crate) fn name_left(conn: &Connection, harness: &str, chat: &str) -> rusqlite::Result<bool> {
    let record = name_record(conn, harness, chat)?;
    Ok(record["state"] == "moved"
        && pair(&record, "harness", "session").is_some_and(|now| now != (harness, chat)))
}

/// The record of the newest move that names the chat `harness`/`chat`.
fn name_record(conn: &Connection, harness: &str, chat: &str) -> rusqlite::Result<Value> {
    let found = conn
        .prepare_cached("SELECT value FROM schema_migrations_meta WHERE key = ?1")?
        .query_row([fence_key(harness, chat)], |row| {
            let raw = row.get_ref(0)?.as_str().unwrap_or_default();
            Ok(serde_json::from_str::<Value>(raw).unwrap_or_default())
        })
        .optional()?;
    Ok(found.unwrap_or_default())
}

fn text<'a>(record: &'a Value, field: &str) -> Option<&'a str> {
    record[field].as_str().filter(|s| !s.trim().is_empty())
}

fn pair<'a>(record: &'a Value, a: &str, b: &str) -> Option<(&'a str, &'a str)> {
    Some((text(record, a)?, text(record, b)?))
}

fn associate(record: &mut Candidate, chat: &str, at_final_fence: bool) {
    if let Some(state) = text(&record.value, "state") {
        if matches!(state, "done" | "staging" | "applying") {
            record.owner = Some((chat.to_owned(), at_final_fence && state == "done"));
        }
    }
}

fn plugin_aliases(
    fences: &mut HashMap<String, Candidate>,
    renumber: &mut HashMap<String, Candidate>,
    rekey: &mut HashMap<String, Candidate>,
) {
    // The full remainder of a rekey key is the id. Unlike the harness-keyed
    // families it has no delimiter between two variable fields.
    for (key, record) in rekey.iter_mut() {
        let Some(chat) = key.strip_prefix(crate::move_in::REKEY_PROGRESS_PREFIX) else {
            continue;
        };
        let Some((from, to)) = pair(&record.value, "from", "to") else {
            continue;
        };
        if chat.trim().is_empty() || from == to || *key != rekey_progress_key(chat) {
            continue;
        }
        let alias_key = fence_key(from, chat);
        let progress_key = move_renumber::record_key(from, chat);
        let alias =
            (record.value["state"] == "done").then_some((alias_key, progress_key, to.to_owned()));
        associate(record, chat, true);
        let Some((alias_key, progress_key, to)) = alias else {
            continue;
        };
        if let Some(alias) = fences.get_mut(&alias_key) {
            let record = &alias.value;
            if record["version"] == 3
                && record["state"] == "moved"
                && record["source_runner_entries"] != true
                && pair(record, "harness", "session") == Some((to.as_str(), chat))
            {
                alias.owner = Some((chat.to_owned(), true));
            }
        }
        if let Some(progress) = renumber.get_mut(&progress_key) {
            if progress.value.get("state").is_none() && text(&progress.value, "checksum").is_some()
            {
                // Before batched plans a checksum was written atomically
                // with renumbering, so its existence means it finished.
                progress.owner = Some((chat.to_owned(), true));
            } else {
                associate(progress, chat, true);
            }
        }
    }
}
