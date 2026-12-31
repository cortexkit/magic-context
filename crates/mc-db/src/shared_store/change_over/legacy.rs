use mc_share::{Content, Rank, Stamp};
use rusqlite::{params, types::Type, Connection, OptionalExtension};

use crate::{context_migrations::replica_schema, replica_writer};

use super::{entropy, Order};

pub(super) struct Remembered {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) local: Option<i64>,
    pub(super) deleted: bool,
    revision: Option<i64>,
    seq: Option<u64>,
    written: i64,
    undone: i64,
}

impl Remembered {
    pub(super) fn kept(id: String, kind: String, local: Option<i64>, deleted: bool) -> Self {
        Self {
            id,
            kind,
            local,
            deleted,
            revision: None,
            seq: None,
            written: 0,
            undone: 0,
        }
    }

    pub(super) fn unsettled_identity(&self) -> bool {
        self.revision.is_none() && self.seq.is_none() && !self.deleted
    }
}

pub(super) fn waiting_removal(conn: &Connection, id: &str) -> rusqlite::Result<Option<Content>> {
    conn.prepare_cached(
        "SELECT removal_id, json_extract(payload, '$.shared_with')
         FROM project_removal_tombstones WHERE global_id = ?1 AND state = 'pending'
         AND payload IS NOT NULL ORDER BY rowid DESC LIMIT 1",
    )?
    .query_row([id], |r| {
        let removal_id: String = r.get(0)?;
        let roster: String = r.get(1)?;
        let computers = serde_json::from_str(&roster).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
        })?;
        Ok(Content::Removed {
            computers,
            extra: [("removal_id".into(), removal_id.into())]
                .into_iter()
                .collect(),
        })
    })
    .optional()
}

