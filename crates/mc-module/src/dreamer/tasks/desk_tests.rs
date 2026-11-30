//! The nightly tasks of a pack other than the coding one. The desk test pack
//! (`@test/memory-desk`) declares curate, verify and classify over its own
//! fact categories; each task, run through its own planning and apply with
//! that pack, reads the desk rows under their own ids, writes under them,
//! and leaves rows under an older coding name or an unknown tag as the
//! review of the nightly pools found:
//! - curate and verify read only the categories the declaration names, so
//!   they leave such rows alone;
//! - classify scores every live row of the project, whatever its tag.

use rusqlite::params;
use serde_json::Value;

use super::*;
use crate::context_db::ContextDb;
use crate::dreamer::task::{Owner, TaskContext};
use crate::memory_profile::{desk_tests, Profile};

const PROJECT: &str = "pj-desk-nightly";

/// The desk rows and the two rows no desk task declares: an older coding
/// name, filed under the id the store upgrade froze for it, and a tag no
/// pack knows.
const ROWS: &[(i64, &str, &str, &str)] = &[
    (
        1,
        "test.desk:people",
        "PEOPLE",
        "Dana Reyes keeps the blue ledger in the hall cupboard.",
    ),
    (
        2,
        "test.desk:people",
        "PEOPLE",
        "The blue ledger Dana Reyes keeps is in the hall cupboard.",
    ),
    (
        3,
        "test.desk:people",
        "PEOPLE",
        "Sam Ortiz is the brother of the user and lives in Leeds.",
    ),
    (
        4,
        "test.desk:commitments",
        "COMMITMENTS",
        "The council forms go to Dana by Friday.",
    ),
    (
        5,
        "test.desk:commitments",
        "COMMITMENTS",
        "The car goes to the garage on the first Monday.",
    ),
    (
        6,
        "test.desk:places",
        "PLACES",
        "The allotment gate opens with the green key.",
    ),
    (
        7,
        "test.desk:places",
        "PLACES",
        "The library on Mill Road closes at six.",
    ),
    (
        8,
        "test.desk:places",
        "PLACES",
        "The garage is behind the station.",
    ),
    (
        9,
        "swe:project-rules",
        "WORKFLOW_RULES",
        "Run the gate before every delivery.",
    ),
    (
        10,
        "mc:unmapped",
        "TEST_COVERAGE",
        "Every parser change needs a test.",
    ),
];
const DESK_IDS: [i64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

fn insert(db: &ContextDb) {
    db.with_connection(|conn| {
        for (id, category, tag, content) in ROWS {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                      status, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, 'active', 0, 0, 0, 0)",
                params![
                    id,
                    PROJECT,
                    category,
                    tag,
                    content,
                    crate::memory_writes::normalized_hash(content)
                ],
            )?;
        }
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}

/// The desk pack's declaration of the task of `kind`.
fn declaration(profile: &Profile, kind: &str) -> Value {
    profile.body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["kind"] == kind)
        .unwrap_or_else(|| panic!("the desk pack declares {kind}"))
        .clone()
}

fn with_context<T>(
    db: &ContextDb,
    root: &str,
    kind: &str,
    body: impl FnOnce(&TaskContext<'_>) -> T,
) -> T {
    let profile = desk_tests::desk();
    let declaration = declaration(&profile, kind);
    let owner = Owner::Project {
        id: PROJECT.into(),
        root: root.into(),
    };
    body(&TaskContext {
        db: db.into(),
        owner: &owner,
        profile: &profile,
        declaration: &declaration,
        workspace: None,
        guidance: None,
        branches: &[],
    })
}

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    insert(&db);
    (dir, db)
}

