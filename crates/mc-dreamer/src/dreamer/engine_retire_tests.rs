//! The write gate discards a nightly run's whole result when a retire
//! started deleting a chat after the run started: what the run showed a
//! model may come from that chat. The second review's probe wrote an update
//! of an existing memory from an observation deleted since planning; at the
//! gate, every kind of write a run makes is discarded alike.

use super::*;
use crate::dreamer::task::{Batch, Task, TaskContext};

/// One write of a nightly run: an update of an existing memory, as the
/// user-memory review makes from the observations it showed a model.
fn update(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "UPDATE memories SET content = 'Text derived from the retired chat' WHERE id = 1",
        [],
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn content(db: &ContextDb) -> String {
    db.with_connection(|conn| {
        conn.query_row("SELECT content FROM memories WHERE id = 1", [], |row| {
            row.get(0)
        })
    })
    .unwrap()
}

#[test]
fn a_nightly_answer_can_no_longer_write_derived_rows_after_input_is_deleted() {
    use mc_db::side_chats::{self, Scope};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = OwnerKey::project("pj-delete");
    let fence = nightly_deletion_fence(&db, &owner).unwrap();
    let gate = Gate {
        owner: &owner,
        carrier: "pj-delete",
        locks: &[],
        run_id: 1,
        gens: &[],
        window: &|| Ok(()),
        deletion_fence: Some((&fence, false)),
    };
    db.with_connection(|conn| {
        conn.execute_batch("CREATE TABLE derived(content TEXT)")
            .unwrap();
        let tx = conn.transaction().unwrap();
        side_chats::deleted(
            &tx,
            &[Scope::MemoryOwner {
                level: "project",
                id: "pj-delete",
            }],
            10,
        )
        .unwrap();
        tx.commit().unwrap();
    });
    let engine = Engine::new("this", Vec::new());
    assert!(matches!(
        engine.commit(&db, &gate, |tx| {
            tx.execute("INSERT INTO derived VALUES ('quotes a removed memory')", [])
                .map_err(|error| error.to_string())
        }),
        Gated::Refused(SkipReason {
            kind: SkipKind::InputDeleted,
            ..
        })
    ));
    db.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM derived", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        )
    });
}

pub fn a_run_whose_chat_was_deleted_since_it_started_has_its_whole_result_discarded(
    begin: fn(&rusqlite::Connection),
    finish: fn(&rusqlite::Connection),
) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES (1, 'project', 'pj-retire', 'swe:naming', 'NAMING', 'Prefers concise answers',
                     'h', 1, 1, 1, 1, 'dreamer')",
            [],
        )
    })
    .unwrap();
    let engine = Engine::new("this", Vec::new());
    let owner = OwnerKey::project("pj-retire");
    let window = || Ok(());
    let gate = |run_id| Gate {
        owner: &owner,
        carrier: "pj-retire",
        locks: &[],
        run_id,
        gens: &[],
        window: &window,
        deletion_fence: None,
    };
    // Run 1 starts, then a retire starts deleting a chat, then run 1 writes.
    db.with_connection(|conn| mc_db::closed_chats::mark_run(conn, 1))
        .unwrap();
    db.with_connection(|conn| begin(conn));
    match engine.commit(&db, &gate(1), update) {
        Gated::Refused(reason) => {
            assert_eq!(reason.kind, SkipKind::ChatDeleted);
            assert!(
                reason.technical.contains("being deleted by a retire"),
                "{reason:?}"
            );
        }
        _ => panic!("the run's write was not discarded"),
    }
    assert_eq!(content(&db), "Prefers concise answers");
    // A run that started after the delete finished writes. (One that starts
    // while the chat is still being deleted could read its rows, and is
    // discarded too.)
    db.with_connection(|conn| finish(conn));
    db.with_connection(|conn| mc_db::closed_chats::mark_run(conn, 2))
        .unwrap();
    assert!(matches!(
        engine.commit(&db, &gate(2), update),
        Gated::Written(())
    ));
    assert_eq!(content(&db), "Text derived from the retired chat");
}

/// One batch that writes a row naming its run when applied, as the nightly
/// classify task does through the write gate.
struct WritesOneRow;

struct WriteBatch;

impl Task for WritesOneRow {
    fn kind(&self) -> &'static str {
        "classify-memories"
    }
    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(vec![Box::new(WriteBatch)])
    }
}

impl run::TaskInput for WriteBatch {
    fn system(&self) -> &str {
        "system"
    }
    fn prompt(&self, _: crate::summary::fit::Window, _: u64) -> Option<String> {
        Some("batch".into())
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        (reply == "ok")
            .then_some(())
            .ok_or_else(|| format!("not ok: {reply}"))
    }
}

impl Batch for WriteBatch {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _: &TaskReply,
        run: i64,
    ) -> Result<crate::dreamer::task::Applied, String> {
        tx.execute("INSERT INTO run_writes(run) VALUES (?1)", [run])
            .map_err(|error| error.to_string())?;
        Ok(crate::dreamer::task::Applied {
            proposed: 1,
            applied: 1,
            dropped: Vec::new(),
        })
    }
}

/// A run a person starts from the apps ("Run now") is started by its own
/// path, not by the scheduled one. It records what the retire had decided
/// before it reads anything, as every nightly run does, so its write gate
/// discards its result when a chat is being deleted.
pub async fn a_run_a_person_starts_is_discarded_while_a_chat_is_being_deleted(
    begin: fn(&rusqlite::Connection),
) {
    use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, Client, Ends};

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| {
        conn.execute_batch("CREATE TABLE run_writes(run INTEGER)")?;
        // The retire's record of run starts is shared by every test of this
        // process, and other tests' stores number their runs from 1. Number
        // this store's runs far from theirs, so a mark another test left
        // cannot stand in for this run's own.
        let other = store::start_run(conn, &OwnerKey::project("pj-other"), "t", "t", "swe", 1)?;
        conn.execute(
            "UPDATE dream_task_runs SET id = 734000001, ended_at = 1, outcome = 'applied' WHERE id = ?1",
            [other],
        )
    })
    .unwrap();
    db.with_connection(|conn| begin(conn));
    let engine = Arc::new(
        Engine::new("this", vec![Box::new(WritesOneRow)])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
    );
    let settings = Settings::default();
    let profile = Arc::new(crate::memory_profile::prompt_profile(None).unwrap());
    engine.see_project(
        &db,
        "pj-run-now",
        super::tests::FOLDER,
        profile,
        &settings,
        1,
    );
    let client = Arc::new(Client::new(&["p/a"], &[Ends::Reply("ok")]));
    let (dispatch, fence) = DispatchFence::observe(&client);
    engine
        .run_now(
            &db,
            &dispatch,
            &settings,
            "pj-run-now",
            "classify-memories",
            None,
        )
        .unwrap();
    drop(dispatch);
    fence.settled(&engine).await;
    let (run, written): (i64, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT max(id) FROM dream_task_runs),
                        (SELECT count(*) FROM run_writes)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert!(run > 734000001, "the person's run was recorded");
    assert_eq!(written, 0, "the run's write was not discarded");
}
