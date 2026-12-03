use super::*;
use crate::context_db::StoredCompartment;
use crate::summary::stretch::{stretches, HistoryStretch};
use rusqlite::types::ValueRef;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

pub(super) struct Preview {
    summaries: Vec<StoredCompartment>,
    stretches: Vec<HistoryStretch>,
    tag_checkpoint: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PreparedView {
    pub reply: Moved,
    pub durable: crate::store::Durable,
    pub moved_at: u64,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct LateSource {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    rows: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    advanced: bool,
}

impl LateSource {
    pub(super) fn any(&self) -> bool {
        self.advanced || !self.rows.is_empty()
    }

    pub(super) fn attach(self, reply: &mut Moved) {
        reply.late_source_rows = self.rows;
        reply.source_advanced = self.advanced;
    }
}

pub(super) fn clean_late_source(
    conn: &Connection,
    (from, source): (&str, &str),
    target: &SessionRef,
    request: &MoveRequest,
) -> Result<LateSource, String> {
    let mut late = LateSource::default();
    let mut mids = HashSet::new();
    let mut ordinals = HashSet::new();
    for row in request.messages.iter().flatten() {
        if let Some(ordinal) = row.source_entry.flatten() {
            mids.insert(row.source_mid.as_deref().unwrap_or(&row.mid));
            ordinals.insert(ordinal as i64);
        }
    }
    for (table, owner, harness) in tables(conn)? {
        if !harness && source == target.session {
            // A harness-only move with the same ids shares its FTS rows
            // and rowid map with the destination. A worker indexing one
            // of those messages is indexing the destination chat too.
            continue;
        }
        let count = source_row_count(conn, &table, &owner, harness, from, source)?;
        if count == 0 {
            continue;
        }
        let name = move_batches::quoted(&table);
        let owner = move_batches::quoted(&owner);
        let scope = if harness {
            "harness=?2"
        } else {
            "?2 IS NOT NULL"
        };
        let filter = format!("{owner}=?1 AND {scope}");
        let mut columns = conn
            .prepare(
                "SELECT name FROM pragma_table_info(?1) WHERE name IN (
            'message_id','start_message_id','end_message_id','source_start_message_id','source_end_message_id',
            'message_ordinal','last_indexed_ordinal','save_ordinal')",
            )
            .map_err(sql_error)?;
        let fields = columns
            .query_map([&table], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        if !late.advanced && !fields.is_empty() {
            let select = fields
                .iter()
                .map(|field| move_batches::quoted(field))
                .collect::<Vec<_>>()
                .join(",");
            let mut rows = conn
                .prepare(&format!("SELECT {select} FROM {name} WHERE {filter}"))
                .map_err(sql_error)?;
            let mut values = rows.query(params![source, from]).map_err(sql_error)?;
            'rows: while let Some(row) = values.next().map_err(sql_error)? {
                for (i, field) in fields.iter().enumerate() {
                    let unknown = match row.get_ref(i).map_err(sql_error)? {
                        ValueRef::Text(mid) => {
                            !mid.is_empty()
                                && std::str::from_utf8(mid).map_or(true, |mid| !mids.contains(mid))
                        }
                        ValueRef::Integer(ordinal) if field.ends_with("_ordinal") => {
                            ordinal != 0 && !ordinals.contains(&ordinal)
                        }
                        _ => false,
                    };
                    if unknown {
                        late.advanced = true;
                        break 'rows;
                    }
                }
            }
        }
        if matches!(
            table.as_str(),
            "message_history_fts"
                | "message_history_source"
                | "message_fts_rowid_map"
                | "message_history_index"
        ) {
            conn.execute(
                &format!("DELETE FROM {name} WHERE {filter}"),
                params![source, from],
            )
            .map_err(sql_error)?;
        } else {
            *late.rows.entry(table).or_default() += count as u64;
        }
    }
    if source != target.session {
        let mut stmt = conn
            .prepare("SELECT key FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%'")
            .map_err(sql_error)?;
        let keys = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        for key in keys {
            let Some(names) = key
                .strip_prefix("message_index_skip:")
                .and_then(|value| serde_json::from_str::<[String; 2]>(value).ok())
            else {
                continue;
            };
            if names[0] == source {
                late.advanced |= !mids.contains(names[1].as_str());
                conn.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [&key])
                    .map_err(sql_error)?;
            }
        }
    }
    Ok(late)
}

