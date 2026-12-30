//! Copy a validated chat from a private snapshot into its held destination.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{
    params, params_from_iter, types::Value, Connection, OptionalExtension, Params, Row,
    Transaction, TransactionBehavior,
};
use sha2::{Digest, Sha256};

use super::harness_map::stored_harnesses;
use super::positions::Positions;
use super::session_note_origins::{self, Writer as NoteReceipts};
use super::tags::TagPlan;
use super::wire::{Destination, RunParams, Source};
use crate::legacy_projects::IMPORT_BATCH;
use crate::move_renumber::{detached_summary, HostMessage};
use crate::storage_name::{self, storage_of, StorageName};

/// Row ids of winning legacy tags that have queued drops. The plugin queues
/// by tag number, not the unrelated SQLite primary key returned here. This
/// includes unnumbered destination parts so the view can still drop them.
pub fn queued_drops(
    snapshot: Option<&Connection>,
    source: &Source,
    tags: &TagPlan,
) -> rusqlite::Result<HashSet<i64>> {
    let Some(db) = snapshot else {
        return Ok(HashSet::new());
    };
    // An OpenCode 2 queue can name a tag still stored under OpenCode 1.
    let mut statement = db.prepare(
        "SELECT t.id FROM pending_ops p JOIN tags t
           ON t.session_id=p.session_id AND t.tag_number=p.tag_id
         WHERE p.session_id=?1 AND p.harness=?2 AND p.operation='drop'",
    )?;
    let mut queued = HashSet::new();
    for &harness in harnesses(source)? {
        for id in
            statement.query_map(params![source.session, harness], |row| row.get::<_, i64>(0))?
        {
            queued.insert(id?);
        }
    }
    let resolved = tags
        .resolved
        .iter()
        .map(|tag| tag.id)
        .collect::<HashSet<_>>();
    queued.retain(|id| resolved.contains(id));
    Ok(queued)
}

/// The caller must own the destination hold, validate the entire list, and
/// record the in-progress import before copying. Clear any partial copy first.
/// Both plans must come from this source and snapshot. An absent store only
/// creates the new session's project association.
pub fn copy(
    db: &mut Connection,
    snapshot: Option<&Connection>,
    request: &RunParams,
    positions: &Positions<'_>,
    tags: &TagPlan,
    now_ms: i64,
) -> rusqlite::Result<()> {
    copy_to(
        db,
        snapshot,
        CopyChat {
            source: &request.source,
            target: &request.destination,
            project: Some(&request.project_id),
            note_receipts: None,
        },
        positions,
        tags,
        now_ms,
    )
}

pub(crate) struct CopyChat<'a> {
    pub source: &'a Source,
    pub target: &'a Destination,
    pub project: Option<&'a str>,
    pub note_receipts: Option<NoteReceipts<'a>>,
}

pub(crate) fn copy_to(
    db: &mut Connection,
    snapshot: Option<&Connection>,
    chat: CopyChat<'_>,
    positions: &Positions<'_>,
    tags: &TagPlan,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let target = chat.target;
    let mut reset_note_anchors = 0;
    if let Some(snapshot) = snapshot {
        let stored = own_storage(db, target)?.ok_or_else(|| {
            storage_name::refused(
                "target_exists: the destination id keeps the rows of a chat that switched harness"
                    .into(),
            )
        })?;
        let copier = Chat {
            stored,
            snapshot,
            source: chat.source,
            target,
            project: chat.project,
            positions,
            harnesses: harnesses(chat.source)?,
            direct_rows: direct_rows(positions.rows),
        };
        let compartments = copier.compartments(db)?;
        copier.compartment_children(db, &compartments)?;
        copier.history_version(db)?;
        copier.tags(db, tags, &queued_drops(Some(snapshot), chat.source, tags)?)?;
        copier.meta(db)?;
        reset_note_anchors = copier.notes(db, chat.note_receipts)?;
        copier.search(db)?;
    }
    if let Some(project) = chat.project {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,?4)",
            params![target.session, target.harness, project, now_ms],
        )?;
        tx.commit()?;
    }
    tracing::info!(session = %target.session, harness = %target.harness, reset_note_anchors, tags_unresolved = tags.tags_unresolved,
        "imported chat rows");
    Ok(())
}

/// The name an import into `target` stores the chat's messages under, which
/// is the destination's own: `None` when that id keeps another chat's rows.
fn own_storage(db: &Connection, target: &Destination) -> rusqlite::Result<Option<StorageName>> {
    Ok(storage_of(db, &target.harness, &target.session)?
        .filter(|name| name.session() == target.session))
}

/// Delete only this import's payload. The caller must still hold the session
/// id across harnesses and prove that its unfinished record owns the rows.
pub fn clear_partial(db: &mut Connection, target: &Destination) -> rusqlite::Result<()> {
    clear_rows(db, target, false)
}

pub(crate) fn clear_partial_move(
    db: &mut Connection,
    target: &Destination,
) -> rusqlite::Result<()> {
    clear_rows(db, target, true)
}