pub(super) fn page(
    conn: &Connection,
    after: Option<&str>,
    end: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<Remembered>> {
    let fence = if after.is_some() {
        "global_id > ?1"
    } else {
        "?1 IS NULL"
    };
    conn.prepare_cached(&format!(
        "SELECT global_id, kind, local_id, deleted_at IS NOT NULL, revision, seq,
                COALESCE(written, 0), COALESCE(undone, 0) FROM replica_ids
         WHERE {fence} AND global_id <= ?2 ORDER BY global_id LIMIT ?3"
    ))?
    .query_map(params![after, end, limit as i64], remembered)?
    .collect()
}

pub(super) fn one(conn: &Connection, id: &str) -> rusqlite::Result<Remembered> {
    conn.prepare_cached(
        "SELECT global_id, kind, local_id, deleted_at IS NOT NULL, revision, seq,
                COALESCE(written, 0), COALESCE(undone, 0) FROM replica_ids WHERE global_id = ?1",
    )?
    .query_row([id], remembered)
}

fn remembered(r: &rusqlite::Row<'_>) -> rusqlite::Result<Remembered> {
    Ok(Remembered {
        id: r.get(0)?,
        kind: r.get(1)?,
        local: r.get(2)?,
        deleted: r.get(3)?,
        revision: r.get(4)?,
        seq: r.get::<_, Option<u32>>(5)?.map(u64::from),
        written: r.get(6)?,
        undone: r.get(7)?,
    })
}

pub(super) fn old_rank(revision: i64, seq: u64, tie: u64) -> Rank {
    let revision = revision.max(0) as u64;
    Rank {
        person: Stamp::from_packed(revision >> 16),
        last: Stamp::from_packed(((revision & 0xFFFF) << 33) | (seq << 1)),
        tie,
        ..Rank::default()
    }
}

#[derive(PartialEq)]
struct Own {
    revision: i64,
    base: i64,
    at: i64,
    actor: String,
}

impl Own {
    /// Only the person's own commands raise the high part of a revision.
    fn by_person(&self) -> bool {
        (self.revision >> 16) > (self.base >> 16)
    }
}

/// This computer's own changes that the visible body contains, newest first.
/// One memory can have several: a leased nightly run freezes whatever waits
/// for the row and queues its own change beside it.
fn waiting(
    conn: &Connection,
    row: &Remembered,
    local: i64,
    restoring: bool,
) -> rusqlite::Result<Vec<Own>> {
    let table = replica_writer::table(&row.kind);
    let role = replica_schema::row_role(table, "m");
    // A newer arrival can overwrite a send while its acknowledgement is
    // still pending. Reconcile can also restore an older frozen own snapshot
    // and keep the losing send until its echo. Neither send describes the
    // visible body just because its outbox id is greatest.
    conn.prepare_cached(&format!(
        "SELECT o.revision, o.base_revision, o.created_at, o.actor
         FROM replica_outbox o
         WHERE o.kind = ?1 AND o.local_id = ?2 AND (o.global_id IS NULL OR o.global_id = ?3)
           AND o.change <> 'delete' AND o.state <> 'raised' AND o.id > ?4
           AND ((o.id > ?5 AND NOT ?7) OR (o.revision >= ?6 AND o.state IN ('pending', 'sending', 'published')
                AND NOT EXISTS(SELECT 1 FROM replica_fences f JOIN {} m ON m.id = ?2
                               WHERE f.global_id = ?3 AND f.role = {role} AND f.epoch > o.epoch)))
         ORDER BY o.id DESC",
        table.name,
    ))?
    .query_map(
        params![
            row.kind,
            local,
            row.id,
            row.written,
            row.undone,
            row.revision.unwrap_or(0),
            restoring,
        ],
        |r| {
            Ok(Own {
                revision: r.get(0)?,
                base: r.get(1)?,
                at: r.get(2)?,
                actor: r.get(3)?,
            })
        },
    )?
    .collect()
}

/// When the person made the change that raised `own`. A change by anybody but
/// a nightly run with a lease joins the waiting outbox row and replaces its
/// time, but history keeps each one's.
fn persons_time(
    conn: &Connection,
    row: &Remembered,
    local: i64,
    own: &Own,
) -> rusqlite::Result<Option<i64>> {
    if row.kind != replica_schema::MEMORIES.kind {
        return Ok(None);
    }
    conn.prepare_cached(
        "SELECT h.applied_at FROM memory_history h
           JOIN memory_journal j ON j.decision_key = h.decision_key
          WHERE h.memory_id = ?1 AND j.operation LIKE 'person\\_%' ESCAPE '\\'
            AND h.applied_at <= ?2 AND json_valid(h.after_json)
            AND json_extract(h.after_json, '$.snapshot.revision') >> 16 = ?3
          ORDER BY h.applied_at DESC LIMIT 1",
    )?
    .query_row(params![local, own.at, own.revision >> 16], |r| r.get(0))
    .optional()
}

pub(super) fn rank(
    conn: &Connection,
    row: &Remembered,
    Order {
        next_seq,
        stamped_from,
    }: Order,
    tie: u64,
) -> rusqlite::Result<(Rank, bool)> {
    let revision = row.revision.unwrap_or(0);
    let sequence = row.seq.unwrap_or(0);
    let settled = old_rank(revision, sequence, tie);
    let Some(local) = row.local else {
        return Ok((
            Rank {
                last: Stamp::from_packed(settled.last.packed() | 1),
                ..settled
            },
            false,
        ));
    };
    let restore: Option<u64> = conn
        .prepare_cached("SELECT seq FROM replica_restore WHERE global_id = ?1")?
        .query_row([&row.id], |r| r.get::<_, u32>(0).map(u64::from))
        .optional()?;
    // A lost send can remain while its deciding body is queued for reread.
    // But someone may have edited again since then; a waiting edit that can
    // still win describes the visible body, not the abandoned send.
    let mut waiting = waiting(conn, row, local, restore.is_some())?;
    if let Some(own) = waiting.iter_mut().find(|own| own.by_person()) {
        if let Some(at) = persons_time(conn, row, local, own)? {
            own.at = at;
        }
    }
    if let Some(seq) = restore.filter(|_| waiting.is_empty()) {
        return Ok(fallback(old_rank(revision, row.seq.unwrap_or(seq), tie)));
    }
    let own = match waiting.first() {
        Some(newest) => {
            let random = entropy(conn)?;
            // What a nightly run changed on top must not take the priority
            // of an edit it was built on.
            let person = waiting.iter().find(|own| own.by_person());
            let agent = waiting
                .iter()
                .find(|own| !own.by_person() && own.actor != "dreamer");
            let known_newer = |own: &&Own| own.at >= stamped_from;
            let stamped = (person.filter(known_newer), agent.filter(known_newer));
            let base = if stamped != (None, None) && stamped == (person, agent) {
                settled
            } else {
                old_rank(newest.revision, next_seq, 0)
            };
            Rank {
                person: raised(base.person, stamped.0, random.actor)?,
                agent: raised(base.agent, stamped.1, random.last)?,
                tie: random.tie >> 1,
                ..base
            }
        }
        None if row.unsettled_identity() => {
            let table = replica_writer::table(&row.kind);
            let is_person = if table.kind == "memory" {
                "source_type IS 'person'"
            } else {
                "0"
            };
            let local_row = conn.prepare_cached(&format!(
                "SELECT revision, created_at, {is_person} FROM {} WHERE id = ?1 AND global_id = ?2", table.name,
            ))?.query_row(params![local, row.id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?))).optional()?;
            let Some((revision, at, person)) = local_row else {
                return Ok((settled, false));
            };
            let random = entropy(conn)?;
            if person && at >= stamped_from {
                Rank {
                    person: stamp(Stamp::default(), at, random.actor)?,
                    tie: random.tie >> 1,
                    ..Rank::default()
                }
            } else {
                old_rank(revision, next_seq, random.tie >> 1)
            }
        }
        None => settled,
    };
    let passed: Option<(i64, u64)> = conn
        .prepare_cached("SELECT revision, seq FROM replica_passed WHERE global_id = ?1")?
        .query_row([&row.id], |r| {
            Ok((r.get(0)?, u64::from(r.get::<_, u32>(1)?)))
        })
        .optional()?;
    if let Some((revision, seq)) = passed {
        // Compare the old order, not the hash of the other content, which
        // need not be available in the local projection.
        let expected = old_rank(revision, seq, tie);
        if own <= expected {
            return Ok(fallback(expected));
        }
    }
    Ok((own, false))
}

fn raised(settled: Stamp, by: Option<&Own>, bits: u64) -> rusqlite::Result<Stamp> {
    by.map_or(Ok(settled), |own| stamp(settled, own.at, bits))
}

fn stamp(stamp: Stamp, at: i64, bits: u64) -> rusqlite::Result<Stamp> {
    stamp.advance(at, bits).ok_or(rusqlite::Error::InvalidQuery)
}

pub(super) fn mark_gap(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE shared_change_over SET gap = 1 WHERE gap = 0", [])?;
    tracing::warn!(
        global_id = id,
        "ck-mc: shared memories: settled text missing here"
    );
    Ok(())
}

fn fallback(settled: Rank) -> (Rank, bool) {
    (
        Rank {
            last: Stamp::from_packed(settled.last.packed().saturating_sub(1)),
            ..settled
        },
        true,
    )
}