fn sql_error(error: rusqlite::Error) -> String {
    error.to_string()
}

impl Preview {
    pub(super) fn read(
        conn: &Connection,
        (harness, session): (&str, &str),
        numbering: &Numbering,
        progress: &Value,
        timed: &BTreeMap<i64, u64>,
    ) -> Result<Self, String> {
        let before = ContextDb::read_compartments(conn, harness, session).map_err(head_error)?;
        let mut summaries = before.clone();
        for summary in &mut summaries {
            numbering.preview_summary(summary)?;
            // The final renderer sees the mapped search-index times, not
            // the source ordinals or the destination's still-empty index.
            use crate::summary::dates::{summary_times, utc_day, Near, StoredTimes};
            let dates = StoredTimes {
                saved: |_: Near| None,
                searched: |near: Near| {
                    if near.low > near.high {
                        return None;
                    }
                    let mut range = timed.range(near.low..=near.high);
                    let entry = if near.newest {
                        range.next_back()
                    } else {
                        range.next()
                    };
                    entry.map(|(&ordinal, &time)| (ordinal, time))
                },
            };
            let nearest = summary_times(&dates, summary.start_message, summary.end_message);
            let day =
                |ordinal, fallback| timed.get(&ordinal).copied().or(fallback).and_then(utc_day);
            let start = day(summary.start_message, nearest.map(|(first, _)| first));
            let end = day(summary.end_message, nearest.map(|(_, last)| last));
            if start.is_some() && end.is_some() {
                summary.start_date = start;
                summary.end_date = end;
            }
        }
        let mut stretches = stretches(conn, harness, session).map_err(head_error)?;
        if let Some(first) = progress["first_stale_stretch"].as_i64() {
            stretches.retain(|stretch| stretch.stretch_index < first);
        }
        for stretch in &mut stretches {
            numbering.preview_stretch(stretch, &before, &summaries)?;
        }
        Ok(Self {
            summaries,
            stretches,
            tag_checkpoint: tag_floor(conn, harness, session)?.0,
        })
    }

    pub(super) fn render(
        self,
        db: Arc<ContextDb>,
        config: &Config,
        request: &MoveRequest,
        progress: &Value,
    ) -> Result<PreparedView, String> {
        let SessionInputs {
            mut session,
            settings,
            cut,
        } = SessionInputs::new(db, config, request, progress)?;
        let view = session.prepare_move_view(
            &settings,
            cut.as_ref().map(|(n, mid)| (*n, mid.as_str())),
            self.summaries,
            &self.stretches,
        )?;
        Ok(PreparedView {
            reply: Moved {
                view,
                tag_checkpoint: self.tag_checkpoint.max(request.tag_floor.unwrap_or(0)),
                warnings: Vec::new(),
                source_state_kept: Some(true),
                fallback_ranges: progress["fallback_ranges"].as_u64().unwrap_or(0),
                consolidated_blocks: progress["consolidated_blocks"].as_u64().unwrap_or(0),
                late_source_rows: Default::default(),
                source_advanced: false,
            },
            durable: session.durable(),
            moved_at: request.now,
        })
    }
}

fn head_error(error: impl std::fmt::Display) -> String {
    format!("history_head_unavailable: reading move head: {error}")
}

pub(super) struct SessionInputs {
    pub session: Session,
    pub settings: crate::pass::Settings,
    pub cut: Option<(u64, String)>,
}

