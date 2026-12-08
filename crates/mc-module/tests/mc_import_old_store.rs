use std::fs;
use std::path::{Path, PathBuf};

use mc_module::context_db::ContextDb;
use mc_module::import::old_store::{read, Busy, OldStoreRead};
use mc_module::import::wire::{StoreState, StoreUnavailableCause};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use sha2::{Digest, Sha256};

const SCHEMA_95: &str = include_str!("../testdata/context-schema-95.sql");
const SCHEMA_105: &str = include_str!("../testdata/context-schema.sql");

struct Stores {
    root: tempfile::TempDir,
    module: ContextDb,
    module_path: PathBuf,
    old: PathBuf,
}

impl Stores {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // The real store path comes from the handle even with a custom name.
        let module_path = root.path().join("selected-module.db");
        let module = ContextDb::create_for_tests(&module_path).unwrap();
        let old = root.path().join("context.db");
        Self {
            root,
            module,
            module_path,
            old,
        }
    }
}

fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

fn digest(path: &Path) -> Option<[u8; 32]> {
    match fs::read(path) {
        Ok(bytes) => Some(Sha256::digest(bytes).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("{}: {error}", path.display()),
    }
}

fn digests(path: &Path) -> [Option<[u8; 32]>; 2] {
    [digest(path), digest(&wal_path(path))]
}

fn read_unchanged<T>(
    path: &Path,
    module: &ContextDb,
    callback: impl FnMut(&Connection) -> T,
) -> Result<OldStoreRead<T>, Busy> {
    let before = digests(path);
    let result = read(path, module, callback);
    assert_eq!(
        digests(path),
        before,
        "{} and its WAL must not change",
        path.display()
    );
    result
}

fn create_plugin(path: &Path, schema: i64, wal: bool) -> Connection {
    let conn = Connection::open(path).unwrap();
    if wal {
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
    }
    match schema {
        95 | 105 => {
            let fixture = if schema == 95 { SCHEMA_95 } else { SCHEMA_105 };
            conn.execute_batch(&fixture.replace(":applied_at", "0"))
                .unwrap();
        }
        _ => {
            conn.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);")
                .unwrap();
            conn.execute("INSERT INTO schema_migrations VALUES (?1)", [schema])
                .unwrap();
        }
    }
    conn.execute_batch("CREATE TABLE witness(value INTEGER); INSERT INTO witness VALUES (41);")
        .unwrap();
    conn
}

