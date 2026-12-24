use std::path::{Path, PathBuf};
use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use mc_module::context_db::ContextDb;
use mc_module::import::copies::Copies;
use mc_module::import::wire::{ProjectDone, ProjectParams};
use rusqlite::{params, types::FromSql, Connection};

const SCHEMA_95: &str = include_str!("../testdata/context-schema-95.sql");
const SCHEMA_105: &str = include_str!("../testdata/context-schema.sql");

/// One operation with a copy of the old store to itself.
async fn project(
    params: ProjectParams,
    old: &Path,
    module: Arc<ContextDb>,
) -> Result<ProjectDone, Refusal> {
    mc_module::import::project::project(params, old, module, &Copies::default()).await
}

struct Fixture {
    dir: tempfile::TempDir,
    old: Connection,
    module: Arc<ContextDb>,
}

impl Fixture {
    fn new(schema: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let old = Connection::open(dir.path().join("context.db")).unwrap();
        old.execute_batch(&schema.replace(":applied_at", "0"))
            .unwrap();
        let module = Arc::new(ContextDb::create(&dir.path().join("mc.db")).unwrap());
        Self { dir, old, module }
    }

    fn folder(&self, name: &str) -> (PathBuf, String) {
        let folder = self.dir.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        let hash = format!("{:x}", md5::compute(folder.to_str().unwrap()));
        (folder, format!("dir:{}", &hash[..12]))
    }

    fn sql(&self, sql: &str) {
        self.module
            .with_connection(|db| db.execute_batch(sql))
            .unwrap();
    }

    fn value<T: FromSql>(&self, sql: &str) -> T {
        self.module
            .with_connection(|db| db.query_row(sql, [], |row| row.get(0)))
            .unwrap()
    }

    async fn import(&self, id: &str, owner: &str, folders: &[&Path]) -> ProjectDone {
        project(
            request(id, owner, folders),
            &self.dir.path().join("context.db"),
            self.module.clone(),
        )
        .await
        .unwrap()
    }
}

fn request(id: &str, owner: &str, folders: &[&Path]) -> ProjectParams {
    ProjectParams {
        import_id: id.into(),
        project_id: owner.into(),
        folders: folders
            .iter()
            .map(|path| path.to_str().unwrap().to_owned())
            .collect(),
        old_projects: Vec::new(),
    }
}

fn knowledge(f: &Fixture, key: &str) {
    f.old
        .execute(
            "INSERT INTO notes (id, project_path, type, content, created_at, updated_at, harness,
                            session_id, anchor_ordinal, anchor_block_id, check_hash)
         VALUES (400, ?1, 'smart', 'Keep me', 1, 2, 'omp', 'old-chat', 23, 'old#1', 'check'),
                (401, ?1, 'session', 'Leave me', 1, 2, 'omp', 'old-chat', 23, 'old#1', NULL)",
            [key],
        )
        .unwrap();
    f.old.execute(
        r#"INSERT INTO primers (id, project_path, question, answer, question_embedding, question_embedding_model_id,
                              source_candidate_ids, source_candidate_provenance, created_at, updated_at)
         VALUES (500, ?1, 'New question', 'New answer', x'BEEF', 'text-v2', '[51]', '["old-chat"]', 1, 2),
                (501, ?1, 'Held question', 'Old answer', NULL, NULL, '[]', NULL, 1, 2)"#,
        [key],
    ).unwrap();
    f.old.execute(
        "INSERT INTO git_commits (project_path, sha, short_sha, message, author, committed_at, indexed_at)
         VALUES (?1, 'newsha', 'new', 'Imported commit', 'Author', 1, 2),
                (?1, 'heldsha', 'held', 'Old commit', NULL, 3, 4)",
        [key],
    ).unwrap();
    f.old
        .execute_batch(
            "INSERT INTO git_commit_embeddings (sha, model_id, embedding, created_at)
         VALUES ('newsha', 'model-a', x'A0', 2), ('heldsha', 'model-a', x'A1', 4),
                ('heldsha', 'model-b', x'B2', 4);",
        )
        .unwrap();
}

