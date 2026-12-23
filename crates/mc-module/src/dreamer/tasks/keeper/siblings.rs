//! Proposals that one keeper run made about the same surviving memory.
//!
//! A run judges its memories together, so it can propose to rewrite memory A
//! and to merge B and C into A, and mean all of it. Accepting one of them
//! changes A's revision, and a revision change closes every open proposal
//! that names A, because its evidence was judged on another text. For the
//! run's other proposals about A that change was expected: they are opened
//! again at A's new revision. Nothing else moves the revision they are
//! recorded at, so any other write to A still closes them.

use rusqlite::{params, Transaction};
use serde_json::Value;

/// The accepted proposal that changed the text another one was written for,
/// kept in that other proposal's evidence.
const TEXT_CHANGED_BY: &str = "text_changed_by";

struct Sibling {
    number: i64,
    memory: i64,
    /// The memory's revision when the keeper last judged it.
    judged: Option<i64>,
}

/// The run's open proposals about one surviving memory, read before it changes.
pub(super) struct Siblings {
    survivor: i64,
    revision: i64,
    text: String,
    list: Vec<Sibling>,
}

/// A proposal and its receipt are written together, and a memory with an open
/// proposal gets no other one. So the memory's newest `proposed` receipt names
/// the run of its open proposal.
fn run_of(proposal: &str) -> String {
    format!(
        "(SELECT r.run_id FROM keeper_receipts r WHERE r.memory_id={proposal}.memory_id
            AND r.status='proposed' ORDER BY r.rowid DESC LIMIT 1)"
    )
}

impl Siblings {
    /// `number` is the proposal about to be accepted. The survivor's own
    /// retirement, or its merge into yet another memory, is not among them: it
    /// was judged without what the survivor takes over now and would remove it.
    pub(super) fn read(
        tx: &Transaction<'_>,
        number: i64,
        survivor: &crate::memory_writes::MemoryRow,
    ) -> rusqlite::Result<Self> {
        let list = tx
            .prepare_cached(&format!(
                "SELECT p.proposal_id, p.memory_id, k.last_revision
                   FROM keeper_proposals this JOIN keeper_proposals p
                     ON p.proposal_id<>this.proposal_id
                   LEFT JOIN keeper_memory_state k ON k.memory_id=p.memory_id
                  WHERE this.proposal_id=?1 AND p.status='open' AND {}={}
                    AND ((p.survivor_id=?2 AND p.survivor_revision=?3)
                      OR (p.memory_id=?2 AND p.memory_revision=?3
                          AND p.verdict_kind IN ('rewrite','shorten','end')))",
                run_of("p"),
                run_of("this"),
            ))?
            .query_map(params![number, survivor.id, survivor.revision], |row| {
                Ok(Sibling {
                    number: row.get(0)?,
                    memory: row.get(1)?,
                    judged: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            survivor: survivor.id,
            revision: survivor.revision,
            text: survivor.content.clone(),
            list,
        })
    }

    /// Open them again at the revision that accepting `number` gave the
    /// survivor.
    pub(super) fn reopen(self, tx: &Transaction<'_>, number: i64) -> rusqlite::Result<()> {
        let (revision, text): (i64, String) = tx.query_row(
            "SELECT revision, content FROM memories WHERE id=?1",
            [self.survivor],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for sibling in self.list {
            let own = sibling.memory == self.survivor;
            tx.execute(
                &format!(
                    "UPDATE keeper_proposals SET status='open', {}=?2 WHERE proposal_id=?1",
                    if own {
                        "memory_revision"
                    } else {
                        "survivor_revision"
                    }
                ),
                params![sibling.number, revision],
            )?;
            if text != self.text {
                tx.execute(
                    "UPDATE keeper_proposals SET evidence_json=json_set(evidence_json,?2,?3)
                      WHERE proposal_id=?1",
                    params![sibling.number, format!("$.{TEXT_CHANGED_BY}"), number],
                )?;
            }
            // Closing the proposal also marked its memory for another look.
            // It still has its proposal, so the look it had stands.
            let judged = match sibling.judged {
                Some(judged) if own && judged == self.revision => Some(revision),
                judged => judged,
            };
            tx.execute(
                "UPDATE keeper_memory_state SET last_revision=?2 WHERE memory_id=?1 AND ?2 IS NOT NULL",
                params![sibling.memory, judged],
            )?;
        }
        Ok(())
    }
}

/// The proposal of the same run whose accept changed the text that this one's
/// own text was written to replace.
pub(super) fn text_changed_by(evidence: &Value) -> Option<i64> {
    evidence[TEXT_CHANGED_BY].as_i64()
}
