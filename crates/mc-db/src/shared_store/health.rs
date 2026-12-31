use mc_share::store::Unavailable;
use rusqlite::params;

use super::{
    display, limit, seek, shared_changes, size, Pending, SqliteStore, PENDING, PENDING_BODY,
    PENDING_INDEX,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SharingCounts {
    pub waiting: usize,
    pub undisplayed: usize,
}

impl SqliteStore {
    /// Check one page of uncredited ranks without needing a hub session. The
    /// health sampler can then exclude held projects without opening bodies.
    pub fn check_pending_eligibility(
        &self,
        after: Option<&str>,
        count: usize,
    ) -> Result<Option<String>, Unavailable> {
        self.read(|tx| {
            if !shared_changes::installed(tx)? {
                return Ok(None);
            }
            let seek = seek("id", after);
            let sql = format!("SELECT id, shared_rank FROM {PENDING_INDEX} WHERE {PENDING} AND {seek} ORDER BY id LIMIT ?2");
            let mut candidates = tx.prepare_cached(&sql)?;
            let mut rows = candidates.query(params![after.unwrap_or(""), limit(count.min(200))])?;
            let mut body = tx.prepare_cached(PENDING_BODY)?;
            let mut ineligible = self.ineligible.borrow_mut();
            let budget = self.batch_budget();
            let mut scanned = 0;
            let mut last = None;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let rank: [u8; 64] = row.get(1).unwrap_or([0; 64]);
                if ineligible.get(&id) != Some(&rank) {
                    match self.eligible_pending(tx, &mut body, &id, true)? {
                        Pending::Sendable(_) => {
                            ineligible.remove(&id);
                        }
                        Pending::Held => {
                            ineligible.insert(id.clone(), rank);
                        }
                        // The sender mends it when it comes to this row.
                        Pending::Damaged => {}
                    }
                }
                last = Some(id);
                scanned += 1;
                if budget.full(scanned) {
                    break;
                }
            }
            Ok(last)
        })
    }

    /// Count via indexes, using the exact-rank denials the sender has seen.
    /// Immediately after a policy change this can overcount, until the next
    /// eligibility pass. An edit still being settled may also count once as a
    /// note and once as an earlier uncredited version of the same row.
    pub fn sharing_counts(&self) -> Result<SharingCounts, Unavailable> {
        let denied = self.ineligible.borrow();
        let denied = denied
            .iter()
            .map(|(id, rank)| {
                use std::fmt::Write as _;
                let mut hex = String::with_capacity(128);
                for byte in rank {
                    write!(hex, "{byte:02X}").expect("writing to String cannot fail");
                }
                (id, hex)
            })
            .collect::<Vec<_>>();
        let denied = serde_json::to_string(&denied).expect("ids and ranks serialize");
        self.read(|conn| {
            let held = display::held_winners();
            let sql = format!("SELECT
                (SELECT count(*) FROM {PENDING_INDEX} WHERE {PENDING})
                + (SELECT count(DISTINCT global_id) FROM shared_changes INDEXED BY shared_changes_row)
                - (SELECT count(*) FROM json_each(?1) AS denied
                   CROSS JOIN {PENDING_INDEX} ON shared_rows.id = json_extract(denied.value, '$[0]')
                   WHERE {PENDING} AND hex(shared_rank) = json_extract(denied.value, '$[1]')),
                (SELECT count(*) FROM {held})");
            conn.prepare_cached(&sql)?.query_row([denied.as_str()], |row| Ok(SharingCounts {
                waiting: size(row, 0)?,
                undisplayed: size(row, 1)?,
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Instant};

    use super::*;
    use crate::context_db::ContextDb;

    #[test]
    fn counts_held_winners_and_uncredited_versions_through_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
        db.with_connection(|conn| conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 63000)
             INSERT INTO shared_rows(id,shared_rank,shared_body,credit_number,undisplayed_rank,undisplayed_build,changed)
             SELECT printf('id-%05d', i), zeroblob(64), zeroblob(2),
                    CASE WHEN i < 3 THEN 1 END,
                    CASE WHEN i < 4 THEN zeroblob(64) WHEN i = 4 THEN X'01' END,
                    CASE WHEN i < 4 THEN 'current' END, i FROM n;
             INSERT INTO shared_changes(global_id,row_kind,local_id,revision,change,noted_at)
             VALUES ('note','memory',1,1,'update',1), ('note','memory',1,2,'update',2);",
        ).unwrap());
        let store = SqliteStore::new(db).with_display_build("current");
        let expected = SharingCounts {
            waiting: 62999,
            undisplayed: 3,
        };
        let mut elapsed = Vec::new();
        for _ in 0..20 {
            let start = Instant::now();
            assert_eq!(store.sharing_counts().unwrap(), expected);
            elapsed.push(start.elapsed());
        }
        elapsed.sort_unstable();
        eprintln!(
            "63,000 shared rows: both counts median {:?}, maximum {:?}",
            elapsed[10], elapsed[19]
        );
    }
}
