use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

use super::*;

const SCHEMAS: [&str; 2] = [
    include_str!("../../testdata/context-schema-95.sql"),
    include_str!("../../testdata/context-schema.sql"),
];

/// An old store with one memory, in the write mode and with or without a
/// program that still has it open.
struct Old {
    dir: tempfile::TempDir,
    writer: Option<Connection>,
}

impl Old {
    fn new(schema: &str, mode: &str, open: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let writer =
            crate::retire::metadata::test_guard::open(dir.path().join("context.db")).unwrap();
        writer
            .execute_batch(&schema.replace(":applied_at", "0"))
            .unwrap();
        writer
            .execute_batch(&format!(
                "INSERT INTO memories(project_path, category, content, normalized_hash,
                     first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES ('p', 'CONSTRAINTS', 'text', 'hash', 1, 1, 1, 1);
                 PRAGMA journal_mode={mode}; PRAGMA wal_autocheckpoint=0;"
            ))
            .unwrap();
        let old = Self {
            dir,
            writer: open.then_some(writer),
        };
        if let Some(writer) = &old.writer {
            // The newest write is only in the `-wal`, every table in the file.
            writer
                .execute_batch("INSERT INTO dream_state(key, value) VALUES ('late', '1')")
                .unwrap();
        }
        assert_eq!(old.wal().exists(), open && mode == "WAL");
        old
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("context.db")
    }

    fn wal(&self) -> PathBuf {
        self.dir.path().join("context.db-wal")
    }

    /// Break the first page of a table or an index: its first byte says what
    /// kind of page it is, and there is no kind 0.
    fn damage(&self, name: &str) {
        let (page, size): (u64, u64) =
            Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
                .query_row(
                    "SELECT rootpage, (SELECT page_size FROM pragma_page_size)
                       FROM sqlite_schema WHERE name=?1",
                    [name],
                    |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
                )
                .unwrap();
        assert!(page > 1, "{name}");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(self.path())
            .unwrap();
        file.seek(SeekFrom::Start((page - 1) * size)).unwrap();
        file.write_all(&[0]).unwrap();
    }

    /// Prepare a copy, and count the files the attempt left behind.
    fn take(&self) -> (Result<Option<Snapshot>, Refusal>, usize) {
        let folder = tempfile::tempdir().unwrap();
        let module = ContextDb::create_for_tests(&folder.path().join("mc.db")).unwrap();
        let files = || fs::read_dir(folder.path()).unwrap().count();
        let before = files();
        let taken = take(&self.path(), &module);
        (taken, files() - before)
    }
}

fn assert_damaged(old: &Old, case: &str) {
    let (taken, left) = old.take();
    match taken.unwrap_err() {
        Refusal::StoreUnavailable {
            detail: Cause {
                cause: StoreUnavailableCause::Unreadable,
            },
            message,
        } => assert_eq!(message, "the old context store cannot be read", "{case}"),
        other => panic!("{case}: {other:?}"),
    }
    assert_eq!(left, 0, "{case}: the copy goes");
}

#[test]
fn a_damaged_store_is_refused_whatever_state_a_program_left_it_in() {
    for (mode, open) in [
        ("WAL", true),
        ("WAL", false),
        ("DELETE", true),
        ("DELETE", false),
    ] {
        let case = format!("{mode}, open: {open}");
        let old = Old::new(SCHEMAS[0], mode, open);
        // Neither the copy nor its upgrade reads this table's rows, so without
        // a check the chats of this store would be imported without a tag.
        old.damage("tags");
        let ((), log) = crate::test_log::logged(|| assert_damaged(&old, &case));
        assert_eq!(
            log.matches("ck-mc: the old store is damaged").count(),
            1,
            "{log}"
        );
        assert!(log.contains("table=\"tags\""), "{log}");
    }
}

/// Damage can shorten the list of tables without making it unreadable. The
/// table it lost then looks like one the store never had.
#[test]
fn a_table_that_damage_took_off_the_list_of_tables_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let open = || Connection::open(&path).unwrap();
    open()
        .execute_batch("CREATE TABLE sessions (id TEXT); CREATE TABLE tags (id INTEGER);")
        .unwrap();
    check(&open()).unwrap();
    // The list is one page here, the first. Its header, after the file's 100
    // bytes, has the number of rows at offset 3.
    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(bytes[103..105], [0, 2]);
    bytes[104] = 1;
    fs::write(&path, bytes).unwrap();
    let tables: Vec<String> = open()
        .prepare("SELECT name FROM sqlite_schema")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(tables, ["sessions"], "SQLite itself reads on");
    check(&open()).unwrap_err();
}

#[test]
fn the_check_covers_every_table_an_import_reads_and_its_indexes() {
    let mut covered = std::collections::BTreeSet::new();
    for schema in SCHEMAS {
        let old = Old::new(schema, "DELETE", false);
        let sound = fs::read(old.path()).unwrap();
        let names: Vec<(String, String)> = Connection::open(old.path())
            .unwrap()
            .prepare("SELECT name, tbl_name FROM sqlite_schema WHERE rootpage > 0 ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (name, table) in names {
            if READ_TABLES.contains(&table.as_str()) {
                old.damage(&name);
                assert_damaged(&old, &name);
                fs::write(old.path(), &sound).unwrap();
                covered.insert(table);
            }
        }
        assert!(old.take().0.unwrap().is_some(), "the store itself is sound");
    }
    assert!(covered.iter().eq(READ_TABLES), "{covered:?}");
}

#[test]
fn damage_that_no_import_reads_keeps_nobody_from_importing() {
    let old = Old::new(SCHEMAS[0], "WAL", true);
    old.damage("source_contents");
    assert!(old.take().0.unwrap().is_some());
}

#[test]
fn sqlite_backup_failure_has_its_own_cause_and_removes_the_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = Connection::open_in_memory().unwrap();
    source
        .execute_batch(
            "CREATE TABLE fixture (data BLOB); INSERT INTO fixture VALUES (randomblob(65536));",
        )
        .unwrap();
    let attempt = || {
        let mut snapshot = create(&dir.path().join("mc.db"))?;
        snapshot.connection =
            Connection::open_with_flags(snapshot.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        backup_into(&source, snapshot.connection())?;
        Ok::<_, Refusal>(snapshot)
    };
    match attempt().unwrap_err() {
        Refusal::StoreUnavailable {
            detail:
                Cause {
                    cause: StoreUnavailableCause::SnapshotFailed,
                },
            message,
        } => assert!(
            message.contains("attempt to write a readonly database"),
            "{message}"
        ),
        other => panic!("unexpected refusal: {other:?}"),
    }
    assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
}
