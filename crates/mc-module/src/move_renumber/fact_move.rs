use super::{Rewrite, Step, PARKED_ORDINAL};
use rusqlite::params;
use std::collections::BTreeMap;

struct Block {
    id: i64,
    original: (i64, i64),
    role: String,
    parts: Vec<String>,
}

impl Rewrite<'_> {
    pub(super) fn fact_blocks(&self) -> Step {
        let mut stmt = self.conn.prepare(
            "SELECT id,publication_id,start_ordinal,end_ordinal,role,parts_json,joined_text
               FROM memory_fact_blocks WHERE source_session_id=?1 ORDER BY start_ordinal,end_ordinal,id",
        )?;
        let rows = stmt.query_map([self.session], |row| {
            let parts: String = row.get(5)?;
            let text: String = row.get(6)?;
            Ok((
                row.get::<_, String>(1)?,
                Block {
                    id: row.get(0)?,
                    original: (row.get(2)?, row.get(3)?),
                    role: row.get(4)?,
                    parts: serde_json::from_str::<Vec<String>>(&parts)
                        .ok()
                        .filter(|parts| !parts.is_empty() || text.is_empty())
                        .unwrap_or_else(|| vec![text]),
                },
            ))
        })?;
        let mut groups = BTreeMap::<_, Vec<Block>>::new();
        for row in rows {
            let (publication, block) = row?;
            let (range, _) = self.evidence_range(block.original.0, block.original.1);
            groups.entry((publication, range)).or_default().push(block);
        }
        let mut survivors = Vec::new();
        self.plan.phase("renumber/memory_fact_blocks/consolidate");
        for ((_, range), group) in groups {
            let mut rows = group.into_iter();
            let mut kept = rows.next().expect("group has a fact block");
            let mut consolidated = false;
            for other in rows {
                let parts: Vec<_> = other
                    .parts
                    .into_iter()
                    .map(|part| {
                        if kept.role == other.role {
                            part
                        } else {
                            format!("{}: {part}", other.role)
                        }
                    })
                    .collect();
                if !parts.is_empty()
                    && !kept
                        .parts
                        .windows(parts.len())
                        .any(|existing| existing == parts.as_slice())
                {
                    kept.parts.extend(parts);
                }
                self.plan.execute(
                    "INSERT OR IGNORE INTO memory_fact_block_links(fact_id,block_id)
                       SELECT fact_id,?1 FROM memory_fact_block_links WHERE block_id=?2",
                    params![kept.id, other.id],
                )?;
                self.plan.execute(
                    "DELETE FROM memory_fact_block_links WHERE block_id=?1",
                    params![other.id],
                )?;
                self.plan.execute(
                    "DELETE FROM memory_fact_blocks WHERE id=?1 AND source_session_id=?2",
                    params![other.id, self.session],
                )?;
                self.increment("consolidated_blocks", 1);
                consolidated = true;
            }
            if consolidated {
                let parts = serde_json::to_string(&kept.parts).expect("fact parts serialize");
                self.plan.execute(
                    "UPDATE memory_fact_blocks SET parts_json=?1,joined_text=?2 WHERE id=?3 AND source_session_id=?4",
                    params![
                        parts,
                        crate::summary::two_pass::join_evidence_parts(&kept.parts),
                        kept.id,self.session
                    ],
                )?;
            }
            if kept.original != range {
                survivors.push((kept.id, range));
            }
        }
        const UPDATE: &str =
            "UPDATE memory_fact_blocks SET start_ordinal=?1,end_ordinal=?2 WHERE id=?3 AND source_session_id=?4";
        self.plan.phase("renumber/memory_fact_blocks/park");
        for &(id, _) in &survivors {
            self.plan.execute(
                UPDATE,
                params![PARKED_ORDINAL + id, PARKED_ORDINAL + id, id, self.session],
            )?;
        }
        self.plan.phase("renumber/memory_fact_blocks/place");
        for (id, (start, end)) in survivors {
            self.plan
                .execute(UPDATE, params![start, end, id, self.session])?;
        }
        Ok(())
    }
}
