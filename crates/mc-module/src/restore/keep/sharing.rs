use rusqlite::{params, Connection};

pub(super) fn memory(conn: &Connection, old: i64, here: i64, now: i64) -> rusqlite::Result<()> {
    carry(
        conn,
        "memories",
        "memory",
        old,
        here,
        now,
        "COALESCE(source_type, 'ck-mc')",
    )
}

pub(super) fn observation(
    conn: &Connection,
    old: i64,
    here: i64,
    now: i64,
) -> rusqlite::Result<()> {
    carry(
        conn,
        "memory_observations",
        "observation",
        old,
        here,
        now,
        "'ck-mc'",
    )
}

fn carry(
    conn: &Connection,
    table: &str,
    kind: &str,
    old: i64,
    here: i64,
    now: i64,
    actor: &str,
) -> rusqlite::Result<()> {
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_ids (kind, global_id, local_id, revision, seq, level, owner, subject)
         SELECT ?2, m.global_id, m.id, r.revision, r.seq, r.level, r.owner, r.subject
         FROM main.{table} m LEFT JOIN import_source.replica_ids r USING (global_id)
         WHERE m.id = ?1 AND m.global_id IS NOT NULL
         ON CONFLICT(global_id) DO UPDATE SET local_id = excluded.local_id",
    ))?.execute(params![here, kind])?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_outbox (
            kind, local_id, revision, base_revision, change, created_at, state,
            global_id, level, owner, actor, epoch, sender, frozen)
         SELECT o.kind, m.id, o.revision, o.base_revision, o.change, o.created_at, o.state,
                o.global_id, o.level, o.owner, o.actor, o.epoch, o.sender, o.frozen
           FROM import_source.replica_outbox o JOIN main.{table} m ON m.id = ?2
          WHERE o.kind = ?3 AND o.local_id = ?1 AND m.global_id IS NOT NULL
            AND o.state IN ('pending', 'sending', 'too_large', 'unaddressable') AND o.change <> 'delete'
          ORDER BY o.id",
    ))?.execute(params![old, here, kind])?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_outbox (kind, local_id, revision, base_revision, change, created_at, actor)
         SELECT ?3, id, revision, 0, 'create', ?2, {actor}
         FROM main.{table} WHERE id = ?1 AND global_id IS NULL
            AND EXISTS (SELECT 1 FROM main.replica_state WHERE joined_at IS NOT NULL)",
    ))?.execute(params![here, now, kind])?;
    Ok(())
}

pub(super) fn deleted(conn: &Connection, table: &str, old: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM main.replica_ids r
             JOIN import_source.{table} s USING (global_id)
             WHERE s.id = ?1 AND r.deleted_at IS NOT NULL)",
    ))?
    .query_row([old], |row| row.get(0))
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
