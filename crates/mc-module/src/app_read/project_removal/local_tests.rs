use super::*;
use crate::app_read::project_removal::{receipt::Owner, review};
use crate::replica::sharing::State;

const PROJECT: &str = "pj-removal";
const COMPUTER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOW: i64 = 10;

#[tokio::test]
async fn converted_receipt_removes_the_reviewed_body_on_both_computers() {
    use crate::replica::{
        hub::InMemoryHub,
        test_support::{box_of, memory, Computer},
    };
    use mc_db::shared_changes::test_support::{shared_versions, TransitionHub};
    use mc_db::shared_store::change_over::{begin, convert_with_policy, finish, OldStream};
    use mc_db::shared_store::{SqliteStore, TableProjection};
    use mc_share::store::{Credit, Store as _, Update};

    let legacy = InMemoryHub::new();
    let a = Computer::new(&legacy, 1);
    let b = Computer::new(&legacy, 2);
    let c = Computer::new(&legacy, 3);
    let boxes = [box_of(1), box_of(2)];
    memory(&a, PROJECT, "This project memory was reviewed.");
    a.sync().await;
    b.sync().await;
    c.sync().await;
    let tail = legacy.messages().last().unwrap().seq;
    let mut hub = TransitionHub::new(1);
    for (computer, id) in [
        (&a, boxes[0].clone()),
        (&b, boxes[1].clone()),
        (&c, box_of(3)),
    ] {
        begin(
            &computer.db,
            OldStream {
                last_seq: tail,
                gap: false,
            },
        )
        .unwrap();
        while !convert_with_policy(&computer.db, 10, Some(&|_, _| Ok(true)))
            .unwrap()
            .finished
        {}
        assert!(finish(&computer.db).unwrap().is_some());
        hub.join(computer.db.clone(), id);
    }
    hub.rest();
    assert_eq!(b.live(), ["This project memory was reviewed."]);
    let reviewed = review(&a.db, None, PROJECT, &boxes[0], State::On, NOW).unwrap();
    let group = reviewed["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["group"] == "memories_shared")
        .unwrap();
    assert_eq!(group["shared_view"]["count"], 1);
    a.db.with_connection(|conn| conn.execute_batch("VACUUM").unwrap());
    let compressed = a.db.with_connection(|conn| {
        conn.query_row("SELECT substr(shared_body, 9) FROM shared_rows", [], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .unwrap()
    });
    let roster = boxes.to_vec();
    let receipt = Receipt {
        removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        project_id: PROJECT.into(),
        removed_at_ms: NOW + 1,
        owners: vec![Owner {
            computer: boxes[0].clone(),
            module: crate::MODULE_ID.into(),
            scope: Scope::AllComputers,
            review_digest: reviewed["review_digest"].as_str().unwrap().into(),
            selected: vec!["memories_shared".into()],
            shared_with: Some(roster),
        }],
    };
    assert!(
        apply_with_sharing(&a.db, &receipt, &boxes[0], NOW + 1, || true)
            .unwrap()
            .is_empty()
    );
    assert!(a.live().is_empty());
    a.db.with_connection(|conn| {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap()
    });
    let bytes = std::fs::read(&a.db.path).unwrap();
    let secret = b"This project memory was reviewed.";
    assert!(!bytes.windows(secret.len()).any(|bytes| bytes == secret));
    assert!(!bytes
        .windows(compressed.len())
        .any(|bytes| bytes == compressed));
    assert_eq!(b.live(), ["This project memory was reviewed."]);
    let status_for = |db: &ContextDb, computer: &str, receipt: &Receipt| {
        let owner = &receipt.owners[0];
        crate::app_read::project_removal::status(
            db,
            &receipt.removal_id,
            computer,
            Some(vec![crate::app_read::project_removal::ReceiptEntry {
                component: owner.module.clone(),
                computer: owner.computer.clone(),
                review_digest: owner.review_digest.clone(),
                groups: vec![crate::app_read::project_removal::Selection {
                    group: "memories_shared".into(),
                    scope: Scope::AllComputers,
                }],
                shared_with: owner.shared_with.clone().unwrap(),
            }]),
            NOW + 4,
        )
        .unwrap()
    };
    assert_eq!(
        status_for(&a.db, &boxes[0], &receipt)["groups"][0]["status"],
        "pending"
    );
    hub.rest();
    assert!(b.live().is_empty());
    assert_eq!(c.live(), ["This project memory was reviewed."]);
    let mut peer =
        SqliteStore::new(b.db.clone()).with_winner_hook(TableProjection::new(boxes[1].clone()));
    let tombstones = shared_versions(&a.db);
    for _ in 0..2 {
        peer.apply(Update::Merge {
            source: Some(Credit::File("replayed-file".into())),
            versions: tombstones.clone(),
            carried: Vec::new(),
        })
        .unwrap();
    }
    let received = status_for(&b.db, &boxes[1], &receipt);
    assert_eq!(received["groups"][0]["status"], "received");
    assert_eq!(received["groups"][0]["deleted"], 1);
    assert_eq!(
        status_for(&a.db, &boxes[0], &receipt)["groups"][0]["tombstones_sent"],
        1
    );
    a.db.with_connection(|conn| {
        conn.execute(
            "UPDATE shared_rows SET credit_number=NULL, credit_file=NULL",
            [],
        )
        .unwrap()
    });
    assert_eq!(
        status_for(&a.db, &boxes[0], &receipt)["groups"][0]["status"],
        "pending"
    );
    assert!(status_for(&c.db, &box_of(3), &receipt)["groups"]
        .as_array()
        .unwrap()
        .is_empty());
    c.db.with_connection(|conn| {
        let changed = "A newer edit from the computer that kept its copy.";
        conn.execute(
            "UPDATE memories SET content = ?1, normalized_hash = ?2, revision = revision + 65536",
            rusqlite::params![changed, crate::memory_writes::normalized_hash(changed)],
        )
        .unwrap();
    });
    hub.rest();
    assert_eq!(
        a.live(),
        ["A newer edit from the computer that kept its copy."]
    );
    assert_eq!(
        status_for(&a.db, &boxes[0], &receipt)["groups"][0]["tombstones_sent"],
        1
    );
    let mut second = receipt.clone();
    second.removal_id = "c".repeat(32);
    second.removed_at_ms = NOW + 4;
    second.owners[0].review_digest = review(&a.db, None, PROJECT, &boxes[0], State::On, NOW + 3)
        .unwrap()["review_digest"]
        .as_str()
        .unwrap()
        .into();
    assert!(
        apply_with_sharing(&a.db, &second, &boxes[0], NOW + 4, || true)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        status_for(&a.db, &boxes[0], &receipt)["groups"][0]["tombstones_sent"],
        1
    );
    assert_eq!(
        status_for(&a.db, &boxes[0], &second)["groups"][0]["status"],
        "pending"
    );
    assert_eq!(legacy.messages().last().unwrap().seq, tail);
}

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
fn approved_project_removal_queues_all_its_side_chats_even_for_one_group() {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;

    let f = Fixture::new();
    f.execute("INSERT INTO primers(id, project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES (1, 'pj-removal', 'What?', 'Remove this', 1, 1, 1);");
    for (chat, project) in [("ours", PROJECT), ("other", "pj-other")] {
        let parent = SessionRef::new("runner", "harness", chat);
        let purpose = Purpose::summary(&parent, None, Some(project));
        let child = SessionRef::new("runner", "harness", format!("{chat}:mc-summary:turn"));
        assert!(Attribution {
            db: &f.db,
            purpose: &purpose,
            deletion_fence: None
        }
        .record(&child));
        let purpose = Purpose::dream("task", Some(project));
        let child = SessionRef::new("runner", "harness", format!("mc-dream:{chat}:0.0"));
        assert!(Attribution {
            db: &f.db,
            purpose: &purpose,
            deletion_fence: None
        }
        .record(&child));
    }
    let receipt = f.receipt(&["answers_local"]);
    let mut failures = Vec::new();
    let groups = authorize(&f.db, &receipt, COMPUTER, NOW + 1, false, &mut failures).unwrap();
    assert!(failures.is_empty());
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    let action = Action {
        removal: (&receipt).into(),
        group: &group.id,
        scope: group.scope,
        computer: COMPUTER,
        shared_delete: &group.shared_delete,
    };
    // The batch that completes the group also queues releases. A crash
    // before then should not leave the deleted answer's side chat behind.
    assert!(batch(&f.db, &action).unwrap());
    assert!(f.answers().is_empty());
    assert_eq!(f.progress(), ("deleting".into(), 1, 0));
    let mut names: Vec<_> = f
        .db
        .with_connection(|conn| mc_db::side_chats::due(conn, crate::memory_writes::now_ms(), 10))
        .unwrap()
        .into_iter()
        .map(|release| release.chat.session)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["mc-dream:ours:0.0", "ours:mc-summary:turn"]);
    assert!(!batch(&f.db, &action).unwrap());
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
        authorize(&f.db, &copied, COMPUTER, NOW + 1, false, &mut Vec::new())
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
    crate::context_db::rewind_126_for_tests(&path);
    crate::context_db::rollback_context_125(&path).unwrap();
    crate::context_db::rollback_context_124(&path).unwrap();
    crate::context_db::rollback_context_123(&path).unwrap();
    crate::context_db::rollback_context_122(&path).unwrap();
    crate::context_db::rollback_context_121(&path).unwrap();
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

#[test]
fn local_project_removal_deletes_a_memory_whose_check_time_moved() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                    created_at, updated_at, first_seen_at, last_seen_at)
        VALUES (1, 'project', 'pj-removal', 'architecture', 'architecture', 'Reviewed', 'reviewed', 1, 1, 1, 1);",
    );
    let receipt = f.receipt(&["memories_local"]);
    f.execute(
        "UPDATE memories SET verified_at = 1234, classified_at = 1235, mural_cue = 'cue',
        mural_cue_hash = 'hash', mural_cue_at = 1236, mural_cue_rejection_count = 1 WHERE id = 1;",
    );
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    f.db.with_connection(|conn| {
        let progress: (i64, i64) = conn.query_row(
            "SELECT deleted, kept_changed FROM project_removal_groups WHERE group_id = 'memories_local'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(progress, (1, 0));
    });
}

