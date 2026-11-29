use rusqlite::Connection;
#[path = "support/isolated_home.rs"]
mod isolated_home;
use isolated_home::isolated_home;

#[test]
fn bundled_sqlite_meets_wal_reset_fix_floor() {
    isolated_home();
    let conn = Connection::open_in_memory().expect("open in-memory database");
    let version: String = conn
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .expect("read SQLite version");
    let parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().expect("numeric SQLite version component"))
        .collect();

    // Older SQLite can lose part of a committed transaction when one connection
    // checkpoints a database's write-ahead log while another writes to it.
    assert!(
        parts.as_slice() >= &[3, 51, 3],
        "bundled SQLite {version} is older than 3.51.3"
    );
}