#[tokio::test]
async fn shared_key_copies_to_each_project_and_only_new_source_rows_copy_on_repeat() {
    let f = Fixture::new(SCHEMA_95);
    let (folder, key) = f.folder("project");
    let alias = folder.join(".");
    assert_ne!(folder.as_os_str(), alias.as_os_str());
    knowledge(&f, &key);
    f.sql(
        "INSERT INTO primers (project_path, question, answer, global_id, revision, created_at, updated_at)
         VALUES ('pj-a', 'Held question', 'Live answer', 'replica-id', 7, 1, 1);
         INSERT INTO git_commits VALUES ('heldsha', 'pj-a', 'held', 'Live commit', NULL, 5, 6);
         INSERT INTO git_commit_embeddings (project_path, sha, model_id, embedding, created_at)
         VALUES ('pj-a', 'heldsha', 'model-a', x'01', 6);",
    );

    let first = f.import("first", "pj-a", &[&folder, &alias, &folder]).await;
    assert_eq!((first.notes, first.primers, first.commits), (1, 1, 1));
    assert_eq!(
        (
            first.already_present.notes,
            first.already_present.primers,
            first.already_present.commits
        ),
        (0, 1, 1)
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM session_projects"), 0);
    assert_eq!(f.value::<String>("SELECT json_array(type, content, harness, session_id, anchor_ordinal, anchor_block_id, check_hash) FROM notes WHERE project_path = 'pj-a' AND id != 400"), r#"["smart","Keep me","omp",null,null,null,"check"]"#);
    assert_eq!(f.value::<String>("SELECT json_array(answer, hex(question_embedding), question_embedding_model_id, global_id, revision) FROM primers WHERE project_path = 'pj-a' AND question = 'New question' AND id != 500"), r#"["New answer","BEEF","text-v2",null,1]"#);
    assert_eq!(
        f.value::<String>("SELECT answer FROM primers WHERE global_id = 'replica-id'"),
        "Live answer"
    );
    assert_eq!(
        f.value::<String>(
            "SELECT message FROM git_commits WHERE project_path = 'pj-a' AND sha = 'heldsha'"
        ),
        "Live commit"
    );
    assert_eq!(f.value::<String>("SELECT hex(embedding) FROM git_commit_embeddings WHERE project_path = 'pj-a' AND sha = 'heldsha' AND model_id = 'model-a'"), "01");
    assert_eq!(f.value::<String>("SELECT hex(embedding) FROM git_commit_embeddings WHERE project_path = 'pj-a' AND sha = 'heldsha' AND model_id = 'model-b'"), "B2");
    assert_eq!(f.value::<i64>("SELECT count(*) FROM git_commits_fts WHERE project_path = 'pj-a' AND message = 'Imported commit'"), 1);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_outbox AS o JOIN primers AS p ON p.id = o.local_id WHERE o.kind = 'primer' AND o.change = 'create' AND p.question = 'New question'"), 1);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE namespace = 'pj-a'"),
        5
    );

    let b = f.import("second", "pj-b", &[&folder]).await;
    assert_eq!((b.notes, b.primers, b.commits), (1, 2, 2));
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM git_commit_embeddings WHERE project_path = 'pj-b'"),
        3
    );

    let repeat = f.import("repeat", "pj-a", &[&folder]).await;
    assert_eq!((repeat.notes, repeat.primers, repeat.commits), (0, 0, 0));
    assert_eq!(
        (
            repeat.already_present.notes,
            repeat.already_present.primers,
            repeat.already_present.commits
        ),
        (1, 2, 2)
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE import_id = 'repeat'"),
        0
    );

    f.old
        .execute_batch(
            "INSERT INTO git_commit_embeddings (sha, model_id, embedding, created_at)
                         VALUES ('newsha', 'model-c', x'C3', 7)",
        )
        .unwrap();
    f.old.execute("INSERT INTO notes (project_path, type, content, created_at, updated_at) VALUES (?1, 'project', 'Later note', 6, 6)", [&key]).unwrap();
    let later = f.import("later", "pj-a", &[&folder]).await;
    assert_eq!(
        (later.notes, later.already_present.notes, later.commits),
        (1, 1, 0)
    );
    assert_eq!(f.value::<String>("SELECT hex(embedding) FROM git_commit_embeddings WHERE project_path = 'pj-a' AND sha = 'newsha' AND model_id = 'model-c'"), "C3");
    f.import("last", "pj-a", &[&folder]).await;
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE import_id = 'later'"),
        2
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE import_id = 'last'"),
        0
    );
}

