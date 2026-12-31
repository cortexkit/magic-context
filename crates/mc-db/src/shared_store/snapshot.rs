use mc_share::{
    store::{Snapshot, SnapshotReader, Unavailable},
    wire::{Part, TARGET_PART},
};
use rusqlite::{Connection, OptionalExtension, Transaction};

use super::{records, seek, unavailable, CARRIED_COLUMNS};
use crate::shared_changes::{self, ProjectEligibility};

/// A pinned WAL read cut. Each call steps the indexed cursor only far enough
/// to fill the next part; dropping this object drops the transaction.
pub struct SqliteSnapshot<'a> {
    tx: Transaction<'a>,
    metadata: Snapshot,
    row_after: Option<String>,
    carried_after: Option<String>,
    rows_done: bool,
    carried_done: bool,
    active: bool,
    fleet: Option<&'a ProjectEligibility>,
}

impl<'a> SqliteSnapshot<'a> {
    pub(super) fn new(
        conn: &'a Connection,
        fleet: Option<&'a ProjectEligibility>,
        busy: &super::busy::Wait,
    ) -> Result<Self, Unavailable> {
        busy.read(|| Ok(Self::try_new(conn, fleet)))?
            .ok_or(Unavailable)
    }

    fn try_new(
        conn: &'a Connection,
        fleet: Option<&'a ProjectEligibility>,
    ) -> rusqlite::Result<Option<Self>> {
        let tx = conn.unchecked_transaction()?;
        // BEGIN is deferred; the first SELECT pins the cut immediately,
        // even on an empty store and before anyone asks for the first part.
        // A writer may have committed between draining the queue and opening
        // this reader. Refuse that cut, rather than upload stale shared rows.
        if super::change_over::converting(&tx)? || shared_changes::has_notes(&tx)? {
            return Ok(None);
        }
        let active = shared_changes::installed(&tx)?;
        let (state, change) = records::state_and_change(&tx)?;
        let settled = tx
            .prepare_cached("SELECT digest FROM shared_receipts ORDER BY sequence")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(Self {
            tx,
            metadata: Snapshot {
                state,
                change,
                settled,
            },
            row_after: None,
            carried_after: None,
            rows_done: false,
            carried_done: false,
            active,
            fleet,
        }))
    }

    fn part(&mut self) -> rusqlite::Result<Option<Part>> {
        let mut part = Part::default();
        if !self.rows_done {
            let fence = seek("id", self.row_after.as_deref());
            let sql = format!("SELECT id, shared_rank, shared_body, received_rank IS shared_rank FROM shared_rows WHERE shared_rank IS NOT NULL AND {fence} ORDER BY id");
            let mut statement = self.tx.prepare_cached(&sql)?;
            let mut rows = statement.query([self.row_after.as_deref().unwrap_or("")])?;
            let mut len = 0;
            loop {
                let Some(row) = rows.next()? else {
                    self.rows_done = true;
                    break;
                };
                let id: String = row.get(0)?;
                let Some((version, size)) = records::sound_version(row, &id, 1, 2)? else {
                    self.row_after = Some(id);
                    continue;
                };
                if self.active
                    && !shared_changes::may_export(&self.tx, &version, self.fleet, row.get(3)?)
                {
                    self.row_after = Some(id);
                    continue;
                }
                if !part.versions.is_empty() && len + size > TARGET_PART {
                    break;
                }
                self.row_after = Some(id);
                part.versions.push(version);
                len += size;
            }
        }
        if !part.versions.is_empty() {
            return Ok(Some(part));
        }
        if self.carried_done {
            return Ok(None);
        }
        let fence = seek("digest", self.carried_after.as_deref());
        let sql = format!("SELECT {CARRIED_COLUMNS}, digest FROM shared_carried WHERE opened = 0 AND {fence} ORDER BY digest LIMIT 1");
        let result = self
            .tx
            .prepare_cached(&sql)?
            .query_row([self.carried_after.as_deref().unwrap_or("")], |r| {
                Ok((r.get(8)?, records::carried(r)?.message))
            })
            .optional()?;
        if let Some((digest, message)) = result {
            self.carried_after = Some(digest);
            part.carried.push(message);
            Ok(Some(part))
        } else {
            self.carried_done = true;
            Ok(None)
        }
    }
}

impl SnapshotReader for SqliteSnapshot<'_> {
    fn metadata(&self) -> Snapshot {
        self.metadata.clone()
    }

    fn next_part(&mut self) -> Result<Option<Part>, Unavailable> {
        self.part().map_err(unavailable)
    }
}
