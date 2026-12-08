use std::fs;
use std::path::{Path, PathBuf};

use mc_module::context_db::{ContextDb, SCHEMA_VERSION};
use mc_module::import::snapshot::take;
use mc_module::import::wire::{Cause, Refusal, StoreUnavailableCause};
use rusqlite::Connection;

const SCHEMA_95: &str = include_str!("../testdata/context-schema-95.sql");
const SCHEMA_105: &str = include_str!("../testdata/context-schema.sql");

fn legacy(path: &Path, schema: &str) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&schema.replace(":applied_at", "0"))
        .unwrap();
    conn
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn bytes(path: &Path) -> Vec<Option<Vec<u8>>> {
    ["", "-wal", "-journal"]
        .into_iter()
        .map(|suffix| match fs::read(sidecar(path, suffix)) {
            Ok(data) => Some(data),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("{}: {error}", path.display()),
        })
        .collect()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    entries
}

fn version(conn: &Connection) -> i64 {
    conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn schema_95_snapshot_reads_committed_wal_and_leaves_both_stores_unchanged() {
    let module = tempfile::tempdir().unwrap();
    let module_path = module.path().join("mc.db");
    let db = ContextDb::create(&module_path).unwrap();
    let old = tempfile::tempdir().unwrap();
    let old_path = old.path().join("context.db");
    let writer = legacy(&old_path, SCHEMA_95);
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             INSERT INTO notes(content, created_at, updated_at) VALUES ('committed', 1, 1);
             BEGIN IMMEDIATE;
             INSERT INTO notes(content, created_at, updated_at) VALUES ('uncommitted', 2, 2);",
        )
        .unwrap();
    assert_eq!(version(&writer), 95);
    let old_before = bytes(&old_path);
    assert!(old_before[1].as_ref().is_some_and(|wal| !wal.is_empty()));
    let module_before = bytes(&module_path);
    let folder_before = entries(module.path());

    let mut snapshot = take(&old_path, &db).unwrap().unwrap();
    let snapshot_path = snapshot.path().to_owned();
    let module_dir = module.path().canonicalize().unwrap();
    assert_eq!(snapshot_path.parent(), Some(module_dir.as_path()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&snapshot_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(entries(module.path()).len(), folder_before.len() + 1);
    let conn = snapshot.connection();
    assert_eq!(version(conn), i64::from(SCHEMA_VERSION));
    let notes: Vec<String> = conn
        .prepare("SELECT content FROM notes ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(notes, ["committed"]);
    assert_eq!(conn.execute("DELETE FROM notes", []).unwrap(), 1);
    drop(snapshot);
    assert_eq!(entries(module.path()), folder_before);
    assert_eq!(bytes(&module_path), module_before);
    assert_eq!(bytes(&old_path), old_before);
    assert_eq!(version(&writer), 95);
}

#[test]
fn schema_105_snapshot_does_not_create_the_old_wal() {
    let dir = tempfile::tempdir().unwrap();
    let old_path = dir.path().join("context.db");
    let old = legacy(&old_path, SCHEMA_105);
    assert_eq!(version(&old), 105);
    old.pragma_update(None, "journal_mode", "WAL").unwrap();
    drop(old);
    let before = bytes(&old_path);
    assert!(before[1].is_none());
    let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
    let mut snapshot = take(&old_path, &db).unwrap().unwrap();
    assert_eq!(version(snapshot.connection()), i64::from(SCHEMA_VERSION));
    drop(snapshot);
    assert_eq!(bytes(&old_path), before);
    assert!(!sidecar(&old_path, "-shm").exists());
}

#[test]
fn failed_migration_deletes_the_snapshot_and_changes_neither_store() {
    let dir = tempfile::tempdir().unwrap();
    let old_path = dir.path().join("context.db");
    let module_path = dir.path().join("mc.db");
    let old = legacy(&old_path, SCHEMA_105);
    old.execute_batch("CREATE TABLE mc_import_origins (sentinel TEXT);")
        .unwrap();
    drop(old);
    let db = ContextDb::create(&module_path).unwrap();
    let (old_before, module_before, folder_before) =
        (bytes(&old_path), bytes(&module_path), entries(dir.path()));
    let refusal = take(&old_path, &db).unwrap_err();
    match refusal {
        Refusal::StoreUnavailable {
            detail:
                Cause {
                    cause: StoreUnavailableCause::MigrationFailed,
                },
            message,
        } => {
            assert!(message.contains("migration 115"), "{message}");
            assert!(message.contains("mc_import_origins"), "{message}");
        }
        other => panic!("unexpected refusal: {other:?}"),
    }
    assert_eq!(entries(dir.path()), folder_before);
    assert_eq!(bytes(&module_path), module_before);
    assert_eq!(bytes(&old_path), old_before);
}

#[test]
fn a_missing_store_needs_no_snapshot_and_schema_95_is_not_upgraded_by_a_normal_open() {
    let dir = tempfile::tempdir().unwrap();
    let old_path = dir.path().join("context.db");
    let db = ContextDb::create(&dir.path().join("mc.db")).unwrap();
    let folder_before = entries(dir.path());
    assert!(take(&old_path, &db).unwrap().is_none());
    assert_eq!(entries(dir.path()), folder_before);

    let wrong_module_path = dir.path().join("wrong-module.db");
    drop(legacy(&wrong_module_path, SCHEMA_95));
    let before = bytes(&wrong_module_path);
    let error = ContextDb::open(&wrong_module_path).err().unwrap();
    assert!(error.contains("schema version 95 is older"), "{error}");
    assert_eq!(bytes(&wrong_module_path), before);
}

#[tokio::test]
async fn startup_removes_only_its_own_stale_snapshot_and_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let module_path = dir.path().join("mc.db");
    let other_path = dir.path().join("other.db");
    let old_path = dir.path().join("context.db");
    drop(legacy(&old_path, SCHEMA_105));
    let make_orphan = |path| {
        let db = ContextDb::create(path).unwrap();
        let snapshot = take(&old_path, &db).unwrap().unwrap();
        let snapshot_path = snapshot.path().to_owned();
        drop(snapshot);
        // Simulate the file an abruptly stopped process could not remove.
        fs::write(&snapshot_path, b"private backup").unwrap();
        snapshot_path
    };
    let stale = make_orphan(&module_path);
    let other = make_orphan(&other_path);
    let suffix = sidecar(&stale, "-journal");
    fs::write(&suffix, b"leftover journal").unwrap();
    let unrelated = sidecar(&stale, ".notes");
    fs::write(&unrelated, b"keep me").unwrap();
    let sibling_folder = tempfile::tempdir().unwrap();
    let sibling = sibling_folder.path().join(stale.file_name().unwrap());
    fs::write(&sibling, b"keep me too").unwrap();
    #[cfg(unix)]
    let link = {
        let alias = sidecar(&stale, "-wal");
        std::os::unix::fs::symlink(&old_path, &alias).unwrap();
        alias
    };

    let _guard = mc_module::serving_lock::acquire(&module_path, std::time::Duration::ZERO)
        .await
        .unwrap();
    drop(mc_module::context_store_startup::open(&module_path).unwrap());
    assert!(!stale.exists());
    assert!(!suffix.exists());
    for keep in [other, unrelated, sibling, old_path] {
        assert!(keep.exists(), "{}", keep.display());
    }
    #[cfg(unix)]
    assert!(link.is_symlink());
}