impl SessionInputs {
    pub(super) fn new(
        db: Arc<ContextDb>,
        config: &Config,
        request: &MoveRequest,
        progress: &Value,
    ) -> Result<Self, String> {
        let features = preset::features(&request.preset)
            .ok_or_else(|| format!("unknown preset `{}`", request.preset))?;
        let setup = SetupRequest::new(
            request.preset.clone(),
            request.model.clone(),
            request.context_window,
            request.output_reserve,
            request.rules.clone(),
            Vec::new(),
            request.now,
        )
        .with_newest(request.newest.clone());
        let route = Route {
            session: request.session.clone(),
            project: request.project.clone(),
            workdir: request.project.as_ref().map(|p| p.root.clone()),
            agent_id: None,
        };
        let session = Session::new(&route, &setup, features, Some(db));
        let settings = config.resolve(
            request.project.as_ref().map(|p| p.root.as_str()),
            &format!("{}/{}", request.model.provider, request.model.model),
            request
                .context_window
                .saturating_sub(request.output_reserve),
        );
        let cut =
            serde_json::from_value(progress["cut"].clone()).map_err(|error| error.to_string())?;
        Ok(Self {
            session,
            settings,
            cut,
        })
    }
}

/// Hash actual values (and rowids used by the executable plan), not just
/// counts. This catches a publisher replacing a row while staging yields.
pub(super) fn fingerprint(
    conn: &Connection,
    (harness, session): (&str, &str),
) -> Result<[u8; 32], String> {
    let mut hash = Sha256::new();
    for (table, owner, scoped) in tables(conn)? {
        move_batches::hash_frame(&mut hash, table.as_bytes());
        let name = move_batches::quoted(&table);
        let owner = move_batches::quoted(&owner);
        let scope = if scoped {
            "harness=?2"
        } else {
            "?2 IS NOT NULL"
        };
        let without_rowid: bool = conn
            .query_row(
                "SELECT wr FROM pragma_table_list WHERE name=?1",
                [&table],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let (select, order) = if without_rowid {
            let mut statement = conn
                .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk")
                .map_err(|error| error.to_string())?;
            let keys = statement
                .query_map([&table], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            (
                "*",
                keys.iter()
                    .map(|key| move_batches::quoted(key))
                    .collect::<Vec<_>>()
                    .join(","),
            )
        } else {
            ("rowid,*", "rowid".into())
        };
        append(
            &mut hash,
            conn,
            &format!("SELECT {select} FROM {name} WHERE {owner}=?1 AND {scope} ORDER BY {order}"),
            params![session, harness],
        )?;
    }
    append(&mut hash,conn,"SELECT key,value FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%' AND instr(key,?1)>0 ORDER BY key", [session])?;
    append(&mut hash,conn,"SELECT id,source_candidate_provenance FROM primers WHERE instr(source_candidate_provenance,?1)>0 ORDER BY id",[session])?;
    append(&mut hash,conn,"SELECT id,metadata_json FROM memories WHERE level='global' AND instr(metadata_json,?1)>0 ORDER BY id",[session])?;
    append(
        &mut hash,
        conn,
        "SELECT * FROM rescore_items WHERE target_session_id=?1 AND state='pending' ORDER BY id",
        [session],
    )?;
    append(&mut hash,conn,"SELECT l.fact_id,l.block_id FROM memory_fact_blocks b JOIN memory_fact_block_links l ON l.block_id=b.id WHERE b.source_session_id=?1 ORDER BY l.fact_id,l.block_id",[session])?;
    Ok(hash.finalize().into())
}

fn append(
    hash: &mut Sha256,
    conn: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
) -> Result<(), String> {
    let run = || -> rusqlite::Result<()> {
        let mut statement = conn.prepare(sql)?;
        let columns = statement.column_count();
        let mut rows = statement.query(values)?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                match row.get_ref(column)? {
                    ValueRef::Null => hash.update([0]),
                    ValueRef::Integer(value) => {
                        hash.update([1]);
                        hash.update(value.to_le_bytes());
                    }
                    ValueRef::Real(value) => {
                        hash.update([2]);
                        hash.update(value.to_bits().to_le_bytes());
                    }
                    ValueRef::Text(value) => {
                        hash.update([3]);
                        move_batches::hash_frame(hash, value);
                    }
                    ValueRef::Blob(value) => {
                        hash.update([4]);
                        move_batches::hash_frame(hash, value);
                    }
                }
            }
        }
        hash.update([5]);
        Ok(())
    };
    run().map_err(|error| error.to_string())
}
