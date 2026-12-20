use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mc_module::context_db::ContextDb;
use mc_module::import::project::project;
use mc_module::import::wire::ProjectParams;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

const SCHEMA_95: &str = include_str!("../testdata/context-schema-95.sql");
const SCHEMA_105: &str = include_str!("../testdata/context-schema.sql");

struct Fixture {
    dir: tempfile::TempDir,
    old: PathBuf,
    module: Arc<ContextDb>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("context.db");
        let module = Arc::new(ContextDb::create(&dir.path().join("mc.db")).unwrap());
        Self { dir, old, module }
    }

    fn legacy(&self, schema: &str) -> Connection {
        let conn = Connection::open(&self.old).unwrap();
        conn.execute_batch(&schema.replace(":applied_at", "0"))
            .unwrap();
        conn
    }

    fn folder(&self, name: &str) -> (PathBuf, String) {
        let folder = self.dir.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        let hash = format!("{:x}", md5::compute(folder.to_str().unwrap()));
        (folder, format!("dir:{}", &hash[..12]))
    }

    fn execute(&self, sql: &str) {
        self.module
            .with_connection(|db| db.execute_batch(sql).unwrap());
    }

    fn value<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.module
            .with_connection(|db| db.query_row(sql, [], |row| row.get(0)).unwrap())
    }

    fn assert_detached(&self) {
        assert_eq!(
            self.value::<i64>(
                "SELECT count(*) FROM pragma_database_list WHERE name = 'import_source'"
            ),
            0
        );
        assert!(fs::read_dir(self.dir.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("mc-import-snapshot-")
        }));
    }
}

fn request(id: &str, project_id: &str, folders: &[&Path]) -> ProjectParams {
    ProjectParams {
        import_id: id.into(),
        project_id: project_id.into(),
        folders: folders
            .iter()
            .map(|folder| folder.to_str().unwrap().to_owned())
            .collect(),
    }
}

fn legacy_memory(conn: &Connection, id: i64, owner: &str, content: &str, hash: &str) {
    conn.execute(
        "INSERT INTO memories(id, project_path, category, content, normalized_hash,
                              first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, ?2, 'CONSTRAINTS', ?3, ?4, 1, 1, 1, 1)",
        params![id, owner, content, hash],
    )
    .unwrap();
}

fn user_memory(conn: &Connection, content: &str) {
    conn.execute(
        "INSERT INTO user_memories(content, promoted_at, created_at, updated_at) VALUES (?1, 3, 1, 2)",
        [content],
    ).unwrap();
}

