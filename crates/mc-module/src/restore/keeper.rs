use rusqlite::Connection;

pub(super) fn close(tx: &Connection) -> rusqlite::Result<()> {
    // The keeper records each group of memories it reviews separately from
    // the nightly run. Closing those groups keeps ordinary startup from
    // applying their saved verdicts. Memories already shown still count
    // toward that day's work.
    tx.execute_batch(
        "UPDATE keeper_session_memories AS m SET reserved = 0
           WHERE m.reserved = 1 AND EXISTS (
             SELECT 1 FROM keeper_sessions s JOIN keeper_passes p USING (run_id)
              WHERE s.run_id = m.run_id AND s.session_index = m.session_index
                AND s.status IN ('planned', 'started') AND p.status = 'open');
         UPDATE keeper_sessions SET status = 'closed'
           WHERE status IN ('planned', 'started')
             AND run_id IN (SELECT run_id FROM keeper_passes WHERE status = 'open');
         UPDATE keeper_passes SET status = 'closed' WHERE status = 'open';",
    )
}
