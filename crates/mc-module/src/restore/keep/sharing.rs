use rusqlite::{params, Connection};

pub(super) fn memory(conn: &Connection, old: i64, here: i64, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO main.replica_ids (kind, global_id, local_id, revision, seq, level, owner, subject)
         SELECT 'memory', m.global_id, m.id, r.revision, r.seq, r.level, r.owner, r.subject
         FROM main.memories m LEFT JOIN import_source.replica_ids r USING (global_id)
         WHERE m.id = ?1 AND m.global_id IS NOT NULL
         ON CONFLICT(global_id) DO UPDATE SET local_id = excluded.local_id",
        [here],
    )?;
    conn.execute(
        "INSERT INTO main.replica_outbox (
            kind, local_id, revision, base_revision, change, created_at, state,
            global_id, level, owner, actor, epoch, sender, frozen)
         SELECT o.kind, m.id, o.revision, o.base_revision, o.change, o.created_at, o.state,
                o.global_id, o.level, o.owner, o.actor, o.epoch, o.sender, o.frozen
           FROM import_source.replica_outbox o JOIN main.memories m ON m.id = ?2
          WHERE o.kind = 'memory' AND o.local_id = ?1 AND m.global_id IS NOT NULL
            AND o.state IN ('pending', 'sending', 'too_large', 'unaddressable') AND o.change <> 'delete'
          ORDER BY o.id",
        params![old, here],
    )?;
    conn.execute(
        "INSERT INTO main.replica_outbox (kind, local_id, revision, base_revision, change, created_at, actor)
         SELECT 'memory', id, revision, 0, 'create', ?2, COALESCE(source_type, 'ck-mc')
         FROM main.memories WHERE id = ?1 AND global_id IS NULL
            AND EXISTS (SELECT 1 FROM main.replica_state WHERE joined_at IS NOT NULL)",
        params![here, now],
    )?;
    Ok(())
}

pub(super) fn primer(conn: &Connection, here: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO main.replica_ids (kind, global_id, local_id, revision, seq, level, owner, subject)
         SELECT 'primer', p.global_id, p.id, r.revision, r.seq, r.level, r.owner, r.subject
         FROM main.primers p LEFT JOIN import_source.replica_ids r USING (global_id)
         WHERE p.id = ?1 AND p.global_id IS NOT NULL
         ON CONFLICT(global_id) DO UPDATE SET local_id = excluded.local_id",
        [here],
    )?;
    Ok(())
}