fn clear_rows(
    db: &mut Connection,
    target: &Destination,
    note_receipts: bool,
) -> rusqlite::Result<()> {
    // Capture the held chat's FTS rowids before the map deletion phase.
    // A copy interrupted before its pointer phase can also have unmapped text.
    // If the destination id keeps another chat's rows, none is this import's.
    let name = own_storage(db, target)?;
    let fts = match &name {
        Some(name) => crate::move_batches::message_rowids_for_retire(db, name.id())?.0,
        None => Vec::new(),
    };
    for (table, key, filter) in PARTIAL_TABLES {
        if name.is_none() && storage_name::TABLES.contains(table) {
            continue;
        }
        if *table == "notes" && note_receipts {
            // Keep the normal table order when a clear stops part way through.
            // Delete notes that have receipts with their receipts, then clear
            // any unreceipted notes in the usual note batches below.
            session_note_origins::retire(
                db,
                &target.session,
                session_note_origins::Retire::Clear {
                    harness: &target.harness,
                },
            )?;
        }
        if *table == "message_history_fts" {
            batches(db, fts.iter().copied().map(Ok), |tx, rowid| {
                tx.prepare_cached(
                    "DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2",
                )?
                .execute(params![rowid, name.as_ref().map(StorageName::id)])?;
                Ok(())
            })?;
            continue;
        }
        let select = key.trim_start_matches('(').trim_end_matches(')');
        let sql = format!(
            "DELETE FROM {table} WHERE session_id=?1 {filter} AND {key} IN (
                SELECT {select} FROM {table} WHERE session_id=?1 {filter} ORDER BY {select} LIMIT ?3)"
        );
        loop {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let deleted = tx.execute(
                &sql,
                params![target.session, target.harness, IMPORT_BATCH as i64],
            )?;
            if *table == "message_history_index" && deleted > 0 {
                mc_db::search_gaps::clear(&tx, &target.session)?;
            }
            tx.commit()?;
            if deleted < IMPORT_BATCH {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "chat_copy_tests.rs"]
mod tests;

// Foreign keys and delete triggers require children first, then the state
// that tags, compartments and collection chunks update on deletion.
pub(super) const PARTIAL_TABLES: &[(&str, &str, &str)] = &[
    ("compartment_score_selections", "rowid", ""),
    ("compartment_score_revisions", "rowid", ""),
    ("compartment_chunk_embeddings", "rowid", "AND harness=?2"),
    ("compartment_events", "rowid", "AND harness=?2"),
    ("compartments", "rowid", "AND harness=?2"),
    ("compartment_history_versions", "rowid", ""),
    ("tags", "rowid", "AND harness=?2"),
    ("session_meta_chunks", "(column_name,chunk)", ""),
    ("session_meta_collection_revisions", "rowid", ""),
    ("session_meta", "rowid", "AND harness=?2"),
    ("notes", "rowid", "AND harness=?2 AND type='session'"),
    ("message_fts_rowid_map", "rowid", ""),
    ("message_history_fts", "rowid", ""),
    ("message_history_source", "rowid", "AND harness=?2"),
    ("message_history_index", "rowid", "AND harness=?2"),
    ("session_projects", "rowid", "AND harness=?2"),
];

fn harnesses(source: &Source) -> rusqlite::Result<&'static [&'static str]> {
    stored_harnesses(&source.harness).ok_or(rusqlite::Error::InvalidQuery)
}

/// One item is one source row, not the trigger writes or FTS pages it changes.
/// Read from the private snapshot before acquiring the destination write lock.
fn batches<T>(
    db: &mut Connection,
    rows: impl IntoIterator<Item = rusqlite::Result<T>>,
    mut write: impl FnMut(&Transaction<'_>, T) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let mut rows = rows.into_iter();
    loop {
        let batch = rows
            .by_ref()
            .take(IMPORT_BATCH)
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if batch.is_empty() {
            return Ok(());
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for row in batch {
            write(&tx, row)?;
        }
        tx.commit()?;
    }
}

/// Copy the SQL values without interpreting text or converting NULLs and blobs.
fn payload(row: &Row<'_>, start: usize) -> rusqlite::Result<Vec<Value>> {
    (start..row.as_ref().column_count())
        .map(|i| row.get(i))
        .collect()
}

fn insert(
    tx: &Transaction<'_>,
    table: &str,
    columns: &str,
    keys: impl IntoIterator<Item = Value>,
    data: Vec<Value>,
) -> rusqlite::Result<i64> {
    let params = keys.into_iter().chain(data).collect::<Vec<_>>();
    let placeholders = vec!["?"; params.len()].join(",");
    tx.prepare_cached(&format!(
        "INSERT INTO {table}({columns}) VALUES ({placeholders})"
    ))?
    .execute(params_from_iter(params))?;
    Ok(tx.last_insert_rowid())
}

struct Chat<'a, 'rows> {
    /// The name the destination's messages are stored under.
    stored: StorageName,
    snapshot: &'a Connection,
    source: &'a Source,
    target: &'a Destination,
    project: Option<&'a str>,
    positions: &'a Positions<'rows>,
    harnesses: &'static [&'static str],
    direct_rows: HashMap<&'rows str, Option<usize>>,
}

type IdMap = HashMap<i64, i64>;

impl Chat<'_, '_> {
    fn source(&self) -> &str {
        &self.source.session
    }

    fn target(&self) -> &Destination {
        self.target
    }

    fn identity(&self) -> [Value; 2] {
        [
            self.target().session.clone().into(),
            self.target().harness.clone().into(),
        ]
    }

    fn ordinal(&self, harness: &str, old: i64) -> Option<i64> {
        self.positions.ordinal(harness, old)
    }

    fn row(&self, source_mid: &str) -> Option<&HostMessage> {
        self.row_index(source_mid)
            .and_then(|i| self.positions.rows.get(i))
    }

    fn row_index(&self, source_mid: &str) -> Option<usize> {
        self.positions
            .row_for(source_mid)
            .or_else(|| self.direct_rows.get(source_mid).copied().flatten())
    }

    fn table<T>(
        &self,
        db: &mut Connection,
        sql: &str,
        parameters: impl Params,
        read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
        write: impl FnMut(&Transaction<'_>, T) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        let mut stmt = self.snapshot.prepare(sql)?;
        let rows = stmt.query_map(parameters, read)?;
        batches(db, rows, write)
    }

    fn compartments(&self, db: &mut Connection) -> rusqlite::Result<IdMap> {
        const DATA: &str = "title,content,p1,p2,p3,p4,importance,episode_type,p1_embedding,
                            p1_embedding_model_id,legacy,created_at";
        let mut read = self.snapshot.prepare(&format!(
            "SELECT start_message_id,end_message_id,start_block_index,end_block_index,{DATA}
             FROM compartments WHERE id=?1 AND session_id=?2 AND harness=?3"
        ))?;
        let rows = self
            .positions
            .summaries
            .iter()
            .enumerate()
            .map(|(index, summary)| {
                let (start, end, start_block, end_block, data) =
                    read.query_row(params![summary.id, self.source(), summary.harness], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            payload(row, 4)?,
                        ))
                    })?;
                let destination_id = |id: &str| self.row(id).map_or("", |row| row.mid.as_str());
                let block = |source: Option<String>, index: Option<i64>, expected: &str| {
                    let row = self.row(source.as_deref()?)?;
                    (row.mid == expected)
                        .then(|| destination_part(row, index?))
                        .flatten()
                        .map(|index| index as i64)
                };
                let start_id = destination_id(&summary.start_message_id);
                let end_id = destination_id(&summary.end_message_id);
                Ok((
                    summary.id,
                    [
                        Value::Integer(index as i64 + 1),
                        summary.start_message.into(),
                        summary.end_message.into(),
                        start_id.to_owned().into(),
                        end_id.to_owned().into(),
                        block(start, start_block, start_id).into(),
                        block(end, end_block, end_id).into(),
                    ],
                    data,
                ))
            });
        // Detached rows use the encoding documented by `detached_summary`.
        // The position plan places them before every mapped summary.
        let mut ids = IdMap::new();
        batches(db, rows, |tx, (old, mapped, data)| {
            let id = insert(tx, "compartments", &format!(
                "session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,
                 start_block_index,end_block_index,{DATA}"
            ), self.identity().into_iter().chain(mapped), data)?;
            ids.insert(old, id);
            Ok(())
        })?;
        Ok(ids)
    }

    fn compartment_children(
        &self,
        db: &mut Connection,
        compartments: &IdMap,
    ) -> rusqlite::Result<()> {
        let detached: HashSet<_> = self
            .positions
            .summaries
            .iter()
            .filter(|s| {
                detached_summary(
                    s.start_message,
                    s.end_message,
                    &s.start_message_id,
                    &s.end_message_id,
                )
            })
            .map(|s| s.id)
            .collect();
        for &harness in self.harnesses {
            self.table(db, "SELECT compartment_id,fields_json,kind,at_compartment,created_at
                          FROM compartment_events WHERE session_id=?1 AND harness=?2 ORDER BY id",
                params![self.source(), harness],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, String>(1)?, payload(row, 2)?)),
                |tx, (parent, fields, data)| {
                    let parent = match parent {
                        Some(id) => match compartments.get(&id) {
                            Some(id) => Some(*id),
                            None => return Ok(()),
                        },
                        None => None,
                    };
                    let fields = self.event_fields(harness, fields);
                    insert(tx, "compartment_events", "session_id,harness,compartment_id,fields_json,kind,at_compartment,created_at",
                        self.identity().into_iter().chain([parent.into(), fields.into()]), data)?;
                    Ok(())
                },
            )?;
            const DATA: &str = "window_index,chunk_hash,model_id,dims,vector,created_at";
            self.table(db, &format!("SELECT compartment_id,start_ordinal,end_ordinal,{DATA}
                       FROM compartment_chunk_embeddings WHERE session_id=?1 AND harness=?2 ORDER BY id"),
                params![self.source(), harness],
                |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, payload(row, 3)?)),
                |tx, (parent, start, end, data)| {
                    let Some(&target_parent) = compartments.get(&parent) else { return Ok(()); };
                    let range = if detached.contains(&parent) { Some((0, 0)) } else { self.positions.range(harness, start, end) };
                    let Some((start, end)) = range else { return Ok(()); };
                    insert(tx, "compartment_chunk_embeddings", &format!(
                        "session_id,harness,compartment_id,project_path,start_ordinal,end_ordinal,{DATA}"
                    ), self.identity().into_iter().chain([
                         target_parent.into(), self.project.unwrap_or_default().to_owned().into(), start.into(), end.into(),
                    ]), data)?;
                    Ok(())
                },
            )?;
        }
        self.scores(db, compartments)
    }

    fn history_version(&self, db: &mut Connection) -> rusqlite::Result<()> {
        let stored = self
            .snapshot
            .query_row(
                "SELECT version,rewrite_version,seeded FROM compartment_history_versions WHERE session_id=?1",
                [self.source()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            )
            .optional()?;
        // A chat that lost summaries to a shorter list starts at version 0
        // when the source never counted its history; a chat copied whole keeps
        // the count the new store's insert trigger made.
        let version = stored.or((self.positions.summaries_left_out > 0).then_some((0, 0, 0)));
        batches(db, version.map(Ok), |tx, (version, rewrite, seeded)| {
            // The insert trigger in the new store counted the retained
            // summaries, which is not the source's history.
            tx.execute("INSERT INTO compartment_history_versions(session_id,version,rewrite_version,seeded)
                            VALUES (?1,?2,?3,?4) ON CONFLICT(session_id) DO UPDATE SET
                            version=excluded.version,rewrite_version=excluded.rewrite_version,seeded=excluded.seeded",
                    params![self.target().session, version, rewrite, seeded])?;
            Ok(())
        })
    }

    fn tags(
        &self,
        db: &mut Connection,
        tags: &TagPlan,
        queued: &HashSet<i64>,
    ) -> rusqlite::Result<()> {
        const DATA: &str = "type,byte_size,token_count,input_token_count,reasoning_token_count,
                            reasoning_byte_size,tool_name,input_byte_size";
        let mut read = self.snapshot.prepare(&format!(
            "SELECT status,drop_mode,{DATA} FROM tags WHERE id=?1 AND session_id=?2 AND harness=?3"
        ))?;
        let rows = tags
            .resolved
            .iter()
            .filter_map(|tag| Some((tag, tag.number?)))
            .map(|(tag, number)| {
                let row = &self.positions.rows[tag.row];
                let part = &row.parts[tag.part];
                let (mut status, mut mode, data) = read
                    .query_row(params![tag.id, self.source(), tag.harness], |r| {
                        Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?, payload(r, 2)?))
                    })?;
                if queued.contains(&tag.id) {
                    status = "dropped".to_owned().into();
                    mode = "full".to_owned().into();
                }
                let owner = (part.kind == "tool_call").then(|| row.mid.clone());
                Ok((
                    [
                        part.part.clone().into(),
                        owner.into(),
                        Value::Integer(number as i64),
                        status,
                        mode,
                    ],
                    data,
                ))
            });
        batches(db, rows, |tx, (mapped, data)| {
            insert(tx, "tags", &format!("session_id,harness,message_id,tool_owner_message_id,tag_number,status,drop_mode,{DATA}"),
                [self.stored.session().to_owned().into(), self.stored.harness().to_owned().into()]
                    .into_iter()
                    .chain(mapped),
                data)?;
            Ok(())
        })
    }

    fn meta(&self, db: &mut Connection) -> rusqlite::Result<()> {
        let target = self.target();
        let mut meta = self
            .snapshot
            .prepare("SELECT session_id FROM session_meta WHERE session_id=?1")?;
        let existed = meta.exists([self.source()])?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The tags trigger creates a minimal meta row; start from schema
        // defaults even when it did so, instead of keeping plugin counters.
        let from_tags = tx.execute(
            "DELETE FROM session_meta WHERE session_id=?1 AND harness=?2",
            params![target.session, target.harness],
        )?;
        if existed || from_tags != 0 {
            tx.execute(
                "INSERT INTO session_meta(session_id,harness) VALUES (?1,?2)",
                params![target.session, target.harness],
            )?;
        }
        tx.commit()?;
        self.table(
            db,
            "SELECT column_name,chunk,body FROM session_meta_chunks WHERE session_id=?1
             AND column_name NOT IN ('trailing_blank_decisions','merged_reasoning_stripped_ids',
             'note_nudge_anchors','auto_search_hint_decisions','stale_reduce_stripped_ids',
             'stripped_placeholder_ids','processed_image_stripped_ids','memory_block_ids')
             ORDER BY column_name,chunk",
            [self.source()],
            |row| payload(row, 0),
            |tx, data| {
                // The runner rederives the plugin-only decisions in its own
                // lanes. Only opaque chunks, including storage markers, carry.
                insert(
                    tx,
                    "session_meta_chunks",
                    "session_id,column_name,chunk,body",
                    [target.session.clone().into()],
                    data,
                )?;
                Ok(())
            },
        )
    }

    fn notes(
        &self,
        db: &mut Connection,
        receipts: Option<NoteReceipts<'_>>,
    ) -> rusqlite::Result<usize> {
        const DATA: &str = "type,status,content,surface_condition,created_at,updated_at,last_checked_at,
            ready_at,ready_reason,compiled_provider,compiled_config,compiled_at,compile_status,
            compiled_check,manifest_json,check_hash,check_cron,check_version,check_status,check_failure_count,
            check_network_failure_count,check_quarantined_until,check_next_due_at,check_compiled_at,
            check_false_since_at,check_last_liveness_at,policy_version";
        let mut reset = 0;
        let source_key = if receipts.is_some() {
            session_note_origins::SOURCE_KEY_SQL
        } else {
            "NULL"
        };
        for &harness in self.harnesses {
            self.table(
                db,
                &format!(
                    "SELECT anchor_ordinal,anchor_block_id,{source_key},{DATA} FROM notes
                WHERE session_id=?1 AND harness=?2 AND type='session' ORDER BY id"
                ),
                params![self.source(), harness],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        payload(row, 3)?,
                    ))
                },
                |tx, (ordinal, block, source_key, data)| {
                    let mapped_ordinal = ordinal.and_then(|old| self.ordinal(harness, old));
                    let mapped_block = block.as_deref().and_then(|block| {
                        let (mid, index) = block.rsplit_once('#')?;
                        let row = self.row(mid)?;
                        let index = destination_part(row, index.parse().ok()?)?;
                        Some(format!("{}#{}", row.mid, row.parts[index].part))
                    });
                    reset += usize::from(ordinal.is_some() && mapped_ordinal.is_none());
                    reset += usize::from(block.is_some() && mapped_block.is_none());
                    let id = insert(
                        tx,
                        "notes",
                        &format!(
                            "session_id,harness,project_path,anchor_ordinal,anchor_block_id,{DATA}"
                        ),
                        self.identity().into_iter().chain([
                            self.project.map(str::to_owned).into(),
                            mapped_ordinal.into(),
                            mapped_block.into(),
                        ]),
                        data,
                    )?;
                    if let Some(receipts) = receipts {
                        let source = source_key.as_deref().ok_or(rusqlite::Error::InvalidQuery)?;
                        receipts.record(tx, source, id)?;
                    }
                    Ok(())
                },
            )?;
        }
        Ok(reset)
    }

    fn event_fields(&self, harness: &str, fields: String) -> String {
        use serde_json::Value as Json;

        fn number(value: &Json) -> Option<i64> {
            value.as_i64().or_else(|| value.as_str()?.parse().ok())
        }

        fn visit(chat: &Chat<'_, '_>, harness: &str, value: &mut Json) -> bool {
            let mut changed = false;
            if let Some(fields) = value.as_object_mut() {
                for (start, end) in [
                    ("start_ordinal", "end_ordinal"),
                    ("startOrdinal", "endOrdinal"),
                    ("start_message", "end_message"),
                    ("startMessage", "endMessage"),
                ] {
                    if let Some((a, b)) = fields.get(start).zip(fields.get(end)) {
                        if let Some((first, last)) = number(a)
                            .zip(number(b))
                            .and_then(|(a, b)| chat.positions.range(harness, a, b))
                        {
                            let encoded = |original: &Json, n: i64| {
                                if original.is_string() {
                                    Json::String(n.to_string())
                                } else {
                                    Json::from(n)
                                }
                            };
                            let first = encoded(a, first);
                            let last = encoded(b, last);
                            fields.insert(start.to_owned(), first);
                            fields.insert(end.to_owned(), last);
                        } else {
                            fields.remove(start);
                            fields.remove(end);
                        }
                        changed = true;
                    } else {
                        changed |= fields.remove(start).is_some();
                        changed |= fields.remove(end).is_some();
                    }
                }
                fields.retain(|name, value| match name.as_str() {
                    "message_id" | "start_message_id" | "end_message_id" | "messageId"
                    | "startMessageId" | "endMessageId" => {
                        changed = true;
                        if let Some(row) = value.as_str().and_then(|mid| chat.row(mid)) {
                            *value = Json::String(row.mid.clone());
                            true
                        } else {
                            false
                        }
                    }
                    "message_ordinal" | "messageOrdinal" | "ordinal" => {
                        changed = true;
                        if let Some(ordinal) = number(value).and_then(|n| chat.ordinal(harness, n))
                        {
                            *value = if value.is_string() {
                                Json::String(ordinal.to_string())
                            } else {
                                Json::from(ordinal)
                            };
                            true
                        } else {
                            false
                        }
                    }
                    _ => {
                        changed |= visit(chat, harness, value);
                        true
                    }
                });
            } else if let Some(items) = value.as_array_mut() {
                for item in items {
                    changed |= visit(chat, harness, item);
                }
            }
            changed
        }

        if let Ok(mut json) = serde_json::from_str::<Json>(&fields) {
            if visit(self, harness, &mut json) {
                return json.to_string();
            }
        }
        fields
    }

    fn scores(&self, db: &mut Connection, compartments: &IdMap) -> rusqlite::Result<()> {
        const DATA: &str = "old_importance,new_importance,rubric_version,prompt_hash,model,
                            seed_ids,job_id,batch_id,attempt_id,completed_at,reason";
        let mut revisions = IdMap::new();
        let mut identities = HashMap::new();
        self.table(
            db,
            &format!(
                "SELECT id,compartment_id,source_identity,{DATA}
                   FROM compartment_score_revisions WHERE session_id=?1 ORDER BY id"
            ),
            [self.source()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    payload(row, 3)?,
                ))
            },
            |tx, (id, parent, source_identity, data)| {
                let Some(&target) = compartments.get(&parent) else {
                    return Ok(());
                };
                let (old, new) = match identities.entry(parent) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert((
                        score_identity(self.snapshot, parent)?,
                        score_identity(tx, target)?,
                    )),
                };
                let identity = if &source_identity == old {
                    new.clone()
                } else {
                    // A publication for old content must stay stale. Include
                    // its original identity so distinct historical revisions
                    // cannot collapse onto the same unique key.
                    format!("stale:{new}:{source_identity}")
                };
                let local = insert(
                    tx,
                    "compartment_score_revisions",
                    &format!("session_id,compartment_id,source_identity,{DATA}"),
                    [
                        self.target().session.clone().into(),
                        target.into(),
                        identity.into(),
                    ],
                    data,
                )?;
                revisions.insert(id, local);
                Ok(())
            },
        )?;
        self.table(db, "SELECT compartment_id,revision_id,sequence,origin,job_id,batch_id,attempt_id
                        FROM compartment_score_selections WHERE session_id=?1 ORDER BY sequence",
            [self.source()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?, payload(row, 2)?)),
            |tx, (parent, revision, data)| {
                let Some(&parent) = compartments.get(&parent) else { return Ok(()); };
                let revision = match revision {
                    Some(id) => match revisions.get(&id) { Some(id) => Some(*id), None => return Ok(()) },
                    None => None,
                };
                insert(tx, "compartment_score_selections",
                    "session_id,compartment_id,revision_id,sequence,origin,job_id,batch_id,attempt_id",
                    [self.target().session.clone().into(), parent.into(), revision.into()], data)?;
                Ok(())
            },
        )
    }

    fn search(&self, db: &mut Connection) -> rusqlite::Result<()> {
        let native_rows: HashMap<_, _> = self
            .positions
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| Some((row.entry?, i)))
            .collect();
        let locate = |mid: &str| {
            let row = self.row_index(mid)?;
            let host = &self.positions.rows[row];
            let dest = match host.merged_into {
                Some(entry) => *native_rows.get(&entry)?,
                None => row,
            };
            let synthetic = mid.starts_with("synth-user-")
                && mid != host.source_mid.as_deref().unwrap_or(&host.mid);
            Some((
                self.positions.rows[dest].entry? as i64,
                dest,
                row != dest || synthetic,
            ))
        };

        // FTS is session-keyed. When source metadata identifies its owner,
        // apply the same harness precedence as the other payload tables.
        // An FTS column has no type: a plugin running in Node wrote the
        // number as 1.0, one running in Bun as 1.
        let mut read = self.snapshot.prepare(
            "SELECT f.rowid,f.message_id,CAST(f.message_ordinal AS INTEGER),s.harness,m.fts_rowid,m.message_time_ms
             FROM message_history_fts f
             LEFT JOIN message_history_source s ON s.session_id=f.session_id AND s.message_id=f.message_id
             LEFT JOIN message_fts_rowid_map m ON m.session_id=f.session_id AND m.fts_rowid=f.rowid
                 AND m.message_ordinal=f.message_ordinal
             WHERE f.session_id=?1",
        )?;
        let mut groups = BTreeMap::<i64, Vec<SearchPiece>>::new();
        let mut fts_rows = read.query([self.source()])?;
        while let Some(row) = fts_rows.next()? {
            let mid: String = row.get(1)?;
            let Some((ordinal, dest, merged)) = locate(&mid) else {
                continue;
            };
            let owner: Option<String> = row.get(3)?;
            let Some(precedence) = self.search_precedence(owner.as_deref()) else {
                continue;
            };
            groups.entry(ordinal).or_default().push(SearchPiece {
                id: row.get(0)?,
                mid,
                dest,
                ordinal: row.get(2)?,
                merged,
                precedence,
                mapped: row.get::<_, Option<i64>>(4)?.is_some(),
                time_ms: row.get(5)?,
            });
        }

        let mut read_text = self
            .snapshot
            .prepare("SELECT role,content FROM message_history_fts WHERE rowid=?1")?;
        let prepared = groups.into_iter().map(|(ordinal, pieces)| {
            let pieces = search_winners(pieces);
            let winner = pieces
                .iter()
                .min_by_key(|piece| (piece.merged, !piece.mapped, piece.ordinal, piece.id))
                .expect("a search group has at least one source row");
            let mid = self.positions.rows[winner.dest].mid.clone();
            let mut role = None;
            let mut lines = Vec::new();
            for piece in &pieces {
                let (kind, text): (String, String) =
                    read_text.query_row([piece.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                if piece.id == winner.id {
                    role = Some(kind);
                }
                lines.push(text);
            }
            let content = lines.join("\n");
            let hash = crate::search::messages::content_hash(&crate::cjk::original(&content));
            Ok((
                ordinal,
                content,
                Indexed {
                    id: 0,
                    mid,
                    source_mid: winner.mid.clone(),
                    role: role.expect("winner has text"),
                    hash,
                    reshaped: winner.merged || pieces.len() > 1,
                    mapped_time: winner.mapped.then_some(winner.time_ms),
                },
            ))
        });
        let mut indexed = BTreeMap::new();
        batches(db, prepared, |tx, (ordinal, content, mut row)| {
            tx.execute("INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                         VALUES (?1,?2,?3,?4,?5)", params![self.stored.id(), ordinal, row.mid, row.role, crate::cjk::cjk_split(&content).as_ref()])?;
            row.id = tx.last_insert_rowid();
            indexed.insert(ordinal, row);
            Ok(())
        })?;
        // The import's pointer phase also maps retained text from a source
        // without a pointer. Its timestamp and watermark are still unknown.
        batches(
            db,
            indexed
                .iter()
                .map(|(&ordinal, row)| Ok((ordinal, row.id, row.mapped_time.flatten()))),
            |tx, (ordinal, id, time)| {
                tx.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                            VALUES (?1,?2,?3,?4)", params![self.stored.id(), ordinal, id, time])?;
                Ok(())
            },
        )?;

        let mut read = self.snapshot.prepare(
            "SELECT message_id,harness,source_version,normalized_content_hash,role,updated_at
             FROM message_history_source WHERE session_id=?1 ORDER BY message_ordinal,message_id",
        )?;
        let mut metadata = BTreeMap::<i64, SearchSource>::new();
        let mut rows = read.query([self.source()])?;
        while let Some(row) = rows.next()? {
            let mid: String = row.get(0)?;
            let owner: String = row.get(1)?;
            let Some((ordinal, dest, merged)) = locate(&mid) else {
                continue;
            };
            let Some(precedence) = self.search_precedence(Some(&owner)) else {
                continue;
            };
            let dest = &self.positions.rows[dest].mid;
            let matches_text = indexed
                .get(&ordinal)
                .is_some_and(|text| text.source_mid == mid);
            let candidate = SearchSource {
                priority: (precedence, !matches_text, merged),
                mid: dest.clone(),
                version: row.get(2)?,
                hash: row.get(3)?,
                role: row.get(4)?,
                updated_at: row.get(5)?,
            };
            let winner = metadata.entry(ordinal).or_insert_with(|| candidate.clone());
            if candidate.priority < winner.priority {
                *winner = candidate;
            }
        }
        batches(db, metadata.into_iter().map(Ok), |tx, (ordinal, row)| {
            let (mut version, mut hash, mut role) =
                (row.version.as_str(), row.hash.as_str(), row.role.as_str());
            let mut mid = row.mid.as_str();
            if let Some(text) = indexed.get(&ordinal) {
                if text.reshaped || row.priority.1 || row.priority.2 {
                    (mid, hash, role, version) = (&text.mid, &text.hash, &text.role, "");
                }
            } else {
                version = "";
            }
            tx.execute("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,
                source_version,normalized_content_hash,role,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![self.stored.id(), self.stored.harness(), mid, ordinal, version, hash, role, row.updated_at])?;
            Ok(())
        })?;
        self.search_progress(db, &indexed)
    }

    fn search_precedence(&self, harness: Option<&str>) -> Option<usize> {
        match harness {
            Some(harness) => self.harnesses.iter().position(|&owner| owner == harness),
            None if self.harnesses.len() == 1 => Some(0),
            None => Some(self.harnesses.len()),
        }
    }

    fn search_progress(
        &self,
        db: &mut Connection,
        indexed: &BTreeMap<i64, Indexed>,
    ) -> rusqlite::Result<()> {
        for &harness in self.harnesses {
            let progress = self
                .snapshot
                .query_row(
                    "SELECT last_indexed_ordinal,dirty_floor_ordinal,updated_at FROM message_history_index
                  WHERE session_id=?1 AND harness=?2",
                    params![self.source(), harness],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
                )
                .optional()?;
            let Some((last, dirty, updated)) = progress else {
                continue;
            };
            let covered = |old| {
                self.ordinal(harness, old)
                    .filter(|entry| {
                        indexed
                            .get(entry)
                            .is_some_and(|row| row.mapped_time.is_some())
                    })
                    .unwrap_or(0)
            };
            let last = if harness == "omp" {
                i64::MAX
            } else {
                covered(last)
            };
            // Only a contiguous prefix of copied native rows can certify the
            // indexer's watermark. A plugin watermark may include removed or
            // merged messages; it cannot certify a gap in the new chat.
            let mut progress = 0;
            for entry in self
                .positions
                .rows
                .iter()
                .filter_map(|row| row.entry.map(|n| n as i64))
            {
                if entry > last
                    || (progress != 0 && entry != progress + 1)
                    || !indexed
                        .get(&entry)
                        .is_some_and(|row| row.mapped_time.is_some())
                {
                    break;
                }
                progress = entry;
            }
            let dirty = if harness == "omp" && dirty > 0 {
                self.ordinal(harness, dirty).unwrap_or(1)
            } else {
                covered(dirty)
            };
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at)
                        VALUES (?1,?2,?3,?4,?5)",
                params![self.target().session, self.target().harness, progress, dirty, updated])?;
            tx.commit()?;
            break;
        }
        Ok(())
    }
}