#[tokio::test]
async fn copies_all_children_and_remaps_references_in_an_upgraded_snapshot() {
    let f = Fixture::new();
    let old = f.legacy(SCHEMA_105);
    let (a, key_a) = f.folder("a");
    let (b, key_b) = f.folder("b");
    legacy_memory(&old, 4, &key_a, "Archived source", "archived");
    legacy_memory(&old, 5, &key_b, "Successor", "successor");
    legacy_memory(&old, 6, "dir:unclaimed", "Unclaimed", "unclaimed");
    old.execute_batch(
        "UPDATE memories SET status = 'archived', superseded_by_memory_id = 5, merged_from = '5,6' WHERE id = 4;
         INSERT INTO memory_history(id, memory_id, revision, previous_text, applied_at, reason, evidence_json,
                                    source_ids_json, decision_key)
             VALUES (19, 4, 1, 'earlier', 1, 'test', '{}', '[]', 'old-decision');
         INSERT INTO memory_clause_evidence VALUES (4, 1, 0, 'clause', '{}');
         INSERT INTO memory_embeddings(memory_id, model_id, embedding) VALUES (4, 'text-model', x'0102');
         INSERT INTO memory_verifications VALUES (4, 'a.rs', 3, 2, 'mapper');
         INSERT INTO memory_successor_links VALUES (4, 5, 'successor'), (4, 6, 'unclaimed');
         INSERT INTO memory_conflict_links VALUES (4, 5, 'conflict');"
    ).unwrap();
    f.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                              first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (80, 'project', 'other', 'constraints', 'constraint', 'other', 'other', 1, 1, 1, 1);"
    );

    // Import the higher origin id first: the conflict link must sort its
    // destination ids, not simply copy the old left/right positions.
    assert_eq!(
        project(request("one", "pj-a", &[&b]), &f.old, f.module.clone())
            .await
            .unwrap()
            .memories,
        1
    );
    let done = project(
        request("two", "pj-a", &[&a, &b, &a]),
        &f.old,
        f.module.clone(),
    )
    .await
    .unwrap();
    assert_eq!((done.memories, done.already_present.memories), (1, 1));
    assert_eq!(
        f.value::<String>(
            "SELECT owner_id || ':' || source_project_id FROM memories WHERE id = 82"
        ),
        "pj-a:pj-a"
    );
    assert_eq!(
        f.value::<i64>("SELECT superseded_by_memory_id FROM memories WHERE id = 82"),
        81
    );
    assert_eq!(
        f.value::<String>("SELECT merged_from FROM memories WHERE id = 82"),
        "[81]"
    );
    assert_eq!(
        f.value::<String>(
            "SELECT previous_text FROM memory_history WHERE id <> 19 AND memory_id = 82"
        ),
        "earlier"
    );
    assert_eq!(
        f.value::<String>("SELECT text_hash FROM memory_clause_evidence WHERE memory_id = 82"),
        "clause"
    );
    assert_eq!(
        f.value::<String>(
            "SELECT model_id || ':' || hex(embedding) FROM memory_embeddings WHERE memory_id = 82"
        ),
        "text-model:0102"
    );
    assert_eq!(
        f.value::<String>("SELECT file_path FROM memory_verifications WHERE memory_id = 82"),
        "a.rs"
    );
    assert_eq!(
        f.value::<String>("SELECT json_array(source_id, successor_id) FROM memory_successor_links"),
        "[82,81]"
    );
    assert_eq!(
        f.value::<String>("SELECT json_array(left_id, right_id) FROM memory_conflict_links"),
        "[81,82]"
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE namespace = 'pj-a'"),
        8
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM identity_merge_log"), 0);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memories WHERE id = 82 AND global_id IS NULL"),
        1
    );
    f.assert_detached();

    old.execute(
        "INSERT INTO memory_verifications VALUES (4, 'later.rs', 4, 3, 'mapper')",
        [],
    )
    .unwrap();
    let repeat = project(
        request("new-child", "pj-a", &[&a, &b]),
        &f.old,
        f.module.clone(),
    )
    .await
    .unwrap();
    assert_eq!((repeat.memories, repeat.already_present.memories), (0, 2));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE import_id = 'new-child' AND source_table = 'memory_verifications'"), 1);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memory_verifications WHERE memory_id = 82"),
        2
    );
}

