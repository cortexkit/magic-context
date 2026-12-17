use super::*;
use crate::app_read::project_removal::{receipt::Owner, review};
use crate::replica::sharing::State;

const PROJECT: &str = "pj-removal";
const COMPUTER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOW: i64 = 10;

struct Fixture {
    db: ContextDb,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        Self { db, _dir: dir }
    }

    fn execute(&self, sql: &str) {
        self.db
            .with_connection(|conn| conn.execute_batch(sql))
            .unwrap();
    }

    fn answers(&self) -> Vec<String> {
        self.db.with_connection(|conn| {
            conn.prepare("SELECT answer FROM primers ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    fn receipt(&self, selected: &[&str]) -> Receipt {
        let kept = review(&self.db, None, PROJECT, COMPUTER, State::Disabled, NOW).unwrap();
        Receipt {
            removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            project_id: PROJECT.into(),
            removed_at_ms: NOW + 1,
            owners: vec![Owner {
                computer: COMPUTER.into(),
                module: crate::MODULE_ID.into(),
                scope: Scope::ThisComputer,
                review_digest: kept["review_digest"].as_str().unwrap().into(),
                selected: selected.iter().map(|one| (*one).into()).collect(),
                shared_with: None,
            }],
        }
    }

    fn progress(&self) -> (String, i64, i64) {
        self.db.with_connection(|conn| conn.query_row(
            "SELECT state, deleted, kept_changed FROM project_removal_groups WHERE group_id = 'answers_local'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )).unwrap()
    }
}

#[test]
fn local_project_removal_keeps_edited_shared_and_new_answers() {
    let f = Fixture::new();
    f.execute("INSERT INTO primers(id, project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES (1, 'pj-removal', 'Keep what?', 'Gone', 1, 1, 1),
               (2, 'pj-removal', 'Edit what?', 'Old', 1, 1, 1),
               (3, 'pj-removal', 'Share what?', 'Shared', 1, 1, 1),
               (4, 'pj-other', 'Other?', 'Other project', 1, 1, 1);");
    let receipt = f.receipt(&["answers_local"]);
    f.execute("UPDATE primers SET answer = 'Rewrite' WHERE id = 2;
        UPDATE primers SET global_id = 'store.p3' WHERE id = 3;
        INSERT INTO primers(id, project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES (5, 'pj-removal', 'Added what?', 'New', 1, 1, 1);");
    assert_eq!(f.progress_if_unapplied(), 0);
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    assert_eq!(f.answers(), ["Rewrite", "Shared", "Other project", "New"]);
    assert_eq!(f.progress(), ("done".into(), 1, 3));
    f.execute("INSERT INTO primers(id, project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES (1, 'pj-removal', 'Keep what?', 'Gone', 1, 1, 1);");
    apply(&f.db, &receipt, COMPUTER, NOW + 2).unwrap();
    assert_eq!(
        f.answers(),
        ["Gone", "Rewrite", "Shared", "Other project", "New"]
    );
    assert_eq!(f.progress(), ("done".into(), 1, 3));
    f.db.with_connection(|conn| {
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM replica_outbox WHERE change = 'delete'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    });
}

impl Fixture {
    fn progress_if_unapplied(&self) -> i64 {
        self.db
            .with_connection(|conn| {
                conn.query_row("SELECT count(*) FROM project_removal_groups", [], |row| {
                    row.get(0)
                })
            })
            .unwrap()
    }
}

#[test]
fn local_project_removal_rejects_an_entire_mismatched_selection() {
    let f = Fixture::new();
    f.execute("INSERT INTO primers(project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES ('pj-removal', 'What?', 'Keeps me', 1, 1, 1);");
    let receipt = f.receipt(&["answers_local", "notes"]);
    apply(&f.db, &receipt, "ffffffffffffffffffffffffffffffff", NOW + 1).unwrap();
    assert_eq!(f.progress_if_unapplied(), 0);
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    assert_eq!(f.answers(), ["Keeps me"]);
    assert_eq!(f.progress(), ("review_mismatch".into(), 0, 0));
}

#[test]
fn local_project_removal_copied_work_cannot_authorize_another_computer() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
        VALUES ('pj-removal','What?','Keep on restore',1,1,1);",
    );
    let mut copied = f.receipt(&["answers_local"]);
    assert_eq!(
        authorize(&f.db, &copied, COMPUTER, NOW + 1, false)
            .unwrap()
            .len(),
        1
    );
    f.execute("INSERT INTO project_removal_chats VALUES
        ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','chat','started');
        INSERT INTO project_removal_tombstones (removal_id,computer,global_id,row_kind,digest,subject,state)
        VALUES ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','store.p1','primer','digest','subject','pending');");
    let restored_on = "dddddddddddddddddddddddddddddddd";
    assert_eq!(discard_foreign(&f.db, restored_on).unwrap(), ["chat"]);
    f.db.with_connection(|conn| {
        for table in [
            "project_removal_groups",
            "project_removal_chats",
            "project_removal_tombstones",
        ] {
            assert_eq!(
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    });
    copied.owners[0].computer = restored_on.into();
    apply(&f.db, &copied, restored_on, NOW + 1).unwrap();
    assert_eq!(f.progress(), ("not_reviewed_here".into(), 0, 0));
    assert_eq!(f.answers(), ["Keep on restore"]);
}

#[test]
fn local_project_removal_rollback_and_reupgrade_cannot_act_twice() {
    let f = Fixture::new();
    let row = "INSERT INTO primers(id,project_path,question,answer,created_at,updated_at,last_observed_at)
               VALUES (7,'pj-removal','What?','Reviewed answer',1,1,1);";
    f.execute(row);
    let receipt = f.receipt(&["answers_local"]);
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    assert_eq!(f.progress(), ("done".into(), 1, 0));
    assert!(f.answers().is_empty());

    let Fixture { db, _dir } = f;
    let path = _dir.path().join("mc.db");
    drop(db);
    crate::context_db::rollback_context_120(&path).unwrap();
    let f = Fixture {
        db: ContextDb::open(&path).unwrap(),
        _dir,
    };
    // Recreate exactly the same id and contents. Only expiry, not a row
    // identity or content change, prevents the old receipt acting again.
    f.execute(row);
    apply(&f.db, &receipt, COMPUTER, NOW + 2).unwrap();
    assert_eq!(f.progress(), ("review_expired".into(), 0, 0));
    assert_eq!(f.answers(), ["Reviewed answer"]);
}

#[test]
fn local_project_removal_cleans_keeper_rows_only_for_deleted_memories() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                    created_at, updated_at, first_seen_at, last_seen_at)
        VALUES (1, 'project', 'pj-removal', 'architecture', 'architecture', 'Gone', 'gone', 1, 1, 1, 1),
               (2, 'project', 'pj-removal', 'architecture', 'architecture', 'Old', 'old', 1, 1, 1, 1);
        INSERT INTO keeper_memory_state(memory_id, project_id, next_look_date, interval_days)
        VALUES (1, 'pj-removal', '2026-12-20', 1), (2, 'pj-removal', '2026-12-20', 1);",
    );
    let receipt = f.receipt(&["memories_local"]);
    f.execute("UPDATE memories SET content = 'Rewrite' WHERE id = 2;");
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    f.db.with_connection(|conn| {
        let ids = conn
            .prepare("SELECT memory_id FROM keeper_memory_state ORDER BY memory_id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ids, [2]);
    });
}