#[test]
fn local_project_removal_retries_failed_group_without_stopping_other_groups() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
        VALUES ('pj-removal','What?','Delete this',1,1,1);
        INSERT INTO notes(type,status,content,project_path,created_at,updated_at)
        VALUES ('project','active','Reviewed note','pj-removal',1,1);",
    );
    let receipt = f.receipt(&["notes", "answers_local"]);
    f.execute("CREATE TRIGGER stop_delete BEFORE DELETE ON notes BEGIN SELECT RAISE(ABORT, 'temporarily unavailable'); END;");
    assert!(apply(&f.db, &receipt, COMPUTER, NOW + 1).is_err());
    assert_eq!(f.progress(), ("done".into(), 1, 0));
    assert!(f.answers().is_empty());
    f.execute("DROP TRIGGER stop_delete;");
    apply(&f.db, &receipt, COMPUTER, NOW + 2).unwrap();
    assert_eq!(f.progress(), ("done".into(), 1, 0));
    assert_eq!(
        f.db.with_connection(|conn| {
            conn.query_row(
        "SELECT deleted FROM project_removal_groups WHERE group_id = 'notes' AND state = 'done'",
        [], |row| row.get::<_, i64>(0),
    )
        })
        .unwrap(),
        1
    );
}

/// A shared group can wait until its review expires. It is then the group
/// that ends the removal, and the imported rows are forgotten with it.
#[test]
fn local_project_removal_forgets_imports_when_its_last_group_expires() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
         VALUES ('pj-removal','What?','Reviewed answer',1,1,1);
         INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES ('pj-removal','memories','1','1','import');",
    );
    let mut receipt = f.receipt(&["answers_local"]);
    let mut shared = receipt.owners[0].clone();
    shared.scope = Scope::AllComputers;
    shared.selected = vec!["memories_shared".into()];
    shared.shared_with = Some(vec![COMPUTER.into()]);
    receipt.owners.insert(0, shared);
    f.execute(
        "INSERT INTO project_removal_groups(removal_id,computer,group_id,scope,state) VALUES
            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','memories_shared','all_computers','pending'),
            ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','answers_local','this_computer','done');",
    );
    let origins = || -> i64 {
        f.db.with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM mc_import_origins", [], |row| {
                row.get(0)
            })
        })
        .unwrap()
    };
    let expired = NOW + 31 * 24 * 60 * 60 * 1000;
    apply(&f.db, &receipt, COMPUTER, expired).unwrap();
    assert_eq!(origins(), 0);
}