#[tokio::test]
async fn user_memories_and_derived_profile_are_shared_across_projects() {
    let f = Fixture::new();
    let old = f.legacy(SCHEMA_95);
    let (a, key_a) = f.folder("a");
    let (b, key_b) = f.folder("b");
    legacy_memory(&old, 20, &key_a, "A", "a");
    user_memory(&old, "Keep the API examples brief.");

    let first = project(request("a-one", "pj-a", &[&a]), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!((first.memories, first.user_memories), (1, 1));
    assert_eq!(
        f.module.user_profile().unwrap(),
        (vec!["Keep the API examples brief.".into()], 1)
    );
    // This advances the allocated id of the migrated user row in the next
    // snapshot. Looking up the snapshot id instead of the original fails.
    legacy_memory(&old, 50, &key_b, "B", "b");
    let second = project(request("b-one", "pj-b", &[&b]), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!(
        (
            second.memories,
            second.user_memories,
            second.already_present.user_memories
        ),
        (1, 0, 1)
    );
    assert_eq!(
        f.value::<i64>(
            "SELECT count(*) FROM memories WHERE level = 'global' AND owner_id = 'self'"
        ),
        1
    );
    assert_eq!(f.value::<String>("SELECT namespace || ':' || source_key FROM mc_import_origins WHERE source_table = 'user_memories'"), "user:1");
    assert_eq!(
        f.module.user_profile().unwrap(),
        (vec!["Keep the API examples brief.".into()], 1)
    );

    user_memory(&old, "Use UTC in logs.");
    legacy_memory(&old, 51, &key_a, "Later A", "later-a");
    let third = project(request("a-two", "pj-a", &[&a]), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!(
        (third.user_memories, third.already_present.user_memories),
        (1, 1)
    );
    assert_eq!((third.memories, third.already_present.memories), (1, 1));
    assert_eq!(f.value::<Option<String>>("SELECT json_extract(metadata_json, '$.identity_merge_review') FROM memories WHERE content = 'Later A'"), None);
    assert_eq!(
        f.module.user_profile().unwrap(),
        (
            vec![
                "Keep the API examples brief.".into(),
                "Use UTC in logs.".into()
            ],
            2
        )
    );
}

#[tokio::test]
async fn live_project_collisions_archive_or_mark_for_review_without_touching_source() {
    let f = Fixture::new();
    let (a, key) = f.folder("a");
    let old = f.legacy(SCHEMA_105);
    old.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    legacy_memory(&old, 1, &key, "  SAME text", "stale");
    legacy_memory(&old, 2, &key, "Different text", "collision");
    legacy_memory(&old, 3, &key, "A new text in an existing category", "new");
    old.execute_batch(
        "INSERT INTO memory_verifications VALUES (1, 'same.rs', 5, 1, 'old'), (1, 'other.rs', 3, 5, 'older');
         BEGIN IMMEDIATE;"
    ).unwrap();
    legacy_memory(&old, 4, &key, "Uncommitted", "hidden");
    let digest = |path: &Path| Sha256::digest(fs::read(path).unwrap());
    let wal = f.dir.path().join("context.db-wal");
    let before = (digest(&f.old), digest(&wal));
    f.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                              first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (1, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', 'same TEXT', 'stale', 4, 4, 4, 4),
                (2, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', 'Existing text', 'collision', 1, 1, 1, 1),
                (3, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', 'Existing renamed hash',
                 'collision:identity-conflict:2', 1, 1, 1, 1);
         INSERT INTO memory_verifications VALUES (1, 'same.rs', 4, 2, 'local');"
    );

    let done = project(request("first", "pj-a", &[&a]), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!(done.memories, 3);
    assert_eq!(
        f.value::<String>(
            "SELECT status || ':' || superseded_by_memory_id FROM memories WHERE id = 4"
        ),
        "archived:1"
    );
    assert_eq!(f.value::<String>("SELECT seen_count || ':' || first_seen_at || ':' || merged_from FROM memories WHERE id = 1"), "2:1:[4]");
    assert_eq!(f.value::<String>("SELECT verified_at || ':' || mapped_at || ':' || mapping_origin FROM memory_verifications WHERE memory_id = 1 AND file_path = 'same.rs'"), "5:2:local");
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memory_verifications WHERE memory_id = 1"),
        2
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memory_verifications WHERE memory_id = 4"),
        0
    );
    assert_eq!(f.value::<String>("SELECT destination_key FROM mc_import_origins WHERE source_table = 'memory_verifications' AND source_key = '[1,\"same.rs\"]'"), "[1,\"same.rs\"]");
    assert_eq!(
        f.value::<String>("SELECT normalized_hash FROM memories WHERE id = 5"),
        "collision:identity-conflict:2:"
    );
    assert_eq!(f.value::<String>("SELECT json_extract(metadata_json, '$.identity_merge_original_hash') FROM memories WHERE id = 5"), "collision");
    assert_eq!(f.value::<String>("SELECT json_extract(metadata_json, '$.identity_merge_review') FROM memories WHERE id = 6"), key);

    let repeat = project(request("repeat", "pj-a", &[&a]), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!((repeat.memories, repeat.already_present.memories), (0, 3));
    assert_eq!(
        f.value::<i64>("SELECT seen_count FROM memories WHERE id = 1"),
        2
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM identity_merge_log"), 0);
    assert_eq!((digest(&f.old), digest(&wal)), before);
    f.assert_detached();
}

#[tokio::test]
async fn none_skips_folders_and_bad_folders_copy_nothing_from_a_present_store() {
    let f = Fixture::new();
    let missing = f.dir.path().join("missing");
    let params = request("first", "pj-a", &[&missing]);
    let none = project(params.clone(), &f.old, f.module.clone())
        .await
        .unwrap();
    assert_eq!((none.memories, none.user_memories), (0, 0));

    let (real, key) = f.folder("real");
    let old = f.legacy(SCHEMA_105);
    legacy_memory(&old, 1, &key, "A", "a");
    user_memory(&old, "User row");
    let missing_error = project(
        request("first", "pj-a", &[&real, &missing]),
        &f.old,
        f.module.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        serde_json::to_value(missing_error).unwrap()["code"],
        "folder_key_unavailable"
    );
    let (broken, _) = f.folder("refused");
    fs::write(broken.join(".git"), "gitdir: nonexistent\n").unwrap();
    let refused = project(
        request("first", "pj-a", &[&real, &broken]),
        &f.old,
        f.module.clone(),
    )
    .await
    .unwrap_err();
    let refusal = serde_json::to_value(refused).unwrap();
    assert_eq!(refusal["code"], "folder_key_unavailable");
    assert!(refusal["detail"]["reason"]
        .as_str()
        .unwrap()
        .starts_with("git rev-list failed:"));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins"), 0);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 0);
    f.assert_detached();
}

#[tokio::test]
async fn project_writer_contention_refuses_cleanly_and_can_resume() {
    let f = Fixture::new();
    let old = f.legacy(SCHEMA_105);
    let (folder, key) = f.folder("shared");
    legacy_memory(&old, 1, &key, "Shared legacy key", "shared");
    user_memory(&old, "User fact");
    let params = request("held", "pj-a", &[&folder]);

    // Keep the lock until the normal store deadline actually expires. The
    // refusal must not depend on how quickly the other import happens to run.
    let mut other = Connection::open(f.dir.path().join("mc.db")).unwrap();
    let lock = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let error = project(params.clone(), &f.old, f.module.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code, "busy");
    assert_eq!(
        serde_json::to_value(error).unwrap()["detail"]["retry_after_ms"],
        2000
    );
    f.assert_detached();
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins"), 0);
    lock.rollback().unwrap();
    let done = project(params, &f.old, f.module.clone()).await.unwrap();
    assert_eq!((done.memories, done.user_memories), (1, 1));
    f.assert_detached();
}

#[tokio::test]
async fn concurrent_projects_copy_shared_user_origins_only_once() {
    let f = Fixture::new();
    let old = f.legacy(SCHEMA_105);
    let (shared, key) = f.folder("shared");
    legacy_memory(&old, 1, &key, "Shared legacy key", "shared");
    for n in 1..=104 {
        user_memory(&old, &format!("User fact {n}"));
    }
    let second_db = Arc::new(ContextDb::open(&f.dir.path().join("mc.db")).unwrap());
    // Exercise two successful writers even on slow disks. The separate lock
    // test covers the normal deadline; here each connection must wait for the
    // other's batch rather than racing that deadline.
    for db in [&f.module, &second_db] {
        db.with_connection(|conn| {
            conn.busy_timeout(std::time::Duration::from_secs(30))
                .unwrap()
        });
    }
    let (a, b) = tokio::join!(
        project(request("a", "pj-a", &[&shared]), &f.old, f.module.clone()),
        project(request("b", "pj-b", &[&shared]), &f.old, second_db),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((a.memories, b.memories), (1, 1));
    assert_eq!(a.user_memories + b.user_memories, 104);
    assert_eq!(
        a.already_present.user_memories + b.already_present.user_memories,
        104
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memories WHERE level = 'global'"),
        104
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE namespace = 'user'"),
        104
    );
    f.assert_detached();
}

#[tokio::test]
async fn origins_roll_back_with_rows_and_resume_counts_committed_batches() {
    let f = Fixture::new();
    let old = f.legacy(SCHEMA_105);
    let (folder, key) = f.folder("project");
    for id in 1..=101 {
        legacy_memory(&old, id, &key, &format!("Fact {id}"), &format!("hash-{id}"));
    }
    f.execute(
        "CREATE TRIGGER reject_later_origin BEFORE INSERT ON mc_import_origins
         WHEN NEW.source_key = '101' BEGIN SELECT raise(ABORT, 'origin write failed'); END;",
    );
    let params = request("resume", "pj-a", &[&folder]);
    assert!(project(params.clone(), &f.old, f.module.clone())
        .await
        .is_err());
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 100);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins"),
        100
    );
    f.assert_detached();

    f.execute("DROP TRIGGER reject_later_origin;");
    let done = project(params, &f.old, f.module.clone()).await.unwrap();
    assert_eq!((done.memories, done.already_present.memories), (101, 0));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 101);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins"),
        101
    );
}
