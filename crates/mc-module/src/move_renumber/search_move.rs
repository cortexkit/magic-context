use super::{Failure, Rewrite, Step};
use crate::move_batches;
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
        rows: Vec<(i64, String)>,
        mapped: SearchMap,
    ) -> Step {
        // Prefer the mapped FTS row for each source message. A leftover with
        // no mapped replacement is still that message's searchable text.
        let mut current = HashMap::<&str, i64>::new();
        for (rowid, mid) in &rows {
            let kept = current.entry(mid.as_str()).or_insert(*rowid);
            if (mapped.contains_key(rowid), *rowid) > (mapped.contains_key(kept), *kept) {
                *kept = *rowid;
            }
        }
        let mut groups = BTreeMap::<u64, Vec<(bool, i64, i64)>>::new();
        for (mid, id) in current {
            if let Some((entry, merged)) = self.search_destination(mid) {
                let ordinal = self
                    .numbering
                    .source_by_mid
                    .get(mid)
                    .copied()
                    .unwrap_or(i64::MAX);
                groups.entry(entry).or_default().push((merged, ordinal, id));
            }
        }
        let mut survivors = BTreeMap::new();
        let mut joined = BTreeMap::new();
        self.plan.phase("renumber/message_history_fts");
        for (entry, mut pieces) in groups {
            // Preserve a retained message's rowid and timestamp in preference
            // to a merged source's, but join text in source transcript order.
            let &(merged, _, survivor) = pieces.iter().min().expect("group has a search row");
            let mid = self.numbering.destination_mid(entry as i64);
            if merged || pieces.len() > 1 {
                pieces.sort_unstable_by_key(|&(_, ordinal, id)| (ordinal, id));
                let mut text = Vec::<String>::with_capacity(pieces.len());
                for (_, _, rowid) in pieces {
                    text.push(self.conn.query_row(
                        "SELECT content FROM message_history_fts WHERE rowid=?1",
                        [rowid],
                        |row| row.get(0),
                    )?);
                }
                let text = text.join("\n");
                let role: String = self.conn.query_row(
                    "SELECT role FROM message_history_fts WHERE rowid=?1",
                    [survivor],
                    |row| row.get(0),
                )?;
                joined.insert(entry, (crate::search::messages::content_hash(&text), role));
                self.plan.execute(
                    "UPDATE message_history_fts SET session_id=?1,message_ordinal=?2,message_id=?3,content=?4 WHERE rowid=?5 AND session_id=?6",
                    params![session, entry as i64, mid, text, survivor,self.session],
                )?;
            } else {
                self.plan.execute(
                    "UPDATE message_history_fts SET session_id=?1, message_ordinal=?2, message_id=?3 WHERE rowid=?4 AND session_id=?5",
                    params![session, entry as i64, mid, survivor,self.session],
                )?;
            }
            survivors.insert(entry, survivor);
        }
        let kept: HashSet<_> = survivors.values().copied().collect();
        for (id, _) in rows {
            if !kept.contains(&id) {
                self.plan.execute(
                    "DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2",
                    params![id, self.session],
                )?;
            }
        }
        self.stats.borrow_mut()["search_rows"] = survivors.len().into();

        self.plan.phase("renumber/message_fts_rowid_map/delete");
        // Delete only the source session's maps. In particular a dangling
        // map is not evidence that the FTS row belongs to this session.
        let ids: Vec<(i64,i64)> = self
            .conn
            .prepare("SELECT rowid,fts_rowid FROM message_fts_rowid_map WHERE session_id=?1 ORDER BY rowid")?
            .query_map([self.session], |row| Ok((row.get(0)?,row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, fts_rowid) in ids {
            // If the source's search indexer replaced a pointer, leave the
            // replacement reachable for the final old-session cleanup.
            self.plan.execute(
                "DELETE FROM message_fts_rowid_map WHERE rowid=?1 AND session_id=?2 AND fts_rowid=?3",
                params![id,self.session,fts_rowid],
            )?;
        }
        self.plan.phase("renumber/message_fts_rowid_map/insert");
        for (&entry, &id) in &survivors {
            let time = mapped.get(&id).copied().flatten();
            self.plan.note_moved_time(entry as i64, time);
            self.plan.execute(
                "INSERT INTO message_fts_rowid_map (session_id,message_ordinal,fts_rowid,message_time_ms)
                 SELECT ?1,?2,?3,?4 WHERE EXISTS (
                     SELECT 1 FROM message_history_fts WHERE rowid=?3 AND session_id=?1)",
                params![session, entry as i64, id, time],
            )?;
        }
        self.translated_search_source((harness, session), &survivors, joined)?;
        self.search_skips(Some((harness, session)))
    }

    fn translated_search_source(
        &self,
        (harness, session): (&str, &str),
        survivors: &BTreeMap<u64, i64>,
        mut joined: BTreeMap<u64, (String, String)>,
    ) -> Step {
        let sources = move_batches::search_source_rows(self.conn, self.harness, self.session)?;
        let mut kept = BTreeMap::<u64, (bool, i64, i64, &str)>::new();
        for (id, mid) in &sources {
            if let Some((entry, merged)) = self.search_destination(mid) {
                let ordinal = self
                    .numbering
                    .source_by_mid
                    .get(mid)
                    .copied()
                    .unwrap_or(i64::MAX);
                let contender = (merged, ordinal, *id, mid.as_str());
                let winner = kept.entry(entry).or_insert(contender);
                *winner = (*winner).min(contender);
            }
        }
        let ids: HashSet<_> = kept.values().map(|&(_, _, id, _)| id).collect();
        self.plan.phase("renumber/message_history_source/delete");
        for (id, _) in &sources {
            if !ids.contains(id) {
                self.plan.execute(
                    "DELETE FROM message_history_source WHERE rowid=?1 AND session_id=?2 AND harness=?3",
                    params![id,self.session,self.harness],
                )?;
            }
        }
        // The metadata's primary key has no harness. In a same-id harness
        // change, park ids first so a destination id can reuse a source id.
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
            for (&entry, &(_, _, id, mid)) in &kept {
                if self.numbering.destination_mid(entry as i64) != Some(mid) {
                    self.plan.execute(
                        "UPDATE message_history_source SET message_id=?1 WHERE rowid=?2 AND session_id=?3 AND harness=?4",
                        params![format!("{prefix}{id}"), id,self.session,self.harness],
                    )?;
                }
            }
        }
        self.plan.phase("renumber/message_history_source");
        let mut count = kept.len();
        for (entry, (merged, _, id, _)) in kept {
            let mid = self.numbering.destination_mid(entry as i64);
            let fts_rowid = survivors.get(&entry);
            // If a planned search row did not make it to the destination,
            // do not carry a matching source digest that would make Setup's
            // reconcile think the entry already has searchable text.
            // Combined text has no runner digest. An empty version forces
            // reconciliation to replace it, instead of appending to it.
            if let Some((hash, role)) = joined.remove(&entry) {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4,source_version='',normalized_content_hash=?5,role=?6
                     WHERE rowid=?7 AND session_id=?8 AND harness=?9
                     AND (?10 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?10 AND session_id=?1))",
                    params![session, harness, mid, entry as i64, hash, role, id,self.session,self.harness,fts_rowid],
                )?;
            } else if merged {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4,source_version=''
                     WHERE rowid=?5 AND session_id=?6 AND harness=?7
                     AND (?8 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?8 AND session_id=?1))",
                    params![session, harness, mid, entry as i64, id,self.session,self.harness,fts_rowid],
                )?;
            } else {
                self.plan.execute(
                    "UPDATE message_history_source SET session_id=?1,harness=?2,message_id=?3,message_ordinal=?4
                     WHERE rowid=?5 AND session_id=?6 AND harness=?7
                     AND (?8 IS NULL OR EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?8 AND session_id=?1))",
                    params![session, harness, mid, entry as i64, id,self.session,self.harness,fts_rowid],
                )?;
            }
        }
        for (entry, (hash, role)) in joined {
            self.plan.execute(
                "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 SELECT ?1,?2,?3,?4,'',?5,?6,0 WHERE EXISTS (SELECT 1 FROM message_history_fts WHERE rowid=?7 AND session_id=?1)",
                params![session, harness, self.numbering.destination_mid(entry as i64), entry as i64, hash, role,survivors.get(&entry)],
            )?;
            count += 1;
        }
        self.stats.borrow_mut()["source_rows"] = count.into();
        Ok(())
    }
}