fn witness(conn: &Connection) -> i64 {
    assert!(conn.is_readonly("main").unwrap());
    conn.query_row("SELECT SUM(value) FROM witness", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn missing_old_file_and_missing_parent_are_none() {
    let stores = Stores::new();
    for path in [&stores.old, &stores.root.path().join("absent/context.db")] {
        let result =
            read_unchanged(path, &stores.module, |_| panic!("missing store opened")).unwrap();
        assert_eq!(result.status().state, StoreState::None);
        assert_eq!(result.status().schema, None);
    }
}

#[test]
fn only_schemas_95_through_105_are_plugin_stores() {
    let stores = Stores::new();
    for schema in 94..=106 {
        let path = stores.root.path().join(format!("context-{schema}.db"));
        drop(create_plugin(&path, schema, false));
        let result = read_unchanged(&path, &stores.module, witness).unwrap();
        assert_eq!(result.status().schema, Some(schema));
        if (95..=105).contains(&schema) {
            assert!(
                matches!(result, OldStoreRead::Plugin { value: 41, .. }),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(
                    result,
                    OldStoreRead::Unreadable {
                        cause: StoreUnavailableCause::Unreadable,
                        ..
                    }
                ),
                "{result:?}"
            );
        }
    }
}

#[test]
fn corrupt_old_store_is_unreadable_with_no_schema() {
    let stores = Stores::new();
    fs::write(&stores.old, b"not a SQLite store").unwrap();
    let result = read_unchanged(&stores.old, &stores.module, |_| {
        panic!("corrupt store opened")
    })
    .unwrap();
    assert_eq!(result.status().state, StoreState::Unreadable);
    assert_eq!(result.status().schema, None);
    assert!(matches!(
        result,
        OldStoreRead::Unreadable {
            cause: StoreUnavailableCause::Unreadable,
            ..
        }
    ));
}

fn assert_split_missing(path: &Path, module: &ContextDb) {
    let result =
        read_unchanged(path, module, |_| panic!("module store read as old store")).unwrap();
    assert!(
        matches!(
            result,
            OldStoreRead::Unreadable {
                cause: StoreUnavailableCause::SplitMissing,
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(result.status().state, StoreState::Unreadable);
    assert_eq!(result.status().schema, None);
}

#[test]
fn hard_linked_module_store_is_split_missing() {
    let stores = Stores::new();
    fs::hard_link(&stores.module_path, &stores.old).unwrap();
    assert_split_missing(&stores.old, &stores.module);
}

#[test]
fn identical_module_path_is_split_missing() {
    let stores = Stores::new();
    assert_split_missing(&stores.module_path, &stores.module);
}

#[cfg(unix)]
#[test]
fn file_symlink_to_module_store_is_split_missing() {
    let stores = Stores::new();
    std::os::unix::fs::symlink(&stores.module_path, &stores.old).unwrap();
    assert_split_missing(&stores.old, &stores.module);
}

#[cfg(unix)]
#[test]
fn symlinked_module_parent_is_split_missing() {
    let stores = Stores::new();
    let link = stores.root.path().join("alias");
    std::os::unix::fs::symlink(stores.root.path(), &link).unwrap();
    assert_split_missing(
        &link.join(stores.module_path.file_name().unwrap()),
        &stores.module,
    );
}

#[cfg(unix)]
#[test]
fn module_path_is_from_sqlite_not_the_path_passed_to_open() {
    let stores = Stores::new();
    let alias = stores.root.path().join("module-link");
    std::os::unix::fs::symlink(&stores.module_path, &alias).unwrap();
    let second_handle = ContextDb::open(&alias).unwrap();
    fs::remove_file(alias).unwrap();
    assert_split_missing(&stores.module_path, &second_handle);
}

#[test]
fn exclusive_rollback_writer_makes_the_old_store_busy() {
    let stores = Stores::new();
    let writer = create_plugin(&stores.old, 95, false);
    writer
        .execute_batch("BEGIN EXCLUSIVE; INSERT INTO witness VALUES (1);")
        .unwrap();
    // Prove the fixture gives SQLITE_BUSY, not a malformed SQLite or schema error.
    let probe = Connection::open_with_flags(&stores.old, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    probe.busy_timeout(std::time::Duration::ZERO).unwrap();
    let error = probe
        .query_row("SELECT * FROM witness", [], |_| Ok(()))
        .unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    assert_eq!(
        read_unchanged(&stores.old, &stores.module, |_| panic!(
            "locked store opened"
        ))
        .unwrap_err(),
        Busy,
    );
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(matches!(
        read_unchanged(&stores.old, &stores.module, witness).unwrap(),
        OldStoreRead::Plugin { value: 41, .. }
    ));
}

#[test]
fn live_wal_read_preserves_files_and_excludes_uncommitted_rows() {
    let stores = Stores::new();
    for schema in [95, 105] {
        let path = stores.root.path().join(format!("wal-{schema}.db"));
        let writer = create_plugin(&path, schema, true);
        assert!(fs::metadata(wal_path(&path)).unwrap().len() > 0);
        assert!(matches!(
            read_unchanged(&path, &stores.module, witness).unwrap(),
            OldStoreRead::Plugin { value: 41, .. }
        ));
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO witness VALUES (1);")
            .unwrap();
        let result = read_unchanged(&path, &stores.module, witness).unwrap();
        assert_eq!(result.status().schema, Some(schema));
        assert!(matches!(result, OldStoreRead::Plugin { value: 41, .. }));
        assert!(!writer.is_autocommit());
    }
}

#[test]
fn closed_wal_store_is_readable_without_creating_a_wal() {
    let stores = Stores::new();
    drop(create_plugin(&stores.old, 105, true));
    assert!(!wal_path(&stores.old).exists());
    let result = read_unchanged(&stores.old, &stores.module, witness).unwrap();
    assert!(matches!(
        result,
        OldStoreRead::Plugin {
            schema: 105,
            value: 41
        }
    ));
}

#[test]
fn new_wal_during_immutable_read_retries_using_the_live_wal() {
    let stores = Stores::new();
    drop(create_plugin(&stores.old, 105, true));
    assert!(!wal_path(&stores.old).exists());
    let mut writer = None;
    let mut written = None;
    let result = read(&stores.old, &stores.module, |conn| {
        let observed = witness(conn);
        if writer.is_none() {
            assert_eq!(observed, 41);
            let opened = Connection::open(&stores.old).unwrap();
            opened.execute_batch("INSERT INTO witness VALUES (1); BEGIN IMMEDIATE; INSERT INTO witness VALUES (2);").unwrap();
            assert!(fs::metadata(wal_path(&stores.old)).unwrap().len() > 0);
            written = Some(digests(&stores.old));
            writer = Some(opened);
        }
        observed
    }).unwrap();
    assert!(
        matches!(
            result,
            OldStoreRead::Plugin {
                schema: 105,
                value: 42
            }
        ),
        "{result:?}"
    );
    assert_eq!(Some(digests(&stores.old)), written);
    assert!(!writer.unwrap().is_autocommit());
}

#[test]
fn fast_closing_writer_with_same_size_and_counter_retries_immutable_read() {
    let stores = Stores::new();
    drop(create_plugin(&stores.old, 105, true));
    let wal = wal_path(&stores.old);
    assert!(!wal.exists());
    // SQLite can checkpoint the new row without updating the page-one counter.
    let before = fs::read(&stores.old).unwrap();
    filetime::set_file_mtime(
        &stores.old,
        filetime::FileTime::from_unix_time(1_000_000_000, 0),
    )
    .unwrap();
    let before_mtime = fs::metadata(&stores.old).unwrap().modified().unwrap();
    let mut attempts = 0;
    let result = read(&stores.old, &stores.module, |conn| {
        attempts += 1;
        let observed = witness(conn);
        if attempts == 1 {
            let writer = Connection::open(&stores.old).unwrap();
            writer
                .execute_batch("UPDATE witness SET value = 42")
                .unwrap();
            drop(writer);
            assert!(!wal.exists());
            let after = fs::read(&stores.old).unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after[24..28], before[24..28]);
            assert_ne!(
                fs::metadata(&stores.old).unwrap().modified().unwrap(),
                before_mtime
            );
        }
        observed
    })
    .unwrap();
    assert!(
        matches!(
            result,
            OldStoreRead::Plugin {
                schema: 105,
                value: 42
            }
        ),
        "{result:?}"
    );
    assert_eq!(attempts, 2);
    assert!(!wal.exists());
}

#[test]
fn immutable_snapshot_that_fails_quick_check_twice_is_busy() {
    use std::io::{Seek, SeekFrom, Write};

    let stores = Stores::new();
    let writer = create_plugin(&stores.old, 105, true);
    writer
        .execute_batch("CREATE TABLE broken(value INTEGER); INSERT INTO broken VALUES(1);")
        .unwrap();
    let root_page: i64 = writer
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'broken'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let page_size: i64 = writer
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    drop(writer);
    assert!(!wal_path(&stores.old).exists());
    assert!(root_page > 1);
    // Corrupt a separate table so the schema and witness still read, but the
    // snapshot-wide check sees the invalid b-tree page type.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&stores.old)
        .unwrap();
    let page_offset = u64::try_from((root_page - 1) * page_size).unwrap();
    file.seek(SeekFrom::Start(page_offset)).unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);
    let mut attempts = 0;
    let result = read_unchanged(&stores.old, &stores.module, |conn| {
        attempts += 1;
        witness(conn)
    });
    assert_eq!(result.unwrap_err(), Busy);
    assert_eq!(attempts, 2);
}