fn key_file(db: &Connection, project: &str, path: &str, content: &str) {
    db.execute(
        "INSERT INTO project_key_files (project_path, path, content, content_hash, local_token_estimate,
                                        generated_at, generated_by_model, generation_config_hash, stale_reason)
         VALUES (?1, ?2, ?3, 'hash', 3, 5, 'writer-v2', 'config', 'changed')",
        params![project, path, content],
    ).unwrap();
}

#[tokio::test]
async fn bookkeeping_uses_one_decision_per_table_and_preserves_the_first_singletons() {
    let f = Fixture::new(SCHEMA_105);
    let mut folders = [f.folder("left"), f.folder("right")];
    folders.sort_by(|a, b| a.1.cmp(&b.1));
    let [(first_folder, first), (second_folder, second)] = folders;
    // Insert the lexically later key first. Its larger values must not bleed
    // into the winner's singleton rows when both folders map to one project.
    for (key, marker, mark, version) in [(&second, "second", 500, 60), (&first, "first", 5, 6)] {
        f.old
            .execute(
                "INSERT INTO embedding_registrations (project_path, model_id, dims, generation)
             VALUES (?1, ?2, 1536, ?3)",
                params![key, marker, version],
            )
            .unwrap();
        f.old
            .execute(
                "INSERT INTO project_key_files_version VALUES (?1, ?2)",
                params![key, version],
            )
            .unwrap();
        f.old
            .execute(
                "INSERT INTO memory_embedding_watermarks VALUES (?1, ?2, ?2 - 1, ?3)",
                params![key, mark, version],
            )
            .unwrap();
        f.old
            .execute(
                "INSERT INTO memories(id, project_path, category, content, normalized_hash,
                                  first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, 'CONSTRAINTS', ?3, ?3, 1, 1, 1, 1)",
                params![if mark == 5 { 5 } else { 4 }, key, marker],
            )
            .unwrap();
        f.old.execute("INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at) VALUES (?1, ?2, 'review', '{}', 9)", params![key, marker]).unwrap();
        f.old
            .execute(
                "INSERT INTO retrospective_processed_windows VALUES (?1, ?2, ?3)",
                params![key, marker, version],
            )
            .unwrap();
        f.old
            .execute(
                "INSERT INTO embedding_identity_active VALUES (?1, 'commit', ?2, ?3)",
                params![key, marker, version],
            )
            .unwrap();
        key_file(&f.old, key, "same.md", marker);
    }
    f.sql(
        "INSERT INTO embedding_identity_active VALUES ('pj-a', 'memory', 'local', 100);
         INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash,
                               first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (1000, 'project', 'other', 'rule', 'RULE', 'untouched', 'hash', 1, 1, 1, 1);",
    );
    f.import("one", "pj-a", &[&second_folder, &first_folder])
        .await;
    assert_eq!(f.value::<String>("SELECT model_id || ':' || dims || ':' || generation FROM embedding_registrations WHERE project_path = 'pj-a'"), "first:1536:6");
    assert_eq!(
        f.value::<i64>("SELECT version FROM project_key_files_version WHERE project_path = 'pj-a'"),
        6
    );
    assert_eq!(f.value::<i64>("SELECT w.written_memory_id FROM memory_embedding_watermarks AS w JOIN memories AS m ON m.id = w.written_memory_id WHERE w.project_path = 'pj-a' AND m.content = 'first'"), 1002);
    assert_eq!(f.value::<i64>("SELECT embedded_memory_id FROM memory_embedding_watermarks WHERE project_path = 'pj-a'"), 0);
    assert_eq!(
        f.value::<i64>(
            "SELECT updated_at FROM memory_embedding_watermarks WHERE project_path = 'pj-a'"
        ),
        6
    );
    assert_eq!(f.value::<String>("SELECT content || ':' || stale_reason FROM project_key_files WHERE project_path = 'pj-a'"), "first:changed");
    assert_eq!(
        f.value::<i64>(
            "SELECT count(*) FROM retrospective_processed_windows WHERE project_path = 'pj-a'"
        ),
        2
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memory_journal WHERE project_path = 'pj-a' AND decision_key IN ('first@pj-a', 'second@pj-a')"), 2);
    assert_eq!(
        f.value::<String>(
            "SELECT model_id FROM embedding_identity_active WHERE project_path = 'pj-a'"
        ),
        "local"
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_decisions WHERE namespace = 'pj-a' AND import_id = 'one' AND decision = 'copy'"), 4);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE source_table IN ('embedding_registrations', 'project_key_files_version', 'memory_embedding_watermarks')"), 3);
    assert_eq!(f.value::<i64>(&format!("SELECT count(*) FROM mc_import_origins WHERE source_table IN ('embedding_registrations', 'project_key_files_version', 'memory_embedding_watermarks') AND source_key = '{first}'")), 3);

    key_file(&f.old, &first, "later.md", "from the old store");
    f.import("two", "pj-a", &[&second_folder, &first_folder])
        .await;
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM project_key_files WHERE project_path = 'pj-a'"),
        1
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_decisions WHERE import_id = 'two' AND decision = 'skip'"), 5);
}