impl Fixture {
    /// Import entries of the project: the old rows 1 and 2 became 7 and 8.
    fn imported(&self, table: &str) {
        self.execute(&format!(
            "INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES
                ('pj-removal', '{table}', '1', '7', 'import'),
                ('pj-removal', '{table}', '2', '8', 'import');"
        ));
    }

    /// End a removal of the project's answers, which ends after `groups` did,
    /// and name the import entries that are left.
    fn entries_left_after(&self, groups: &[&str]) -> Vec<String> {
        self.execute(
            "INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
             VALUES ('pj-removal','What?','Reviewed answer',1,1,1);",
        );
        let receipt = self.receipt(&["answers_local"]);
        for group in groups {
            self.execute(&format!(
                "INSERT INTO project_removal_groups(removal_id,computer,group_id,scope,state)
                 VALUES ('{}','{COMPUTER}','{group}','this_computer','done');",
                receipt.removal_id
            ));
        }
        apply(&self.db, &receipt, COMPUTER, NOW + 1).unwrap();
        assert!(self.answers().is_empty(), "the removal ended");
        self.db.with_connection(|conn| {
            conn.prepare(
                "SELECT source_table || ' ' || source_key FROM mc_import_origins
                  ORDER BY source_table, source_key",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        })
    }
}

fn kept_memory(level: &str, owner: &str, source_project: &str) -> String {
    format!(
        "INSERT INTO memories(id, level, owner_id, source_project_id, category, origin_category,
                              content, normalized_hash, created_at, updated_at, first_seen_at,
                              last_seen_at)
         VALUES (7, '{level}', '{owner}', '{source_project}', 'architecture', 'architecture',
                 'Kept', 'kept', 1, 1, 1, 1);"
    )
}

/// The person can keep the memories or the notes of a removed project. While
/// an imported one is there, the import must not offer the same row again.
#[test]
fn local_project_removal_remembers_imports_while_an_imported_row_is_kept() {
    let note = |project: &str| {
        format!(
            "INSERT INTO notes(id,type,status,content,project_path,created_at,updated_at)
             VALUES (7, 'project', 'active', 'Kept', '{project}', 1, 1);"
        )
    };
    // The rows the removal finds left, and whether their entry stays.
    for (table, row, stays) in [
        ("memories", kept_memory("project", PROJECT, PROJECT), true),
        // The dreamer moved it to the workspace.
        ("memories", kept_memory("workspace", "ws", PROJECT), true),
        ("notes", note(PROJECT), true),
        // Another project's row can have the same number.
        (
            "memories",
            kept_memory("project", "pj-other", "pj-other"),
            false,
        ),
        ("notes", note("pj-other"), false),
    ] {
        let f = Fixture::new();
        f.execute(&row);
        f.imported(table);
        let left = f.entries_left_after(&["memories_local", "notes"]);
        // The other old row's copy is gone, so it can be imported again.
        let expected = if stays {
            vec![format!("{table} 1")]
        } else {
            Vec::new()
        };
        assert_eq!(left, expected, "{row}");
    }
}

/// An import copies a memory's history and vectors under their own entries.
/// Copied again under a memory that was kept, they would break a unique key.
#[test]
fn local_project_removal_keeps_the_entries_of_what_belongs_to_a_kept_memory() {
    let f = Fixture::new();
    f.execute(&kept_memory("project", PROJECT, PROJECT));
    f.imported("memories");
    f.execute(
        "INSERT INTO memory_history(id, memory_id, revision, previous_text, applied_at, reason,
                                    evidence_json, source_ids_json, decision_key)
         VALUES (70, 7, 1, 'Before', 1, 'fixture', '[]', '[]', 'fixture');
         INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES
            ('pj-removal', 'memory_history', '10', '70', 'import'),
            ('pj-removal', 'memory_history', '20', '80', 'import'),
            ('pj-removal', 'memory_embeddings', '[1,\"m\"]', '[7,\"m\"]', 'import'),
            ('pj-removal', 'memory_embeddings', '[2,\"m\"]', '[8,\"m\"]', 'import'),
            ('pj-removal', 'primers', '1', '1', 'import');",
    );
    assert_eq!(
        f.entries_left_after(&["memories_local"]),
        [
            "memories 1",
            "memory_embeddings [1,\"m\"]",
            "memory_history 10"
        ]
    );
}

/// A memory or note the person deleted by hand is not there either, but no
/// removal took it.
#[test]
fn local_project_removal_forgets_only_imports_of_the_kinds_it_removed() {
    let cases: [(&[&str], &[&str]); 3] = [
        (&[], &["memories 1", "memories 2", "notes 1", "notes 2"]),
        (&["notes"], &["memories 1", "memories 2"]),
        (&["memories_local"], &["notes 1", "notes 2"]),
    ];
    for (groups, left) in cases {
        let f = Fixture::new();
        f.imported("memories");
        f.imported("notes");
        assert_eq!(f.entries_left_after(groups), left, "{groups:?}");
    }
}

/// A memory moved to the workspace names the id its project had before a
/// fleet join.
#[test]
fn local_project_removal_after_a_fleet_join_finds_the_imports_of_the_old_project_id() {
    let f = Fixture::new();
    f.execute(&kept_memory("workspace", "ws", "pj-before-join"));
    f.imported("memories");
    f.execute("UPDATE mc_import_origins SET namespace = 'pj-before-join';");
    crate::legacy_projects::joins::apply_project_join_for_test(&f.db, "pj-before-join", PROJECT);
    assert_eq!(f.entries_left_after(&["memories_local"]), ["memories 1"]);
}

#[test]
fn local_project_removal_ignores_checks_and_schedule_progress_and_keeps_leases() {
    let f = Fixture::new();
    f.execute("INSERT INTO notes(id,type,status,content,surface_condition,project_path,created_at,updated_at) VALUES
        (1,'smart','active','Reviewed check','file changed','pj-removal',1,1),
        (2,'smart','active','Reviewed condition','file changed','pj-removal',1,1);
        INSERT INTO dream_schedules (level,owner_id,task,schedule) VALUES
        ('project','pj-removal','swe:verify','0 0 * * *'),
        ('project','pj-removal','swe:curate','0 0 * * *');
        INSERT INTO dream_locks VALUES ('project','pj-removal','holder','swe:verify',1,2);
        INSERT INTO git_sweep_coordinator (project_path,lease_holder,lease_expires_at) VALUES ('pj-removal','holder',2);");
    let receipt = f.receipt(&["notes", "records"]);
    f.execute(
        "UPDATE notes SET last_checked_at = 2, check_next_due_at = 3,
        check_last_liveness_at = 2, check_status = 'compiled', check_failure_count = 1,
        updated_at = 2 WHERE id = 1;
        UPDATE notes SET surface_condition = 'file removed', updated_at = 2 WHERE id = 2;
        UPDATE dream_schedules SET next_due_at = 3, last_run_at = 2, last_status = 'failed',
        last_error = 'problem', failures = 1, watermark_json = '{}' WHERE task = 'swe:verify';
        UPDATE dream_schedules SET schedule = '5 0 * * *' WHERE task = 'swe:curate';",
    );
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    f.db.with_connection(|conn| {
        let rows: (String, String, i64, i64) = conn.query_row(
            "SELECT (SELECT group_concat(id) FROM notes), (SELECT group_concat(task) FROM dream_schedules),
                    (SELECT count(*) FROM dream_locks), (SELECT count(*) FROM git_sweep_coordinator)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(rows, ("2".into(), "swe:curate".into(), 1, 1));
    });
}

#[test]
fn local_project_removal_ignores_memory_retry_metadata_but_keeps_changed_evidence() {
    let f = Fixture::new();
    f.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                                    first_seen_at,created_at,updated_at,last_seen_at,metadata_json)
               VALUES (1,'project','pj-removal','swe:architecture','ARCHITECTURE','Retry only','h1',1,1,1,1,
                           '{\"dreamerVerifiedCommit\":\"same\"}'),
                      (2,'project','pj-removal','swe:architecture','ARCHITECTURE','Changed proof','h2',1,1,1,1,
                           '{\"dreamerVerifiedCommit\":\"old\"}');");
    let receipt = f.receipt(&["memories_local"]);
    f.execute("UPDATE memories SET metadata_json = json_set(metadata_json,
                '$.dreamerMappingAttempt', json('{\"revision\":1,\"at\":2}'),
                '$.dreamerCheckedAt', 2, '$.dreamerCheckedRevision', 1, '$.dreamerNotCode', 1);
               UPDATE memories SET metadata_json = json_set(metadata_json, '$.dreamerVerifiedCommit', 'new') WHERE id = 2;");
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    assert_eq!(
        f.db.with_connection(|conn| conn.query_row(
            "SELECT group_concat(id) FROM memories",
            [],
            |row| row.get::<_, String>(0)
        ))
        .unwrap(),
        "2"
    );
}

#[test]
fn converted_person_project_removal_erases_answers_and_observations_and_resets_the_log() {
    use mc_db::shared_store::change_over::{begin, convert_with_policy, finish, OldStream};

    let f = Fixture::new();
    f.execute("INSERT INTO primers(id, global_id, project_path, question, answer, created_at, updated_at, last_observed_at)
        VALUES (1, 'kept-answer', 'pj-removal', 'What?', 'Erase the reviewed answer.', 1, 1, 1);
        INSERT INTO memory_observations(id, global_id, project_id, session_id, content, created_at)
        VALUES (1, 'kept-observation', 'pj-removal', 'chat', 'Erase the reviewed observation.', 1);
        INSERT INTO replica_ids(kind, global_id, local_id, revision, seq)
        VALUES ('primer', 'kept-answer', 1, 2, 1), ('observation', 'kept-observation', 1, 2, 2);
        DELETE FROM replica_outbox;");
    begin(
        &f.db,
        OldStream {
            last_seq: 2,
            gap: false,
        },
    )
    .unwrap();
    while !convert_with_policy(&f.db, 200, Some(&|_, _| Ok(true)))
        .unwrap()
        .finished
    {}
    assert!(finish(&f.db).unwrap().is_some());
    f.execute(
        "UPDATE shared_rows SET credit_file = 'reviewed-file';
        VACUUM; PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint = 0;",
    );
    let bodies = f.db.with_connection(|conn| {
        conn.prepare("SELECT substr(shared_body,9) FROM shared_rows ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, Vec<u8>>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    });
    assert_eq!(bodies.len(), 2);
    let original = std::fs::read(&f.db.path).unwrap();
    for blob in &bodies {
        assert!(original.windows(blob.len()).any(|raw| raw == blob));
    }
    let reviewed = review(&f.db, None, PROJECT, COMPUTER, State::On, NOW).unwrap();
    let id = "owner:erase-project-versions";
    f.db.with_connection(|conn| {
        let groups: Vec<_> = reviewed_groups(
            conn,
            PROJECT,
            COMPUTER,
            reviewed["review_digest"].as_str().unwrap(),
            NOW + 1,
        )
        .unwrap()
        .unwrap()
        .into_iter()
        .filter(|group| matches!(group.group.as_str(), "answers_shared" | "memories_shared"))
        .collect();
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|group| group.items.len() == 1));
        let tx = conn.transaction().unwrap();
        stage_person(&tx, id, COMPUTER, &groups).unwrap();
        tx.commit().unwrap();
    });
    let log = f.db.path.with_extension("db-wal");
    assert!(std::fs::metadata(&log).unwrap().len() > 0);
    assert!(apply_person(
        &f.db,
        Removal {
            id,
            project: PROJECT
        },
        COMPUTER
    )
    .unwrap()
    .is_empty());
    f.db.with_connection(|conn| {
        for id in ["kept-answer", "kept-observation"] {
            let rank: Vec<u8> = conn
                .query_row(
                    "SELECT shared_rank FROM shared_rows WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                rank,
                mc_share::Rank::DELETED.to_sortable(),
                "{id} still has its old version"
            );
        }
    });
    assert_eq!(
        std::fs::metadata(log).unwrap().len(),
        0,
        "the erasure must attempt a WAL reset after committing"
    );
    let final_bytes = std::fs::read(&f.db.path).unwrap();
    for marker in bodies.iter().map(Vec::as_slice).chain([
        b"Erase the reviewed answer.".as_slice(),
        b"Erase the reviewed observation.".as_slice(),
    ]) {
        assert!(!final_bytes.windows(marker.len()).any(|raw| raw == marker));
    }
}

#[test]
fn local_project_removal_deletes_consumed_observations_not_the_promoted_memory() {
    use crate::memory_writes::person;

    let f = Fixture::new();
    f.execute("INSERT INTO memory_observations (id,content,session_id,project_id,created_at)
               VALUES (1,'Promoted','session','pj-removal',1), (2,'Dismissed','session','pj-removal',1);");
    let receipt = f.receipt(&["memories_local"]);
    let promoted = f.db.with_connection(|conn| {
        let promoted = person::promote(conn, 1, ("swe:architecture", "ARCHITECTURE")).unwrap();
        assert_eq!(person::dismiss_observations(conn, &[2]).unwrap(), 1);
        promoted
    });
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    f.db.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM memory_observations", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT content FROM memories WHERE id = ?1 AND level = 'global'",
                [promoted],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "Promoted"
        );
    });
}

#[test]
fn local_project_removal_ignores_record_leases_and_derived_commit_vectors() {
    let f = Fixture::new();
    f.execute(
        "INSERT INTO dream_task_runs (id,task,kind,level,owner_id,profile,started_at) VALUES
                      (1,'swe:verify','verify','project','pj-removal','work',1),
                      (2,'swe:verify','verify','project','pj-removal','work',2);
               INSERT INTO git_commits (sha,project_path,short_sha,message,committed_at,indexed_at)
                  VALUES ('id','pj-removal','id','Still the reviewed commit',1,1);
               INSERT INTO git_commit_embeddings (project_path,sha,model_id,embedding,created_at)
                  VALUES ('pj-removal','id','test',x'0102',1);",
    );
    let receipt = f.receipt(&["records"]);
    f.execute(
        "UPDATE dream_task_runs SET leases_json = '{\"generation\":2}';
               UPDATE dream_task_runs SET outcome = 'failed', error = 'new error' WHERE id = 2;
               UPDATE git_commit_embeddings SET embedding = x'0304', created_at = 2;",
    );
    apply(&f.db, &receipt, COMPUTER, NOW + 1).unwrap();
    let (runs, deleted, kept) =
        f.db.with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT group_concat(id) FROM dream_task_runs), deleted, kept_changed
           FROM project_removal_groups WHERE group_id = 'records'",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
        })
        .unwrap();
    assert_eq!((runs.as_str(), deleted, kept), ("2", 3, 1));
}
