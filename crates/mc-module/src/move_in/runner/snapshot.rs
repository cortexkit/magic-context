use super::*;
use crate::context_db::StoredCompartment;
use crate::summary::dates::{search_time_near, summary_times, utc_day, Near, StoredTimes};
use crate::summary::stretch::{stretches, HistoryStretch};
use rusqlite::types::ValueRef;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

pub(super) struct Preview {
    summaries: Vec<StoredCompartment>,
    stretches: Vec<HistoryStretch>,
    tag_checkpoint: u64,
    queued: Option<closed::QueuedDrops>,
    owner: HeadOwner,
}

/// Whose first view a moved chat's is, and what says which memories it may
/// show.
pub(super) struct HeadOwner {
    pub project: Option<Project>,
    pub agent_id: Option<String>,
    pub memory_context: Option<crate::memory_profile::MemoryContext>,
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
    #[serde(skip)]
    pub(super) removed_search_rows: usize,
}

impl LateSource {
    pub(super) fn any(&self) -> bool {
        self.advanced || !self.rows.is_empty()
    }

    pub(super) fn attach(self, reply: &mut Moved) {
        reply.late_source_rows = self.rows;
        reply.source_advanced = self.advanced;
    }

    pub(super) fn record_carried_scores(&mut self, count: u64) {
        if count > 0 {
            *self
                .rows
                .entry("compartment_score_selections".into())
                .or_default() += count;
        }
    }

    pub(super) fn record_search_advance(&mut self, advanced: bool) {
        self.advanced |= advanced;
    }
}

