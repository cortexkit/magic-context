//! Local import bookkeeping. These rows are not replicated.
//!
//! - `mc_import_decisions`: whether a project import can fill a bookkeeping
//!   table. A decision is committed before the copy starts so a retry never
//!   mistakes its own partial rows for pre-existing project state.
//! - `mc_import_origins`: one mapping per (`namespace`, `source_table`,
//!   `source_key`) from the old row to its `destination_key`. The namespace is
//!   the destination project id or `user`; composite row keys are encoded as
//!   JSON arrays of primary-key values. `import_id` is the request that copied
//!   the row, not necessarily the most recent request to see it.
//! - `mc_import_records`: one chat import per (`source_harness`,
//!   `source_session`). The destination harness and session identify the rows
//!   this import owns. `in_progress` records the `import_id`, `agent_id`,
//!   `session_ref`, `destination_runner`, and `list_checksum`, but no request digest. `finishing`
//!   adds the `request_digest`, serialized `durable` session state and exact
//!   `reply` bytes needed to complete the import after a restart. `done`
//!   no longer needs those three fields and sets `completed_at_ms` as part of
//!   the same write. `retired` keeps the source and destination identity and
//!   the state, and may keep the timestamp, but no payload.
//! - `mc_import_replies`: a finished reply, with the `request_digest` and exact
//!   `reply` bytes, per (`op`, `import_id`, `key_scope`, `key_session`). Project
//!   uses (project id, empty string) as the last two components and leaves
//!   `destination_session` null. Run uses (source harness, source session) and
//!   records `destination_session` so retirement can delete the reply.

use rusqlite::Transaction;

pub(crate) fn create(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // The writer sets completed_at_ms in the same statement that marks a
    // record done, so scan never has to guess when the import finished.
    tx.execute_batch(
        "CREATE TABLE mc_import_decisions (
            namespace TEXT NOT NULL,
            table_name TEXT NOT NULL,
            import_id TEXT NOT NULL,
            decision TEXT NOT NULL CHECK (decision IN ('copy', 'skip')),
            PRIMARY KEY (namespace, table_name, import_id)
        );
        CREATE TABLE mc_import_origins (
            namespace TEXT NOT NULL,
            source_table TEXT NOT NULL,
            source_key TEXT NOT NULL,
            destination_key TEXT NOT NULL,
            import_id TEXT NOT NULL,
            UNIQUE (namespace, source_table, source_key)
        );
        CREATE TABLE mc_import_records (
            source_harness TEXT NOT NULL,
            source_session TEXT NOT NULL,
            destination_harness TEXT NOT NULL,
            destination_session TEXT NOT NULL,
            destination_runner TEXT,
            state TEXT NOT NULL CHECK (state IN ('in_progress', 'finishing', 'done', 'retired')),
            import_id TEXT,
            agent_id TEXT,
            session_ref TEXT,
            list_checksum TEXT,
            request_digest TEXT,
            durable BLOB,
            reply BLOB,
            completed_at_ms INTEGER,
            PRIMARY KEY (source_harness, source_session),
            CHECK (state = 'retired' OR (state = 'done') = (completed_at_ms IS NOT NULL))
        );
        CREATE INDEX mc_import_by_destination ON mc_import_records(destination_session);
        CREATE TABLE mc_import_replies (
            op TEXT NOT NULL CHECK (op IN ('import.project', 'import.run')),
            import_id TEXT NOT NULL,
            key_scope TEXT NOT NULL,
            key_session TEXT NOT NULL,
            destination_session TEXT,
            request_digest TEXT NOT NULL,
            reply BLOB NOT NULL,
            PRIMARY KEY (op, import_id, key_scope, key_session),
            CHECK ((op = 'import.project' AND key_session = '' AND destination_session IS NULL)
                OR (op = 'import.run' AND destination_session IS NOT NULL))
        );
        CREATE INDEX mc_import_reply_destination ON mc_import_replies(destination_session);",
    )
}
