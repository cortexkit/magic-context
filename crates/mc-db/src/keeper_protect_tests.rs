use super::PROTECTED;
#[cfg(test)]
use crate::context_db::ContextDb;
#[cfg(test)]
use crate::memory_writes::restore::tests::memory;
use crate::memory_writes::{PERSON_WRITTEN, PROTECTED as SHARED_PROTECTED};
use rusqlite::Connection;

pub fn protection(conn: &Connection, id: i64) -> (bool, bool, bool) {
    conn.query_row(
        &format!("SELECT {PROTECTED}, {SHARED_PROTECTED}, {PERSON_WRITTEN} FROM memories m WHERE id = ?1"),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).unwrap()
}

#[cfg(test)]
#[test]
fn keeper_and_shared_protection_keep_the_other_nondestructive_guards() {
    let mut conn = ContextDb::fresh_in_memory();
    for (column_change, person_written) in [
        ("safety_critical = 1", false),
        ("status = 'permanent'", false),
        ("authority = 'policy'", false),
        ("source_type = 'person'", true),
    ] {
        let id = memory(&mut conn, column_change);
        conn.execute(
            &format!("UPDATE memories SET {column_change} WHERE id = ?1"),
            [id],
        )
        .unwrap();
        assert_eq!(
            protection(&conn, id),
            (true, true, person_written),
            "{column_change}"
        );
    }
}