fn direct_rows(rows: &[HostMessage]) -> HashMap<&str, Option<usize>> {
    let mut map = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        for id in std::iter::once(row.mid.as_str()).chain(row.source_mid.as_deref()) {
            if !id.is_empty() {
                map.entry(id)
                    .and_modify(|stored| {
                        if *stored != Some(index) {
                            *stored = None;
                        }
                    })
                    .or_insert(Some(index));
            }
        }
    }
    map
}

struct SearchPiece {
    id: i64,
    mid: String,
    dest: usize,
    ordinal: i64,
    merged: bool,
    precedence: usize,
    mapped: bool,
    time_ms: Option<i64>,
}

struct Indexed {
    id: i64,
    mid: String,
    source_mid: String,
    role: String,
    hash: String,
    reshaped: bool,
    mapped_time: Option<Option<i64>>,
}

#[derive(Clone)]
struct SearchSource {
    priority: (usize, bool, bool),
    mid: String,
    version: String,
    hash: String,
    role: String,
    updated_at: i64,
}

fn search_winners(mut pieces: Vec<SearchPiece>) -> Vec<SearchPiece> {
    // Choose the owning harness before joining text, and don't join obsolete
    // FTS rows for the same source message. Keep the mapped row if possible.
    pieces.sort_unstable_by_key(|p| p.precedence);
    let precedence = pieces[0].precedence;
    pieces.retain(|p| p.precedence == precedence);
    pieces.sort_unstable_by(|a, b| {
        (&a.mid, !a.mapped, std::cmp::Reverse(a.id)).cmp(&(
            &b.mid,
            !b.mapped,
            std::cmp::Reverse(b.id),
        ))
    });
    pieces.dedup_by(|a, b| a.mid == b.mid);
    pieces.sort_unstable_by_key(|p| (p.ordinal, p.id));
    pieces
}