#[tokio::test]
async fn later_import_appends_bookkeeping_history_by_natural_key() {
    let f = Fixture::new(SCHEMA_105);
    let (folder, key) = f.folder("project");
    let journal = |id, decision, at| {
        f.old.execute(
            "INSERT INTO memory_journal (id, project_path, decision_key, operation, receipt_json, applied_at)
             VALUES (?1, ?2, ?3, 'review', '{}', ?4)",
            params![id, key, decision, at],
        ).unwrap();
    };
    let window = |name, at| {
        f.old
            .execute(
                "INSERT INTO retrospective_processed_windows VALUES (?1, ?2, ?3)",
                params![key, name, at],
            )
            .unwrap();
    };
    journal(1, "old", 10);
    window("old", 10);
    f.import("one", "pj-a", &[&folder]).await;

    f.sql(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
         VALUES ('pj-a', 'local@pj-a', 'review', '{}', 20);
         INSERT INTO retrospective_processed_windows VALUES ('pj-a', 'local', 20);",
    );
    journal(2, "local", 90);
    window("local", 90);
    journal(3, "new", 30);
    window("new", 30);
    f.import("two", "pj-a", &[&folder]).await;
    f.import("three", "pj-a", &[&folder]).await;

    assert_eq!(
        f.value::<String>(
            "SELECT group_concat(decision_key || ':' || applied_at, ',' ORDER BY applied_at)
                          FROM memory_journal WHERE project_path = 'pj-a'"
        ),
        "old@pj-a:10,local@pj-a:20,new@pj-a:30"
    );
    assert_eq!(
        f.value::<String>(
            "SELECT group_concat(window_key || ':' || processed_at, ',' ORDER BY processed_at)
                          FROM retrospective_processed_windows WHERE project_path = 'pj-a'"
        ),
        "old:10,local:20,new:30"
    );
}

