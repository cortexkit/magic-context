//! A backup's rows are replaceable until they change here. Unlike an exported
//! or installed baseline, this is a property of the rows, not of a move.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

pub(crate) const PREFIX: &str = "restored_baseline:";
const END: &str = "restored_baseline;";

fn key(harness: &str, session: &str) -> String {
    // JSON quoting frames names that contain the separator. Put the chat id
    // first so erasing it can use an indexed range without knowing its harnesses.
    format!(
        "{PREFIX}{}:{}",
        serde_json::json!(session),
        serde_json::json!(harness)
    )
}

pub(crate) fn read(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT value FROM context_store_meta WHERE key = ?1")?
        .query_row([key(harness, session)], |row| row.get(0))
        .optional()
}

pub(crate) fn write(
    conn: &Connection,
    harness: &str,
    session: &str,
    digest: &str,
) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT INTO context_store_meta(key, value) VALUES (?1, ?2)")?
        .execute(params![key(harness, session), digest])?;
    Ok(())
}

pub(crate) fn clear(conn: &Connection) -> rusqlite::Result<()> {
    remove_range(conn, PREFIX, END)?;
    Ok(())
}

pub(crate) fn remove(conn: &Connection, harness: &str, session: &str) -> rusqlite::Result<usize> {
    conn.prepare_cached("DELETE FROM context_store_meta WHERE key = ?1")?
        .execute([key(harness, session)])
}

/// Every deleted chat asks this, and hardly any came back with a backup, so
/// it looks first: a DELETE without a row is a commit all the same.
pub(crate) fn remove_chat(conn: &Connection, session: &str) -> rusqlite::Result<usize> {
    let stem = format!("{PREFIX}{}", serde_json::json!(session));
    let (start, end) = (format!("{stem}:"), format!("{stem};"));
    let there: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM context_store_meta WHERE key >= ?1 AND key < ?2)",
        [&start, &end],
        |row| row.get(0),
    )?;
    if !there {
        return Ok(0);
    }
    remove_range(conn, &start, &end)
}

/// The chat is in use here, so its rows no longer count as the backup's.
pub(crate) fn used(conn: &mut Connection, harness: &str, session: &str) -> rusqlite::Result<()> {
    // Every Setup asks this, and a DELETE takes the store's write lock even
    // when it finds nothing.
    if read(conn, harness, session)?.is_none() {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if remove(&tx, harness, session)? != 0 {
        crate::summary::two_pass::stored_text::revisit_restored_chats(&tx)?;
    }
    tx.commit()
}

fn remove_range(conn: &Connection, start: &str, end: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM context_store_meta WHERE key >= ?1 AND key < ?2",
        [start, end],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_without_a_backup_baseline_starts_while_another_program_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let open = || crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
        let (mut here, other) = (open(), open());
        here.busy_timeout(std::time::Duration::ZERO).unwrap();
        write(&here, "pi", "restored", "digest").unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        used(&mut here, "pi", "ordinary").unwrap();
        assert!(
            used(&mut here, "pi", "restored").is_err(),
            "this one writes"
        );
        other.execute_batch("COMMIT").unwrap();
        used(&mut here, "pi", "restored").unwrap();
        assert_eq!(read(&here, "pi", "restored").unwrap(), None);
    }
}