pub(super) fn clean_late_source(
    conn: &Connection,
    (from, source): (&str, &str),
    target: &SessionRef,
    request: &MoveRequest,
    border: Option<i64>,
) -> Result<LateSource, String> {
    let closed_through = border.unwrap_or(0);
    let mut late = LateSource::default();
    let mut mids = HashSet::new();
    let mut ordinals = HashSet::new();
    for row in request.messages.iter().flatten() {
        if let Some(ordinal) = row.source_entry.flatten() {
            mids.insert(row.source_mid.as_deref().unwrap_or(&row.mid));
            ordinals.insert(ordinal as i64);
        }
    }
    if let Some(border) = border {
        late.advanced = stored_rows::advanced(conn, (from, source), border, &mids, &ordinals)?;
    } else if source != target.session {
        (late.advanced, late.removed_search_rows) =
            clean_mapped_search(conn, source, &mids, &ordinals)?;
    }
    for (table, owner, harness) in tables(conn)? {
        if border.is_some() && stored_rows::left_to_commit(&table) {
            continue;
        }
        if matches!(
            table.as_str(),
            "message_history_fts" | "message_fts_rowid_map"
        ) {
            continue;
        }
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
        if table == "compartment_score_revisions" {
            // A revision published after planning and its own selections
            // stay together under the old name, outside the prepared view.
            late.advanced = true;
        }
        let name = move_batches::quoted(&table);
        let owner = move_batches::quoted(&owner);
        let scope = if harness {
            "harness=?2"
        } else {
            "?2 IS NOT NULL"
        };
        let filter = format!("{owner}=?1 AND {scope}");
        let closed_fields = if closed_through > 0 {
            ", 'start_message','end_message','source_compartment_start','source_compartment_end'"
        } else {
            ""
        };
        let mut columns = conn
            .prepare(
                &format!("SELECT name FROM pragma_table_info(?1) WHERE name IN (
             'message_id','start_message_id','end_message_id','source_start_message_id','source_end_message_id',
             'message_ordinal','last_indexed_ordinal','save_ordinal'{closed_fields})"),
            )
            .map_err(sql_error)?;
        let fields = columns
            .query_map([&table], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        if !late.advanced && !fields.is_empty() {
            let closed_positions: Vec<_> = fields
                .iter()
                .map(|field| {
                    match field.as_str() {
                        "message_id" => Some("message_ordinal"),
                        "start_message_id" => Some("start_message"),
                        "end_message_id" => Some("end_message"),
                        "source_start_message_id" => Some("source_compartment_start"),
                        "source_end_message_id" => Some("source_compartment_end"),
                        _ => None,
                    }
                    .and_then(|ordinal| fields.iter().position(|field| field == ordinal))
                })
                .collect();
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
                            let closed = closed_positions[i].is_some_and(|position| {
                                row.get::<_, i64>(position)
                                    .is_ok_and(|ordinal| (1..=closed_through).contains(&ordinal))
                            });
                            !closed
                                && !mid.is_empty()
                                && std::str::from_utf8(mid).map_or(true, |mid| !mids.contains(mid))
                        }
                        ValueRef::Integer(ordinal) if field.ends_with("_ordinal") => {
                            ordinal != 0
                                && !(1..=closed_through).contains(&ordinal)
                                && !ordinals.contains(&ordinal)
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
            "message_history_source" | "message_history_index"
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
        let (low, high) = move_batches::search_skip_bounds(source);
        let mut stmt = conn
            .prepare(move_batches::SEARCH_SKIP_ROWS)
            .map_err(sql_error)?;
        let keys = stmt
            .query_map(params![low, high], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        for (key, value) in keys {
            let Some(names) = key
                .strip_prefix("message_index_skip:")
                .and_then(|value| serde_json::from_str::<[String; 2]>(value).ok())
            else {
                continue;
            };
            if names[0] == source {
                let closed = closed_through > 0
                    && serde_json::from_str::<Value>(&value)
                        .ok()
                        .and_then(|record| record["ordinal"].as_i64())
                        .is_some_and(|ordinal| (1..=closed_through).contains(&ordinal));
                late.advanced |= !closed && !mids.contains(names[1].as_str());
                conn.execute("DELETE FROM schema_migrations_meta WHERE key=?1", [&key])
                    .map_err(sql_error)?;
            }
        }
    }
    Ok(late)
}

fn clean_mapped_search(
    conn: &Connection,
    source: &str,
    mids: &HashSet<&str>,
    ordinals: &HashSet<i64>,
) -> Result<(bool, usize), String> {
    let mut statement = conn.prepare("SELECT m.message_ordinal, f.message_id FROM message_fts_rowid_map m
         LEFT JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id WHERE m.session_id=?1").map_err(sql_error)?;
    let rows = statement
        .query_map([source], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(sql_error)?;
    let mut advanced = false;
    for row in rows {
        let (ordinal, mid) = row.map_err(sql_error)?;
        advanced |=
            !ordinals.contains(&ordinal) || mid.as_deref().is_some_and(|mid| !mids.contains(mid));
    }
    // The map bounds the FTS lookups. A dangling map row does not grant
    // ownership of the physical rowid it points to.
    let removed = conn
        .execute(
            "DELETE FROM message_history_fts WHERE rowid IN (
         SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id=?1) AND session_id=?1",
            [source],
        )
        .map_err(sql_error)?;
    conn.execute(
        "DELETE FROM message_fts_rowid_map WHERE session_id=?1",
        [source],
    )
    .map_err(sql_error)?;
    Ok((advanced, removed))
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
        (timed, border): (&BTreeMap<i64, u64>, Option<i64>),
        queued: Option<closed::QueuedDrops>,
        owner: HeadOwner,
    ) -> Result<Self, String> {
        let before = ContextDb::read_compartments(conn, harness, session).map_err(head_error)?;
        let mut summaries = before.clone();
        // With closed history only the messages after the border are in
        // `timed`. The closed ones keep their numbers, and the few times the
        // headings need are looked up where the rows are.
        let closed = border
            .map(|border| Ok::<_, String>((source_name(conn, (harness, session), true)?, border)))
            .transpose()?;
        // The final renderer sees the mapped search-index times, not the
        // source ordinals or the destination's still-empty index.
        let timed_near = |near: Near| {
            let moved = |low: i64| {
                if low > near.high {
                    return None;
                }
                let mut range = timed.range(low..=near.high);
                let entry = if near.newest {
                    range.next_back()
                } else {
                    range.next()
                };
                entry.map(|(&ordinal, &time)| (ordinal, time))
            };
            let Some((stored, border)) = &closed else {
                return moved(near.low);
            };
            let kept = || {
                let high = near.high.min(*border);
                (near.low <= high)
                    .then(|| search_time_near(conn, stored, Near { high, ..near }))
                    .flatten()
            };
            let after = || moved(near.low.max(border + 1));
            if near.newest {
                after().or_else(kept)
            } else {
                kept().or_else(after)
            }
        };
        for summary in &mut summaries {
            numbering.preview_summary(summary)?;
            let dates = StoredTimes {
                saved: |_: Near| None,
                searched: &timed_near,
            };
            let nearest = summary_times(&dates, summary.start_message, summary.end_message);
            let day = |ordinal, fallback| {
                timed_near(Near {
                    low: ordinal,
                    high: ordinal,
                    newest: true,
                })
                .map(|(_, time)| time)
                .or(fallback)
                .and_then(utc_day)
            };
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
            // With closed history the list says it.
            tag_checkpoint: match &closed {
                Some(_) => 0,
                None => tag_floor(conn, harness, session)?.0,
            },
            queued,
            owner,
        })
    }

    pub(super) fn render(
        self,
        db: Arc<ContextDb>,
        config: &Config,
        request: &MoveRequest,
        progress: &Value,
        sealed: Option<&Sealed>,
    ) -> Result<PreparedView, String> {
        let SessionInputs {
            mut session,
            settings,
            cut,
        } = SessionInputs::new(db, config, request, progress, self.owner)?;
        let cut = cut.as_ref().map(|(n, mid)| (*n, mid.as_str()));
        let mut waiting = closed::QueuedDrops::new();
        let (view, closed) = if let Some(sealed) = sealed {
            let closed = &sealed.closed;
            // Closed messages aren't in the new harness, so the view must cut
            // at the border or later.
            if closed.border.is_some() && cut.is_none() {
                return Err("first_view_invalid: a closed move must have a cut".into());
            }
            let cut_through = cut.map_or(0, |(ordinal, _)| ordinal);
            let carried =
                closed_edits::carry(closed, cut_through, &self.queued.unwrap_or_default())
                    .map_err(|error| {
                        if error.starts_with("source_incomplete:") {
                            error
                        } else {
                            format!("first_view_invalid: {error}")
                        }
                    })?;
            waiting = carried.waiting;
            let edits_carried = carried.ops.len() as u64;
            let view = session.prepare_closed_move_view(
                &settings,
                cut,
                closed.border_cut(),
                self.summaries,
                &self.stretches,
                carried.ops,
            )?;
            closed_edits::check_view(&view, &closed.kept, cut, &request.rules)
                .map_err(|error| format!("first_view_invalid: {error}"))?;
            let counter = crate::count::Counter::for_model(Some(&format!(
                "{}/{}",
                request.model.provider, request.model.model
            )));
            let prompt_tokens =
                closed_edits::prompt_tokens(&view, &closed.kept, cut_through, counter);
            let usable = request
                .context_window
                .saturating_sub(request.output_reserve);
            if prompt_tokens > usable {
                return Err(format!("first_request_too_large: the first view needs at least {prompt_tokens} tokens, but the usable window is {usable}"));
            }
            (
                view,
                Some(ClosedStats {
                    edits_carried,
                    originals_restored: carried.restored,
                    prompt_tokens,
                }),
            )
        } else {
            (
                session.prepare_move_view(&settings, cut, self.summaries, &self.stretches)?,
                None,
            )
        };
        let mut durable = session.durable();
        durable.queued.extend(waiting);
        Ok(PreparedView {
            reply: Moved {
                view,
                tag_checkpoint: if sealed.is_some() {
                    request.list_tag_floor()
                } else {
                    self.tag_checkpoint.max(request.list_tag_floor())
                },
                warnings: Vec::new(),
                source_state_kept: Some(true),
                fallback_ranges: progress["fallback_ranges"].as_u64().unwrap_or(0),
                consolidated_blocks: progress["consolidated_blocks"].as_u64().unwrap_or(0),
                late_source_rows: Default::default(),
                source_advanced: false,
                closed,
            },
            durable,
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
        HeadOwner {
            project,
            agent_id,
            memory_context,
        }: HeadOwner,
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
        let root = project.as_ref().map(|project| project.root.clone());
        let route = Route {
            session: request.session.clone(),
            project,
            workdir: root.clone(),
            paying_agent: None,
            chat_scope: None,
            agent_id,
        };
        let mut session = Session::new(&route, &setup, features, Some(db));
        if let Some(context) = memory_context {
            session.set_memory_context(context);
        }
        let settings = config.resolve(
            root.as_deref(),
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

#[derive(Clone, Copy)]
pub(super) struct RowidTail(Option<i64>);

impl RowidTail {
    pub(super) fn filter(self) -> &'static str {
        if self.0.is_some() {
            " AND rowid>?3"
        } else {
            " AND rowid>=?3"
        }
    }

    pub(super) fn bound(self) -> i64 {
        self.0.unwrap_or(i64::MIN)
    }
}

struct ScannedRows {
    tail: RowidTail,
    ids: String,
}

struct Ownership {
    table: String,
    column: String,
    scope: &'static str,
    sql: String,
    scan: Option<ScannedRows>,
}

/// Hash actual values, including the rowids the executable plan will use.
/// Tables without a usable session index also remember the rows seen and
/// their table's highest rowid, so the transaction that starts the move
/// does not have to scan other chats' rows again.
pub(super) struct SourceStamp {
    version: i64,
    digest: [u8; 32],
    owners: Vec<Ownership>,
    linked_blocks: LinkedBlocks,
}

impl SourceStamp {
    pub(super) fn read(
        conn: &Connection,
        source: (&str, &str),
        target: (&str, &str),
        closed: bool,
    ) -> Result<Self, String> {
        let version = data_version(conn)?;
        let mut hash = Sha256::new();
        let mut owners = Vec::new();
        for (table, column, scoped) in tables(conn)? {
            // The search index can change during the move. The staged
            // writes check the current row owner and add destination
            // pointers only after the referenced rows have moved.
            if matches!(
                table.as_str(),
                "message_history_fts"
                    | "message_fts_rowid_map"
                    | "message_history_source"
                    | "message_history_index"
            ) || (closed && table == "tags")
            {
                continue;
            }
            let name = move_batches::quoted(&table);
            let owner = move_batches::quoted(&column);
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
                .map_err(sql_error)?;
            let (select, order) = if without_rowid {
                ("*", primary_order(conn, &table)?)
            } else {
                ("rowid,*", "rowid".into())
            };
            let sql = format!(
                "SELECT {select} FROM {name} WHERE {owner}=?1 AND {scope} ORDER BY {order}"
            );
            let dest_scope =
                destination_scope(conn, &table, &column, scoped, source.1 != target.1)?;
            let needs_bound = !without_rowid
                && (scans_table(conn, &sql, source)?
                    || scans_table(
                        conn,
                        &owner_exists_sql(&table, &column, dest_scope, None),
                        target,
                    )?);
            let mut ids = Vec::new();
            move_batches::hash_frame(&mut hash, table.as_bytes());
            read_rows(
                &mut hash,
                conn,
                &sql,
                params![source.1, source.0],
                needs_bound.then_some(&mut ids),
            )?;
            let scan = if needs_bound {
                let high = conn
                    .query_row(&format!("SELECT max(rowid) FROM {name}"), [], |row| {
                        row.get(0)
                    })
                    .map_err(sql_error)?;
                Some(ScannedRows {
                    tail: RowidTail(high),
                    ids: serde_json::to_string(&ids).expect("rowids serialize"),
                })
            } else {
                None
            };
            owners.push(Ownership {
                table,
                column,
                scope,
                sql,
                scan,
            });
        }
        let linked_blocks = LinkedBlocks::read(conn, source.1)?;
        indirect_fingerprint(&mut hash, conn, source.1, &linked_blocks)?;
        Ok(Self {
            version,
            digest: hash.finalize().into(),
            owners,
            linked_blocks,
        })
    }

    pub(super) fn tail(&self, table: &str, column: &str) -> Option<RowidTail> {
        self.owners
            .iter()
            .find(|owner| owner.table == table && owner.column == column)?
            .scan
            .as_ref()
            .map(|scan| scan.tail)
    }

    pub(super) fn revalidate(&self, conn: &Connection, source: (&str, &str)) -> Result<(), String> {
        // Our own staging commits do not change this connection's version.
        if data_version(conn)? == self.version {
            return Ok(());
        }
        let mut hash = Sha256::new();
        let changed =
            || "move_source_changed: the source changed while the move plan was staged".to_owned();
        for written in &self.owners {
            let Ownership {
                table,
                column,
                scope,
                sql,
                scan,
            } = written;
            move_batches::hash_frame(&mut hash, table.as_bytes());
            if let Some(scan) = scan {
                let name = move_batches::quoted(table);
                let query = format!("SELECT rowid,* FROM {name} WHERE rowid IN (SELECT value FROM json_each(?1)) ORDER BY rowid");
                append(&mut hash, conn, &query, [&scan.ids])?;
                if owner_exists(
                    conn,
                    &owner_exists_sql(table, column, scope, Some(scan.tail)),
                    source,
                    Some(scan.tail),
                )? {
                    return Err(changed());
                }
            } else {
                append(&mut hash, conn, sql, params![source.1, source.0])?;
            }
        }
        indirect_fingerprint(&mut hash, conn, source.1, &self.linked_blocks)?;
        if <[u8; 32]>::from(hash.finalize()) != self.digest {
            return Err(changed());
        }
        Ok(())
    }
}

fn data_version(conn: &Connection) -> Result<i64, String> {
    conn.pragma_query_value(None, "data_version", |row| row.get(0))
        .map_err(sql_error)
}

fn scans_table(
    conn: &Connection,
    sql: &str,
    (harness, session): (&str, &str),
) -> Result<bool, String> {
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .map_err(sql_error)?;
    let plans = stmt
        .query_map(params![session, harness], |row| row.get::<_, String>(3))
        .map_err(sql_error)?;
    for plan in plans {
        let plan = plan.map_err(sql_error)?;
        if plan.starts_with("SCAN ") && plan != "SCAN CONSTANT ROW" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn primary_order(conn: &Connection, table: &str) -> Result<String, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk")
        .map_err(sql_error)?;
    let keys = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    Ok(keys
        .iter()
        .map(|key| move_batches::quoted(key))
        .collect::<Vec<_>>()
        .join(","))
}

struct LinkedBlocks {
    ids: String,
    high: RowidTail,
}

impl LinkedBlocks {
    fn read(conn: &Connection, session: &str) -> Result<Self, String> {
        let ids = conn
            .prepare("SELECT id FROM memory_fact_blocks WHERE source_session_id=?1 ORDER BY id")
            .and_then(|mut s| {
                s.query_map([session], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(sql_error)?;
        let high = conn
            .query_row("SELECT max(id) FROM memory_fact_blocks", [], |row| {
                row.get(0)
            })
            .map_err(sql_error)?;
        Ok(Self {
            ids: serde_json::to_string(&ids).expect("block ids serialize"),
            high: RowidTail(high),
        })
    }

    fn query(&self) -> String {
        let tail = self.high.filter();
        // The link key starts with fact_id. Seek the publication's facts
        // first, then seek their links to this block by both key columns.
        format!("SELECT l.fact_id,l.block_id FROM memory_fact_blocks b
            CROSS JOIN memory_pending_facts f ON f.publication_id=b.publication_id
            CROSS JOIN memory_fact_block_links l ON l.fact_id=f.id AND l.block_id=b.id
            WHERE b.id IN (SELECT value FROM json_each(?1)
                           UNION ALL SELECT id FROM memory_fact_blocks WHERE source_session_id=?2{tail})
            AND b.source_session_id=?2 ORDER BY l.fact_id,l.block_id")
    }
}

pub(super) fn check_link_publications(conn: &Connection, session: &str) -> Result<(), String> {
    // Planning may scan links. The start transaction can seek them only
    // through the facts of each block's publication, which the historian
    // writes together with the evidence blocks.
    let crosses: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM memory_fact_block_links l
          JOIN memory_fact_blocks b ON b.id=l.block_id
          JOIN memory_pending_facts f ON f.id=l.fact_id
          WHERE b.source_session_id=?1 AND f.publication_id!=b.publication_id)",
            [session],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if crosses {
        return Err("fact_link_crosses_publications: the source has a fact-block link to a different publication".into());
    }
    Ok(())
}

fn indirect_fingerprint(
    hash: &mut Sha256,
    conn: &Connection,
    session: &str,
    blocks: &LinkedBlocks,
) -> Result<(), String> {
    let (low, high) = move_batches::search_skip_bounds(session);
    append(
        hash,
        conn,
        move_batches::SEARCH_SKIP_ROWS,
        params![low, high],
    )?;
    append(hash,conn,"SELECT id,source_candidate_provenance FROM primers WHERE instr(source_candidate_provenance,?1)>0 ORDER BY id",[session])?;
    append(hash,conn,"SELECT id,metadata_json FROM memories WHERE level='global' AND instr(metadata_json,?1)>0 ORDER BY id",[session])?;
    append(
        hash,
        conn,
        "SELECT * FROM rescore_items WHERE target_session_id=?1 AND state='pending' ORDER BY id",
        [session],
    )?;
    append(
        hash,
        conn,
        &blocks.query(),
        params![blocks.ids, session, blocks.high.bound()],
    )
}

fn append(
    hash: &mut Sha256,
    conn: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
) -> Result<(), String> {
    read_rows(hash, conn, sql, values, None)
}

fn read_rows(
    hash: &mut Sha256,
    conn: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
    mut ids: Option<&mut Vec<i64>>,
) -> Result<(), String> {
    let run = || -> rusqlite::Result<()> {
        let mut statement = conn.prepare(sql)?;
        let columns = statement.column_count();
        let mut rows = statement.query(values)?;
        while let Some(row) = rows.next()? {
            if let Some(ids) = &mut ids {
                ids.push(row.get(0)?);
            }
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

#[cfg(test)]
mod indirect_query_tests {
    use super::*;

    fn explain(conn: &Connection, sql: &str, values: impl rusqlite::Params) -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(values, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn fact_link_fingerprint_seeks_facts_and_links_and_includes_new_blocks() {
        let conn = ContextDb::fresh_in_memory();
        conn.execute_batch("INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES
            ('ours','project','chat'),('theirs','project','other-chat');
            INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
            VALUES ('ours','chat',1,1,'user','[]','first');").unwrap();
        let planned = LinkedBlocks::read(&conn, "chat").unwrap();
        conn.execute_batch("INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
            VALUES ('ours','chat',2,2,'user','[]','new'),('theirs','other-chat',2,2,'user','[]','other');
            INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
            VALUES ('project','ours',1,'architecture','one'),('project','theirs',1,'architecture','two');
            INSERT INTO memory_fact_block_links(fact_id,block_id) VALUES (1,1),(1,2),(2,3);").unwrap();
        let sql = planned.query();
        let links = conn
            .prepare(&sql)
            .unwrap()
            .query_map(params![planned.ids, "chat", planned.high.bound()], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(links, [(1, 1), (1, 2)]);
        let plan = explain(
            &conn,
            &sql,
            params![planned.ids, "chat", planned.high.bound()],
        );
        eprintln!("Fact-block link plan: {plan:?}");
        assert!(plan.iter().any(|line| line.starts_with("SEARCH f USING") && line.contains("publication_id=?")), "{plan:?}");
        assert!(
            plan.iter().any(|line| line.starts_with("SEARCH l USING")
                && line.contains("fact_id=? AND block_id=?")),
            "{plan:?}"
        );
    }

    #[test]
    fn skip_markers_seek_an_exact_key_range_for_the_escaped_session() {
        let conn = ContextDb::fresh_in_memory();
        let session = "chat\"_%\\中";
        let key = |id: &str| format!("message_index_skip:{}", serde_json::json!([id, "m"]));
        for owner in [
            session,
            &format!("{session}-suffix"),
            &format!("prefix-{session}"),
        ] {
            conn.execute(
                "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,'{}')",
                [key(owner)],
            )
            .unwrap();
        }
        let (low, high) = move_batches::search_skip_bounds(session);
        let sql = move_batches::SEARCH_SKIP_ROWS;
        let keys = conn
            .prepare(sql)
            .unwrap()
            .query_map(params![low, high], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(keys, [key(session)]);
        let plan = explain(&conn, sql, params![low, high]);
        eprintln!("Skip-marker plan: {plan:?}");
        assert!(
            plan.iter().any(
                |line| line.starts_with("SEARCH schema_migrations_meta USING")
                    && line.contains("key>? AND key<?")
            ),
            "{plan:?}"
        );
    }
}