#[test]
fn the_desk_pack_declares_the_three_tasks_over_its_own_fact_categories() {
    let profile = desk_tests::desk();
    let facts: Vec<String> = crate::memory_categories::Categories::of_profile(&profile)
        .facts()
        .map(|category| category.id.clone())
        .collect();
    for kind in ["curate", "verify", "classify-memories"] {
        let declared = declaration(&profile, kind);
        let mut declared: Vec<&str> = declared["categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect();
        declared.sort_unstable();
        let mut expected: Vec<&str> = facts.iter().map(String::as_str).collect();
        expected.sort_unstable();
        assert_eq!(declared, expected, "{kind}");
    }
}

#[test]
fn curate_reads_each_desk_category_and_writes_under_its_id() {
    let (dir, db) = store();
    let root = dir.path().to_str().unwrap().to_owned();
    let batches = with_context(&db, &root, "curate", |context| {
        curate::Curate.plan_batches(context, None, None).unwrap()
    });
    let mut read: Vec<(String, i64)> = batches
        .iter()
        .flat_map(|batch| {
            batch
                .read
                .iter()
                .map(|(id, _)| (batch.category.id.clone(), *id))
        })
        .collect();
    read.sort_by_key(|(_, id)| *id);
    let expected: Vec<(String, i64)> = ROWS
        .iter()
        .filter(|(id, ..)| DESK_IDS.contains(id))
        .map(|(id, category, ..)| ((*category).to_owned(), *id))
        .collect();
    assert_eq!(read, expected);

    // A merge of two people writes its survivor under the people id.
    let people = batches
        .iter()
        .find(|batch| batch.category.id == "test.desk:people")
        .unwrap();
    let reply = crate::dreamer::run::TaskReply {
        text: "<curate>\n<merge ids=\"1,2\">In the hall cupboard, Dana Reyes keeps the blue ledger.</merge>\n</curate>".into(),
        model: cortexkit_role_compaction::setup::ModelRef::new("p", "m"),
        runner: "r".into(),
        child: "mc-dream:7.0:0.0".into(),
        usage: None,
        steps: None,
        has_tool_result: false,
    };
    let applied = db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let applied = crate::dreamer::task::Batch::apply(people, &tx, &reply, 7).unwrap();
        tx.commit().unwrap();
        applied
    });
    assert_eq!(applied.applied, 1, "{applied:?}");
    let survivor: (String, String, Option<String>) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT category, origin_category, (SELECT GROUP_CONCAT(id) FROM memories
                         WHERE superseded_by_memory_id IS NOT NULL)
                   FROM memories WHERE id = (SELECT MAX(id) FROM memories)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!(
        survivor,
        (
            "test.desk:people".to_owned(),
            "PEOPLE".to_owned(),
            Some("1,2".to_owned())
        )
    );
}

#[test]
fn verify_checks_only_the_desk_rows_its_declaration_names() {
    let mut fixture = verify::tests::Fixture::new(&[("ledger.md", "The blue ledger.\n")]);
    fixture.profile = desk_tests::desk();
    insert(&fixture.db);
    // Every row is mapped to a file, so each is a candidate if its category
    // is one the declaration names.
    fixture.db.with_connection(|conn| {
        for (id, ..) in ROWS {
            conn.execute(
                "INSERT INTO memory_verifications(memory_id, file_path, verified_at, mapped_at)
                 VALUES (?1, 'ledger.md', 0, 1)",
                [id],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE memories SET owner_id = ?1",
            [verify::tests::PROJECT],
        )
        .unwrap();
    });
    let declaration = declaration(&fixture.profile, "verify");
    let mut read: Vec<i64> = fixture
        .batches_under(false, &declaration)
        .iter()
        .flat_map(|batch| batch.read().iter().map(|read| read.id).collect::<Vec<_>>())
        .collect();
    read.sort();
    assert_eq!(read, DESK_IDS);
}

#[test]
fn classify_scores_every_live_row_of_the_project_whatever_its_tag() {
    use crate::dreamer::run::TaskInput;
    let (dir, db) = store();
    let root = dir.path().to_str().unwrap().to_owned();
    let batches = with_context(&db, &root, "classify-memories", |context| {
        classify::Classify.plan_batches(context).unwrap()
    });
    assert_eq!(batches.len(), 1);
    let window = crate::summary::fit::Window {
        counter: crate::count::Counter::for_model(None),
        context_window: 1_000_000,
    };
    let message = batches[0].prompt(window, 1_000).unwrap();
    // Every row is in the pool, each under the tag it was stored under.
    for (_, _, tag, content) in ROWS {
        assert!(message.contains(content), "{content}");
        assert!(message.contains(tag), "{tag}");
    }
}
