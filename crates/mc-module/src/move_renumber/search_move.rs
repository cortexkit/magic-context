use super::{Failure, Rewrite, Step};
use crate::move_batches::{self, SearchRow};
use crate::storage_name::StorageName;
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, HashSet};

type SearchMap = HashMap<i64, Option<i64>>;

impl Rewrite<'_> {
    pub(super) fn search_map(&self) -> rusqlite::Result<SearchMap> {
        self.conn.prepare(
            "SELECT fts_rowid,message_time_ms FROM message_fts_rowid_map WHERE session_id=?1 ORDER BY message_ordinal",
        )?.query_map([self.session], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
    }

    fn search_destination(&self, mid: &str) -> Option<(u64, bool)> {
        if let Some(entry) = self.numbering.entry_of(mid).flatten() {
            return Some((entry, false));
        }
        let ordinal = self.numbering.source_by_mid.get(mid)?;
        self.numbering
            .merged
            .get(ordinal)
            .map(|&entry| (entry, true))
    }

    pub(super) fn translated_search(
        &self,
        (harness, session): (&str, &str),
        rows: Vec<SearchRow>,
        mapped: SearchMap,
    ) -> Step {
        // Prefer the mapped FTS row for each source message. A leftover with
        // no mapped replacement is still that message's searchable text.
        let mut current = HashMap::<&str, &SearchRow>::new();
        for row in &rows {
            if mapped.contains_key(&row.id) && self.numbering.left_out_by_runner(row.ordinal) {
                continue;
            }
            let kept = current.entry(&row.mid).or_insert(row);
            if (mapped.contains_key(&row.id), row.id) > (mapped.contains_key(&kept.id), kept.id) {
                *kept = row;
            }
        }
        let mut groups = BTreeMap::<u64, Vec<(bool, i64, &SearchRow)>>::new();
        for (mid, row) in current {
            if let Some((entry, merged)) = self.search_destination(mid) {
                let ordinal = self
                    .numbering
                    .source_by_mid
                    .get(mid)
                    .copied()
                    .unwrap_or(i64::MAX);
                groups
                    .entry(entry)
                    .or_default()
                    .push((merged, ordinal, row));
            }
        }
        let mut survivors = BTreeMap::new();
        let mut joined = BTreeMap::new();
        self.plan.phase(move_batches::FTS_PHASE);
        for (entry, mut pieces) in groups {
            // Preserve a retained message's rowid and timestamp in preference
            // to a merged source's, but join text in source transcript order.
            let &(merged, _, survivor) = pieces
                .iter()
                .min_by_key(|&&(merged, ordinal, row)| (merged, ordinal, row.id))
                .expect("group has a search row");
            let mid = self.numbering.destination_mid(entry as i64);
            if merged || pieces.len() > 1 {
                pieces.sort_unstable_by_key(|&(_, ordinal, row)| (ordinal, row.id));
                let mut text = Vec::<String>::with_capacity(pieces.len());
                for (_, _, row) in pieces {
                    text.push(self.conn.query_row(
                        "SELECT content FROM message_history_fts WHERE rowid=?1",
                        [row.id],
                        |row| row.get(0),
                    )?);
                }
                let text = text.join("\n");
                let role: String = self.conn.query_row(
                    "SELECT role FROM message_history_fts WHERE rowid=?1",
                    [survivor.id],
                    |row| row.get(0),
                )?;
                joined.insert(
                    entry,
                    (
                        crate::search::messages::content_hash(&crate::cjk::original(&text)),
                        role,
                    ),
                );
                let text = crate::cjk::cjk_split(&text);
                self.plan.execute_search(
                    move_batches::FTS_REKEY_CONTENT,
                    params![
                        session,
                        entry as i64,
                        mid,
                        text.as_ref(),
                        survivor.id,
                        self.session,
                        survivor.mid,
                        survivor.ordinal
                    ],
                    text.len(),
                )?;
            } else {
                self.plan.execute_search(
                    move_batches::FTS_REKEY,
                    params![
                        session,
                        entry as i64,
                        mid,
                        survivor.id,
                        self.session,
                        survivor.mid,
                        survivor.ordinal
                    ],
                    survivor.body_bytes,
                )?;
            }
            survivors.insert(entry, survivor.id);
        }
        let kept: HashSet<_> = survivors.values().copied().collect();
        for SearchRow {
            id, mid, ordinal, ..
        } in rows
        {
            if !kept.contains(&id) {
                self.plan.execute_search(
                    move_batches::FTS_DELETE,
                    params![id, self.session, mid, ordinal],
                    0,
                )?;
            }
        }
        self.stats.borrow_mut()["search_rows"] = survivors.len().into();

        self.plan.phase("renumber/message_fts_rowid_map/delete");
        // Delete only the source session's maps. In particular a dangling
        // map is not evidence that the FTS row belongs to this session.
        let ids: Vec<(i64, i64, i64)> = self
            .conn
            .prepare("SELECT rowid,fts_rowid,message_ordinal FROM message_fts_rowid_map WHERE session_id=?1 ORDER BY rowid")?
            .query_map([self.session], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (id, fts_rowid, ordinal) in ids {
            // If the source's search indexer replaced a pointer, leave the
            // replacement reachable for the final old-session cleanup.
            self.plan.execute(
                "DELETE FROM message_fts_rowid_map WHERE rowid=?1 AND session_id=?2 AND fts_rowid=?3 AND message_ordinal=?4
                 AND NOT EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?3 AND session_id=?2)",
                params![id, self.session, fts_rowid, ordinal],
            )?;
        }
        self.plan.phase("renumber/message_fts_rowid_map/insert");
        for (&entry, &id) in &survivors {
            let time = mapped.get(&id).copied().flatten();
            self.plan.note_moved_time(entry as i64, time);
            self.plan.execute(
                "INSERT INTO message_fts_rowid_map (session_id,message_ordinal,fts_rowid,message_time_ms)
                 SELECT ?1,?2,?3,?4 WHERE EXISTS (
                     SELECT 1 FROM message_history_fts WHERE rowid=?3 AND session_id=?1 AND message_ordinal=?2 AND message_id=?5)",
                params![session, entry as i64, id, time, self.numbering.destination_mid(entry as i64)],
            )?;
        }
        self.translated_search_source((harness, session), &survivors, joined)?;
        self.search_skips(Some((harness, session)))
    }

    /// A move with closed history changes none of these rows (the module
    /// comment of `move_in/runner/stored_rows.rs` has the reason). It reads
    /// the rows after the border, to refuse a list that is behind the index
    /// and to date the summaries that end there, and moves the markers of
    /// messages too large to index.
    pub(super) fn closed_search(&self, border: i64) -> Step {
        let stored = crate::move_in::source_name(self.conn, (self.harness, self.session), true)
            .map_err(Failure)?;
        let through = crate::storage_name::rows_through(self.conn, &stored)?;
        // Rows an undo left above the dirty mark can have numbers the list
        // doesn't have. That is no fault of the list.
        let clean = crate::storage_name::clean_through(self.conn, &stored)?;
        let tail = params![stored.id(), stored.harness(), border, through];
        let mut messages = BTreeMap::<i64, Option<i64>>::new();
        let mut maps = self.conn.prepare(
            "SELECT message_ordinal,message_time_ms FROM message_fts_rowid_map
              WHERE session_id=?1 AND ?2 IS NOT NULL AND message_ordinal>?3 AND message_ordinal<=?4",
        )?;
        let mut maps = maps.query(tail)?;
        while let Some(row) = maps.next()? {
            let ordinal = row.get(0)?;
            if ordinal <= clean {
                self.check_position("message_fts_rowid_map", ordinal)?;
            }
            messages.insert(ordinal, row.get(1)?);
        }
        let mut sources = self.conn.prepare(
            "SELECT message_ordinal,message_id,normalized_content_hash FROM message_history_source
              WHERE session_id=?1 AND harness=?2 AND message_ordinal>?3 AND message_ordinal<=?4",
        )?;
        let mut sources = sources.query(tail)?;
        let no_text = crate::search::messages::content_hash("");
        while let Some(row) = sources.next()? {
            let ordinal = row.get(0)?;
            if ordinal <= clean {
                self.check_position("message_history_source", ordinal)?;
            }
            if self.numbering.mid(ordinal) != Some(row.get::<_, String>(1)?.as_str()) {
                messages.remove(&ordinal);
            } else if row.get::<_, String>(2)? != no_text {
                // An old plugin's row can have text and no entry in the map.
                messages.entry(ordinal).or_insert(None);
            }
        }
        // Several messages can become one. It is dated by the message whose
        // place it took, else by the first of the merged ones that has text.
        let mut dated = BTreeMap::<u64, ((bool, i64), Option<i64>)>::new();
        for (ordinal, time) in messages {
            let own = self.numbering.at(ordinal).and_then(|message| message.entry);
            let merged = self.numbering.merged.get(&ordinal).copied();
            let Some(entry) = own.or(merged) else {
                continue;
            };
            let candidate = ((own.is_none(), ordinal), time);
            let kept = dated.entry(entry).or_insert(candidate);
            if candidate.0 < kept.0 {
                *kept = candidate;
            }
        }
        for (entry, (_, time)) in dated {
            self.plan.note_moved_time(entry as i64, time);
        }
        self.search_skips(self.destination)
    }

    fn translated_search_source(
        &self,
        (harness, session): (&str, &str),
        survivors: &BTreeMap<u64, i64>,
        mut joined: BTreeMap<u64, (String, String)>,
    ) -> Step {
        let sources = move_batches::search_source_rows(
            self.conn,
            &StorageName::own(self.harness, self.session),
        )?;
        let mut kept = BTreeMap::<u64, (bool, i64, &SearchRow)>::new();
        for row in &sources {
            if self.numbering.left_out_by_runner(row.ordinal) {
                continue;
            }
            if let Some((entry, merged)) = self.search_destination(&row.mid) {
                let ordinal = self
                    .numbering
                    .source_by_mid
                    .get(&row.mid)
                    .copied()
                    .unwrap_or(i64::MAX);
                let contender = (merged, ordinal, row);
                let winner = kept.entry(entry).or_insert(contender);
                if (merged, ordinal, row.id) < (winner.0, winner.1, winner.2.id) {
                    *winner = contender;
                }
            }
        }
        let ids: HashSet<_> = kept.values().map(|&(_, _, row)| row.id).collect();
        self.plan.phase("renumber/message_history_source/delete");
        for SearchRow {
            id, mid, ordinal, ..
        } in &sources
        {
            if !ids.contains(id) {
                self.plan.execute(
                    "DELETE FROM message_history_source WHERE rowid=?1 AND session_id=?2 AND harness=?3 AND message_id=?4 AND message_ordinal=?5",
                    params![id, self.session, self.harness, mid, ordinal],
                )?;
            }
        }
        // The metadata's primary key has no harness. In a same-id harness
        // change, park ids first so a destination id can reuse a source id.
        let mut parked = HashMap::new();
        if self.session == session {
            let all = self
                .conn
                .prepare(
                    "SELECT message_id,harness FROM message_history_source WHERE session_id=?1",
                )?
                .query_map([session], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let new_ids: HashSet<_> = kept
                .keys()
                .chain(joined.keys())
                .filter_map(|&entry| self.numbering.destination_mid(entry as i64))
                .collect();
            for (mid, owner) in &all {
                if owner != self.harness && new_ids.contains(mid.as_str()) {
                    return Err(Failure(format!(
                        "target_exists: message history id {mid} belongs to {owner}/{session}"
                    )));
                }
            }
            let mut prefix = "\0move:".to_owned();
            while all.iter().any(|(mid, _)| mid.starts_with(&prefix))
                || new_ids.iter().any(|mid| mid.starts_with(&prefix))
            {
                prefix.push(':');
            }
            self.plan.phase("renumber/message_history_source/park");
            for (&entry, &(_, _, row)) in &kept {
                if self.numbering.destination_mid(entry as i64) != Some(row.mid.as_str()) {
                    let mid = format!("{prefix}{}", row.id);
                    self.plan.execute(
                        "UPDATE message_history_source SET message_id=?1 WHERE rowid=?2 AND session_id=?3 AND harness=?4 AND message_id=?5 AND message_ordinal=?6",
                        params![mid, row.id, self.session, self.harness, row.mid, row.ordinal],
                    )?;
                    parked.insert(row.id, mid);
                }
            }
        }
        self.plan.phase("renumber/message_history_source");
        let mut count = kept.len();
        for (entry, (merged, _, row)) in kept {
            let mid = self.numbering.destination_mid(entry as i64);
            let fts_rowid = survivors.get(&entry);
            let old_mid = parked.get(&row.id).unwrap_or(&row.mid);
            // If a planned search row did not make it to the destination,
            // do not carry a matching source digest that would make Setup's
            // reconcile think the entry already has searchable text.
            // Combined text has no runner digest. An empty version forces
            // reconciliation to replace it, instead of appending to it.
            if let Some((hash, role)) = joined.remove(&entry) {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4,source_version='',normalized_content_hash=?5,role=?6
                     WHERE rowid=?7 AND session_id=?8 AND harness=?9 AND message_id=?11 AND message_ordinal=?12
                     AND (?10 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?10 AND session_id=?1 AND message_id=?3 AND message_ordinal=?4))",
                     params![session, harness, mid, entry as i64, hash, role, row.id,self.session,self.harness,fts_rowid,old_mid,row.ordinal],
                )?;
            } else if merged {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4,source_version=''
                     WHERE rowid=?5 AND session_id=?6 AND harness=?7 AND message_id=?9 AND message_ordinal=?10
                     AND (?8 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?8 AND session_id=?1 AND message_id=?3 AND message_ordinal=?4))",
                     params![session, harness, mid, entry as i64, row.id,self.session,self.harness,fts_rowid,old_mid,row.ordinal],
                )?;
            } else {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4
                     WHERE rowid=?5 AND session_id=?6 AND harness=?7 AND message_id=?9 AND message_ordinal=?10
                     AND (?8 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?8 AND session_id=?1 AND message_id=?3 AND message_ordinal=?4))",
                     params![session, harness, mid, entry as i64, row.id,self.session,self.harness,fts_rowid,old_mid,row.ordinal],
                )?;
            }
        }
        for (entry, (hash, role)) in joined {
            self.plan.execute(
                "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 SELECT ?1,?2,?3,?4,'',?5,?6,0 WHERE EXISTS (
                     SELECT 1 FROM message_history_fts WHERE rowid=?7 AND session_id=?1 AND message_id=?3 AND message_ordinal=?4)",
                params![session, harness, self.numbering.destination_mid(entry as i64), entry as i64, hash, role,survivors.get(&entry)],
            )?;
            count += 1;
        }
        self.stats.borrow_mut()["source_rows"] = count.into();
        Ok(())
    }
}