#[cfg(unix)]
mod interruption {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use nix::sys::signal::{raise, Signal};
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    use super::*;

    const ROOT: &str = "MC_PROJECT_TABLE_TEST_ROOT";
    const STOP_BEFORE: &str = "MC_PROJECT_TABLE_TEST_STOP_BEFORE";
    const INSERT_NUMBER: &str = "MC_PROJECT_TABLE_TEST_INSERT_NUMBER";

    #[tokio::test]
    #[ignore = "subprocess for project table interruption tests"]
    async fn project_table_import_child() {
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            return;
        };
        let db = Arc::new(ContextDb::open(&root.join("mc.db")).unwrap());
        let before = format!("INSERT INTO main.{} (", std::env::var(STOP_BEFORE).unwrap());
        let remaining = AtomicUsize::new(std::env::var(INSERT_NUMBER).unwrap().parse().unwrap());
        db.with_connection(|conn| {
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    if matches!(event, TraceEvent::Stmt(_, sql) if sql.starts_with(&before))
                        && remaining.fetch_sub(1, Ordering::Relaxed) == 1
                    {
                        // Interrupt before the selected INSERT, without allowing
                        // the importer or SQLite connection to clean up.
                        raise(Signal::SIGKILL).unwrap();
                    }
                }),
            )
        })
        .unwrap();
        let result = project(
            request("resume", "pj-a", &[&root.join("project")]),
            &root.join("context.db"),
            db,
        )
        .await;
        panic!("the child did not reach its interruption point: {result:?}");
    }

    async fn interrupt(f: &Fixture, table: &str, insert: usize) {
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "interruption::project_table_import_child",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", f.dir.path())
            .env(ROOT, f.dir.path())
            .env(STOP_BEFORE, table)
            .env(INSERT_NUMBER, insert.to_string())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(Duration::from_secs(30), child)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            output.status.signal(),
            Some(Signal::SIGKILL as i32),
            "{output:?}"
        );
    }

    #[tokio::test]
    async fn interrupted_batches_resume_with_the_same_counts() {
        let f = Fixture::new(SCHEMA_105);
        let (folder, key) = f.folder("project");
        f.old
            .execute(
                "WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i + 1 FROM n WHERE i < 101)
             INSERT INTO notes (id, project_path, type, content, created_at, updated_at)
             SELECT i, ?1, 'project', 'Note ' || i, i, i FROM n",
                [&key],
            )
            .unwrap();
        knowledge(&f, &key);
        f.sql("INSERT INTO primers (project_path, question, answer, created_at, updated_at)
               VALUES ('pj-a', 'Held question', 'Live answer', 1, 1), ('pj-b', 'Held question', 'Live answer', 1, 1)");
        interrupt(&f, "notes", 101).await;
        assert_eq!(
            f.value::<i64>("SELECT count(*) FROM notes WHERE project_path = 'pj-a'"),
            100
        );
        assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins WHERE namespace = 'pj-a' AND source_table = 'notes'"), 100);
        let resumed = f.import("resume", "pj-a", &[&folder]).await;
        let expected = f.import("uninterrupted", "pj-b", &[&folder]).await;
        assert_eq!(resumed.notes, 102);
        assert_eq!(
            serde_json::to_value(resumed).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        let repeat = f.import("new-id", "pj-a", &[&folder]).await;
        assert_eq!((repeat.notes, repeat.already_present.notes), (0, 102));
    }

    #[tokio::test]
    async fn copy_and_skip_decisions_survive_death_before_the_first_row() {
        let f = Fixture::new(SCHEMA_105);
        let (folder, key) = f.folder("project");
        f.old
            .execute(
                "INSERT INTO embedding_identity_active VALUES (?1, 'memory', 'old', 1)",
                [&key],
            )
            .unwrap();
        f.sql("INSERT INTO embedding_identity_active VALUES ('pj-a', 'commit', 'local', 2)");
        key_file(&f.old, &key, "old.md", "from the old store");

        interrupt(&f, "project_key_files", 1).await;
        assert_eq!(f.value::<i64>("SELECT count(*) FROM project_key_files"), 0);
        assert_eq!(f.value::<i64>("SELECT count(*) FROM mc_import_origins"), 0);
        assert_eq!(
            f.value::<String>(
                "SELECT decision FROM mc_import_decisions WHERE table_name = 'project_key_files'"
            ),
            "copy"
        );
        assert_eq!(f.value::<String>("SELECT decision FROM mc_import_decisions WHERE table_name = 'embedding_identity_active'"), "skip");

        // Reverse the conditions that originally produced the two decisions.
        f.sql("DELETE FROM embedding_identity_active WHERE project_path = 'pj-a'");
        f.module
            .with_connection(|conn| key_file(conn, "pj-a", "live.md", "local"));
        f.import("resume", "pj-a", &[&folder]).await;
        assert_eq!(
            f.value::<i64>("SELECT count(*) FROM embedding_identity_active"),
            0
        );
        assert_eq!(f.value::<i64>("SELECT count(*) FROM project_key_files"), 2);
        assert_eq!(
            f.value::<String>(
                "SELECT import_id FROM mc_import_origins WHERE source_table = 'project_key_files'"
            ),
            "resume"
        );

        f.import("new-id", "pj-a", &[&folder]).await;
        assert_eq!(
            f.value::<String>(
                "SELECT model_id FROM embedding_identity_active WHERE project_path = 'pj-a'"
            ),
            "old"
        );
        assert_eq!(f.value::<String>("SELECT decision FROM mc_import_decisions WHERE import_id = 'new-id' AND table_name = 'project_key_files'"), "skip");
    }
}

#[tokio::test]
async fn old_projects_copy_tables_and_bookkeeping_with_empty_folders() {
    let f = Fixture::new(SCHEMA_105);
    let (_folder, key) = f.folder("project-by-id");
    knowledge(&f, &key);
    key_file(&f.old, &key, "guide.md", "Guide body");
    f.old
        .execute(
            "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
             VALUES (?1, 'decision-1', 'review', '{}', 9)",
            params![key],
        )
        .unwrap();

    let params = ProjectParams {
        import_id: "by-id".into(),
        project_id: "pj-by-id".into(),
        folders: Vec::new(),
        old_projects: vec![key.clone()],
    };
    let first = project(
        params.clone(),
        &f.dir.path().join("context.db"),
        f.module.clone(),
    )
    .await
    .unwrap();
    assert_eq!((first.notes, first.primers, first.commits), (1, 2, 2));
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM notes WHERE project_path = 'pj-by-id'"),
        1
    );
    assert_eq!(
        f.value::<String>(
            "SELECT content FROM project_key_files WHERE project_path = 'pj-by-id' AND path = 'guide.md'"
        ),
        "Guide body"
    );
    assert_eq!(
        f.value::<i64>(
            "SELECT count(*) FROM memory_journal WHERE project_path = 'pj-by-id' AND decision_key = 'decision-1@pj-by-id'"
        ),
        1
    );

    // A repeat under a new import id sees the rows as already present, and an
    // id plus its own folder never copies twice in one request.
    let mut repeat = params;
    repeat.import_id = "by-id-again".into();
    repeat.folders = vec![_folder.to_str().unwrap().to_owned()];
    let second = project(repeat, &f.dir.path().join("context.db"), f.module.clone())
        .await
        .unwrap();
    assert_eq!((second.notes, second.primers, second.commits), (0, 0, 0));
    assert_eq!(
        (
            second.already_present.notes,
            second.already_present.primers,
            second.already_present.commits
        ),
        (1, 2, 2)
    );
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM notes WHERE project_path = 'pj-by-id'"),
        1
    );
}