fn destination_part(row: &HostMessage, source_index: i64) -> Option<usize> {
    let index = usize::try_from(source_index).ok()?;
    row.parts_with_source_positions()?
        .position(|(source, _)| source == Some(index))
}

fn score_identity(db: &Connection, id: i64) -> rusqlite::Result<String> {
    // Keep the domain, field order and typed byte encoding in sync with the
    // plugin's rescore-identity.ts, including its legacy/tiered distinction.
    db.query_row(
        "SELECT id,session_id,created_at,title,episode_type,legacy,
                   CASE WHEN legacy!=0 THEN content END,
                   CASE WHEN legacy=0 THEN p1 END,CASE WHEN legacy=0 THEN p2 END,
                   CASE WHEN legacy=0 THEN p3 END,CASE WHEN legacy=0 THEN p4 END,
                   sequence,start_message,end_message,start_message_id,end_message_id,
                   start_block_index,end_block_index,importance FROM compartments WHERE id=?1",
        [id],
        |row| {
            let mut hash = Sha256::new();
            hash.update(b"mc-rescore-source-v1\0");
            for value in payload(row, 0)? {
                match value {
                    Value::Null => hash.update(b"N;"),
                    Value::Integer(n) => hash.update(format!("I{n};")),
                    Value::Text(s) => {
                        hash.update(format!("S{}:", s.len()));
                        hash.update(s);
                        hash.update(b";");
                    }
                    _ => return Err(rusqlite::Error::InvalidQuery),
                }
            }
            Ok(format!("{:x}", hash.finalize()))
        },
    )
}
