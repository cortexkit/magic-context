//! Moving and copying one legacy key's pool, on a store at the module's
//! schema built from the plugin's fresh schema.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection};

use super::pool::{self, Held, Outcome};
use super::store;
use crate::context_db::ContextDb;
use crate::memory_writes::normalized_hash;

const KEY: &str = "git:0123abcd";

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

fn memory(conn: &Connection, owner: &str, content: &str, status: &str) -> i64 {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                               first_seen_at, created_at, updated_at, last_seen_at, status,
                               seen_count, retrieval_count, source_project_id)
         VALUES ('project', ?1, 'swe:naming', 'NAMING', ?2, ?3, 100, 100, 100, 100, ?4, 1, 0, ?1)",
        params![owner, content, normalized_hash(content), status],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn history(conn: &Connection, memory: i64) {
    conn.execute(
        "INSERT INTO memory_history (memory_id, revision, previous_text, applied_at, reason,
                                     evidence_json, source_ids_json, decision_key)
         VALUES (?1, 1, 'an older text', 1, 'edit', '[]', '[]', 'decision-1')",
        [memory],
    )
    .unwrap();
}

fn verification(conn: &Connection, memory: i64, file: &str) {
    conn.execute(
        "INSERT INTO memory_verifications (memory_id, file_path, verified_at, mapped_at)
         VALUES (?1, ?2, 7, 7)",
        params![memory, file],
    )
    .unwrap();
}

fn note(conn: &Connection, kind: &str, project: &str, content: &str) -> i64 {
    conn.execute(
        "INSERT INTO notes (type, content, session_id, project_path, created_at, updated_at)
         VALUES (?1, ?2, 'ses-1', ?3, 1, 1)",
        params![kind, content, project],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// The knowledge and session rows a 0.49 project leaves: a live memory with
/// history and a verification, an archived one it superseded, a smart note,
/// a session note, the session's project mapping and a commit with a vector.
/// Returns the two memories' ids.
fn legacy_project(conn: &Connection) -> (i64, i64) {
    // The archived memory comes first, so a batch can copy it before the
    // memory it points at.
    let old = memory(conn, KEY, "The head changes every pass.", "archived");
    let live = memory(conn, KEY, "The head is frozen between folds.", "active");
    conn.execute(
        "UPDATE memories SET superseded_by_memory_id = ?1 WHERE id = ?2",
        [live, old],
    )
    .unwrap();
    history(conn, live);
    verification(conn, live, "src/head.rs");
    note(conn, "smart", KEY, "Check the release once CI is green.");
    note(conn, "session", KEY, "Finish the review.");
    conn.execute(
        "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
         VALUES ('ses-1', 'opencode', ?1, 1)",
        [KEY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO git_commits (sha, project_path, short_sha, message, committed_at, indexed_at)
         VALUES ('0123abcd0123abcd', ?1, '0123abc', 'first commit', 1, 1)",
        [KEY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO git_commit_embeddings (project_path, sha, embedding, model_id, created_at)
         VALUES (?1, '0123abcd0123abcd', x'0000803f', 'mock-embed', 1)",
        [KEY],
    )
    .unwrap();
    (live, old)
}

/// The commit of [`legacy_project`] in `project`: its rows, its vectors
/// and its full-text entries there.
fn commit_in(conn: &Connection, project: &str) -> [i64; 3] {
    [
        "SELECT count(*) FROM git_commits WHERE project_path = ?1 AND sha = '0123abcd0123abcd'",
        "SELECT count(*) FROM git_commit_embeddings WHERE project_path = ?1 AND sha = '0123abcd0123abcd'",
        "SELECT count(*) FROM git_commits_fts WHERE git_commits_fts MATCH 'first' AND project_path = ?1",
    ]
    .map(|sql| count(conn, sql, project))
}

fn count(conn: &Connection, sql: &str, project: &str) -> i64 {
    conn.query_row(sql, [project], |row| row.get(0)).unwrap()
}

fn memories_of(conn: &Connection, project: &str) -> i64 {
    count(
        conn,
        "SELECT count(*) FROM memories WHERE level = 'project' AND owner_id = ?1",
        project,
    )
}

fn live_with(conn: &Connection, project: &str, content: &str) -> Vec<i64> {
    conn.prepare(
        "SELECT id FROM memories WHERE level = 'project' AND owner_id = ?1 AND content = ?2
            AND status IN ('active', 'permanent') ORDER BY id",
    )
    .unwrap()
    .query_map(params![project, content], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn targets(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// Run batches until the pool is settled, as a round does, and add up what
/// they did.
fn settle(conn: &mut Connection, mut step: impl FnMut(&mut Connection) -> Outcome) -> Outcome {
    let mut done: BTreeMap<String, pool::Rows> = BTreeMap::new();
    loop {
        match step(conn) {
            Outcome::Done(batch) => {
                for (project, rows) in batch {
                    let total = done.entry(project).or_default();
                    for (table, count) in rows {
                        *total.entry(table).or_default() += count;
                    }
                }
            }
            Outcome::Nothing if done.is_empty() => return Outcome::Nothing,
            Outcome::Nothing => return Outcome::Done(done),
            held => return held,
        }
    }
}

/// Move the pool to `to`, `limit` rows a batch.
fn move_all(conn: &mut Connection, to: &str, limit: usize) -> Outcome {
    let mut progress = pool::Progress::default();
    settle(conn, |conn| {
        pool::move_step(conn, &mut progress, KEY, to, &targets(&[KEY]), 5, limit).unwrap()
    })
}

/// Copy the pool to `to`, `limit` source rows a batch.
fn copy_all(conn: &mut Connection, to: &[&str], limit: usize) -> Outcome {
    let mut progress = pool::Progress::default();
    settle(conn, |conn| {
        pool::copy_step(conn, &mut progress, KEY, &targets(to), 5, limit).unwrap()
    })
}

#[test]
fn all_batch_sizes_preserve_the_same_legacy_and_join_results() {
    use super::joins::{Move, Step};
    use crate::replica::join_history::FinishedJoin;
    use crate::replica::join_status::{IdChange, Kind};
    let mut baseline = None;
    for limit in 1..=pool::BATCH {
        let (_dir, db) = store();
        let copied = db.with_connection(|conn| {
            legacy_project(conn);
            memory(conn, "pj-a", "The head is frozen between folds.", "active");
            conn.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 100)
                 INSERT INTO notes (type, content, session_id, project_path, created_at, updated_at)
                 SELECT 'smart', 'Test note ' || i, 'ses-1', ?1, 1, 1 FROM n",
                [KEY],
            )
            .unwrap();
            copy_all(conn, &["pj-a", "pj-b"], limit)
        });
        let stamp = FinishedJoin {
            seq: 1,
            hub_id: "hub".into(),
            done_at_ms: 8,
            id_changes: vec![IdChange {
                kind: Kind::Project,
                old_id: "pj-a".into(),
                new_id: "pj-fleet".into(),
            }],
        };
        let mut movement = Move::new(&db, std::slice::from_ref(&stamp)).unwrap();
        db.with_connection(|conn| {
            while matches!(movement.step(conn, limit).unwrap(), Step::Moved { .. }) {}
            let dump = |sql| {
                conn.prepare(sql).unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap()
            };
            let result = (copied,
                dump("SELECT json_array(owner_id, content, status, superseded_by_memory_id, seen_count) FROM memories ORDER BY id"),
                dump("SELECT json_array(project_path, type, content) FROM notes ORDER BY project_path, content"),
                dump("SELECT json_array(project_path, sha, model_id, hex(embedding)) FROM git_commit_embeddings ORDER BY project_path"),
                dump("SELECT json_array(project_path, session_id) FROM session_projects ORDER BY session_id"),
            );
            if let Some(baseline) = &baseline {
                assert_eq!(&result, baseline, "source-row cap {limit}");
            } else {
                baseline = Some(result);
            }
        });
    }
}

#[test]
fn a_table_walk_uses_the_last_rowid_even_while_earlier_rows_still_match() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let first = note(conn, "smart", KEY, "First row");
        let second = note(conn, "smart", KEY, "Second row");
        let table = store::shape(conn, "notes", "project_path", None).unwrap();
        assert_eq!(
            store::next_ids(conn, &table, "1", KEY, Some(first), 1).unwrap(),
            [second]
        );
    });
}

#[test]
fn a_selected_row_that_changed_owners_is_not_moved() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let id = note(conn, "smart", KEY, "The chosen row changed owners");
        let mut progress = pool::Progress::default();
        let selected = progress.find(conn, KEY, None, false, 1).unwrap();
        assert_eq!(selected.len(), 1);
        conn.execute(
            "UPDATE notes SET project_path = 'pj-other' WHERE id = ?1",
            [id],
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        let moved = pool::move_batch(
            &tx,
            &mut progress,
            pool::Pair {
                from: KEY,
                to: "pj-target",
                join_kind: None,
            },
            1,
            &selected,
        )
        .unwrap();
        assert_eq!(moved.count, 0);
        tx.commit().unwrap();
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM notes WHERE project_path = ?1",
                "pj-other"
            ),
            1
        );
    });
}

#[test]
fn a_key_one_project_claims_moves_whole_and_a_rerun_moves_nothing() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let (live, old) = legacy_project(conn);
        let outcome = move_all(conn, "pj-a", 2);
        let expected: pool::Rows = [
            ("git_commits", 1),
            ("memories", 2),
            ("notes", 2),
            ("session_projects", 1),
        ]
        .into_iter()
        .map(|(table, rows)| (table.to_owned(), rows))
        .collect();
        assert_eq!(
            outcome,
            Outcome::Done(BTreeMap::from([("pj-a".to_owned(), expected)]))
        );
        // Every row moved, the memories with their ids.
        assert!(store::keys_with_rows(conn).unwrap().is_empty());
        // The session's project mapping names the project now.
        assert_eq!(
            count(conn, "SELECT count(*) FROM session_projects WHERE session_id = 'ses-1' AND project_path = ?1", "pj-a"),
            1
        );
        // The commit's vector and search entry went with it.
        assert_eq!(commit_in(conn, "pj-a"), [1, 1, 1]);
        assert_eq!(commit_in(conn, KEY), [0, 0, 0]);
        let owners: Vec<(i64, String, Option<String>)> = conn
            .prepare("SELECT id, owner_id, source_project_id FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            owners,
            vec![
                (old, "pj-a".into(), Some("pj-a".into())),
                (live, "pj-a".into(), Some("pj-a".into()))
            ]
        );
        assert_eq!(
            count(conn, "SELECT count(*) FROM identity_merge_log WHERE to_identity = ?1 AND action = 'rekeyed'", "pj-a"),
            6
        );
        assert_eq!(
            count(conn, "SELECT count(*) FROM v22_identity_rekey_map WHERE new_project_path = ?1", "pj-a"),
            1
        );
        assert_eq!(move_all(conn, "pj-a", 2), Outcome::Nothing);
        assert_eq!(
            count(conn, "SELECT count(*) FROM identity_merge_log WHERE to_identity = ?1", "pj-a"),
            6
        );
    });
}

#[test]
fn a_rekey_takes_pending_classification_items_and_keeps_an_existing_target_item() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let ordinary = memory(conn, KEY, "A memory with one pending item.", "active");
        let duplicate = memory(conn, KEY, "A memory with an item at each key.", "active");
        conn.execute("UPDATE memories SET revision=2 WHERE id=?1", [duplicate])
            .unwrap();
        for (sequence, project, memory_id, revision, part) in [
            (1, KEY, ordinary, 1, "part-ordinary"),
            (2, KEY, duplicate, 1, "part-source"),
            (3, "pj-a", duplicate, 2, "part-target"),
        ] {
            conn.execute(
                "INSERT INTO memory_classification_items(enqueue_sequence,project_path,memory_id,
                      saved_revision,source_session_id,tool_call_part_id,save_ordinal,excerpt)
                 VALUES (?1,?2,?3,?4,'head',?5,?4,?4 || ' excerpt')",
                params![sequence, project, memory_id, revision, part],
            )
            .unwrap();
        }

        move_all(conn, "pj-a", 100);

        let items: Vec<(i64, String, i64, i64, String)> = conn
            .prepare(
                "SELECT enqueue_sequence,project_path,memory_id,saved_revision,state
                 FROM memory_classification_items ORDER BY enqueue_sequence",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // The target row keeps its sequence number: a scoring request the
        // target project already sent may name it, and its answer is recorded
        // by that number. The source duplicate is discarded.
        assert_eq!(
            items,
            [
                (1, "pj-a".into(), ordinary, 1, "pending".into()),
                (3, "pj-a".into(), duplicate, 2, "pending".into()),
            ]
        );
    });
}

#[test]
fn a_moved_memory_that_duplicates_a_live_one_leaves_one_live_memory_with_its_history() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let text = "Keep the head frozen between folds.";
        let survivor = memory(conn, "pj-a", text, "permanent");
        conn.execute(
            "UPDATE memories SET seen_count = 2, retrieval_count = 1, first_seen_at = 100 WHERE id = ?1",
            [survivor],
        )
        .unwrap();
        let duplicate = memory(conn, KEY, text, "active");
        conn.execute(
            "UPDATE memories SET seen_count = 3, retrieval_count = 4, first_seen_at = 50 WHERE id = ?1",
            [duplicate],
        )
        .unwrap();
        verification(conn, duplicate, "src/head.rs");
        move_all(conn, "pj-a", pool::BATCH);

        assert_eq!(live_with(conn, "pj-a", text), vec![survivor]);
        let (seen, retrieved, first, status, merged): (i64, i64, i64, String, String) = conn
            .query_row(
                "SELECT seen_count, retrieval_count, first_seen_at, status, merged_from
                   FROM memories WHERE id = ?1",
                [survivor],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!((seen, retrieved, first), (5, 5, 50));
        assert_eq!(status, "permanent", "a permanent survivor stays permanent");
        assert_eq!(merged, format!("[{duplicate}]"));
        assert_eq!(
            count(conn, "SELECT count(*) FROM memory_verifications WHERE memory_id = ?1", &survivor.to_string()),
            1
        );
        // The duplicate is history now, in the project it moved to.
        let (owner, status, by): (String, String, i64) = conn
            .query_row(
                "SELECT owner_id, status, superseded_by_memory_id FROM memories WHERE id = ?1",
                [duplicate],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((owner.as_str(), status.as_str(), by), ("pj-a", "archived", survivor));
        assert_eq!(
            count(conn, "SELECT count(*) FROM identity_merge_log WHERE action = 'superseded' AND row_id = ?1", &duplicate.to_string()),
            1
        );
    });
}

/// Two copies of one memory become one, which ends when the later of them
/// would. Only a changed end counts as an edit of the memory.
#[test]
fn the_memory_that_stays_of_two_copies_ends_with_the_later_one() {
    let (sooner, later) = (3_000_000_000_000_i64, 4_000_000_000_000_i64);
    for (kept, moved, expected) in [
        (Some(sooner), Some(later), Some(later)),
        (Some(later), Some(sooner), Some(later)),
        (Some(sooner), None, None),
        (None, Some(later), None),
    ] {
        let (_dir, db) = store();
        db.with_connection(|conn| {
            let text = "The forms go to Dana by Friday.";
            let survivor = memory(conn, "pj-a", text, "active");
            let duplicate = memory(conn, KEY, text, "active");
            for (id, end) in [(survivor, kept), (duplicate, moved)] {
                conn.execute(
                    "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
                    params![id, end],
                )
                .unwrap();
            }
            move_all(conn, "pj-a", pool::BATCH);
            assert_eq!(live_with(conn, "pj-a", text), vec![survivor]);
            let (end, updated): (Option<i64>, i64) = conn
                .query_row(
                    "SELECT expires_at, updated_at FROM memories WHERE id = ?1",
                    [survivor],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(end, expected, "{kept:?}, {moved:?}");
            assert_eq!(updated != 100, kept != expected, "{kept:?}, {moved:?}");
        });
    }
}

#[test]
fn a_key_two_projects_claim_gives_each_its_own_copy_with_history() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let (live, old) = legacy_project(conn);
        // One memory a batch: a copy is made before the copy it points at.
        let outcome = copy_all(conn, &["pj-b", "pj-a"], 1);
        let Outcome::Done(done) = outcome else {
            panic!("the pool was copied: {outcome:?}");
        };
        assert_eq!(done.keys().collect::<Vec<_>>(), vec!["pj-a", "pj-b"]);

        // The first project keeps the originals, ids and all.
        let originals: Vec<i64> = conn
            .prepare("SELECT id FROM memories WHERE owner_id = 'pj-a' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(originals, vec![old, live]);
        // The second gets its own copies, pointing at each other.
        let copies: Vec<(i64, String, Option<i64>)> = conn
            .prepare(
                "SELECT id, status, superseded_by_memory_id FROM memories
                  WHERE owner_id = 'pj-b' ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(copies.len(), 2);
        let (old_copy, live_copy) = (copies[0].0, copies[1].0);
        assert!(old_copy > live, "copies get new ids");
        assert_eq!(copies[0], (old_copy, "archived".into(), Some(live_copy)));
        assert_eq!(copies[1], (live_copy, "active".into(), None));
        for (memory, table) in [(live, "memory_history"), (live_copy, "memory_history"),
                                (live, "memory_verifications"), (live_copy, "memory_verifications")] {
            assert_eq!(
                count(conn, &format!("SELECT count(*) FROM {table} WHERE memory_id = ?1"), &memory.to_string()),
                1,
                "{table} of {memory}"
            );
        }
        // Smart notes are knowledge and the session's note stays. The
        // session's project mapping moves to the first project by id, as its
        // originals do, so the project's session reads still find it.
        for project in ["pj-a", "pj-b"] {
            assert_eq!(
                count(conn, "SELECT count(*) FROM notes WHERE project_path = ?1 AND type = 'smart'", project),
                1
            );
        }
        assert_eq!(count(conn, "SELECT count(*) FROM notes WHERE project_path = ?1", KEY), 1);
        assert_eq!(
            count(conn, "SELECT count(*) FROM notes WHERE project_path = ?1 AND type = 'session'", KEY),
            1
        );
        assert_eq!(count(conn, "SELECT count(*) FROM session_projects WHERE project_path = ?1", "pj-a"), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM session_projects WHERE project_path <> ?1", "pj-a"), 0);
        assert_eq!(done["pj-a"]["session_projects"], 1);
        assert!(!done["pj-b"].contains_key("session_projects"), "a mapping is never copied");
        // Each project gets the commit, with its vector and its search entry.
        assert_eq!(commit_in(conn, "pj-a"), [1, 1, 1]);
        assert_eq!(commit_in(conn, "pj-b"), [1, 1, 1]);
        assert_eq!(commit_in(conn, KEY), [0, 0, 0]);
        for table in ["git_commits", "git_commit_embeddings"] {
            assert_eq!(
                count(conn, &format!("SELECT count(*) FROM identity_merge_log WHERE action = 'copied' AND to_identity = ?1 AND table_name = '{table}'"), "pj-b"),
                1,
                "{table}"
            );
        }
        assert_eq!(done["pj-b"]["git_commit_embeddings"], 1);
        assert_eq!(memories_of(conn, KEY), 0, "no memory is left under the key");
        assert_eq!(
            count(conn, "SELECT count(*) FROM identity_merge_log WHERE action = 'copied' AND to_identity = ?1 AND table_name = 'memories'", "pj-b"),
            2
        );

        // Only session rows are left, so a rerun copies nothing.
        let before = count(conn, "SELECT count(*) FROM identity_merge_log WHERE from_identity = ?1", KEY);
        assert_eq!(copy_all(conn, &["pj-a", "pj-b"], 1), Outcome::Nothing);
        assert_eq!(
            count(conn, "SELECT count(*) FROM identity_merge_log WHERE from_identity = ?1", KEY),
            before
        );
        assert_eq!(memories_of(conn, "pj-b"), 2);
    });
}

#[test]
fn a_copy_that_duplicates_a_live_memory_resolves_only_in_that_project() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let text = "Summaries never bust the cache.";
        let theirs = memory(conn, "pj-b", text, "active");
        let source = memory(conn, KEY, text, "active");
        conn.execute("UPDATE memories SET seen_count = 4 WHERE id = ?1", [source])
            .unwrap();
        copy_all(conn, &["pj-a", "pj-b"], pool::BATCH);

        // The first project had no duplicate: the original lives there.
        assert_eq!(live_with(conn, "pj-a", text), vec![source]);
        // The second keeps its own memory, which absorbs the copy's history.
        assert_eq!(live_with(conn, "pj-b", text), vec![theirs]);
        let seen: i64 = conn
            .query_row(
                "SELECT seen_count FROM memories WHERE id = ?1",
                [theirs],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(seen, 5);
        let copy: (String, i64) = conn
            .query_row(
                "SELECT status, superseded_by_memory_id FROM memories
                  WHERE owner_id = 'pj-b' AND id <> ?1",
                [theirs],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(copy, ("archived".into(), theirs));
        let original_seen: i64 = conn
            .query_row(
                "SELECT seen_count FROM memories WHERE id = ?1",
                [source],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(original_seen, 4, "the first project's memory is not merged");
    });
}

#[test]
fn keys_in_different_workspaces_hold_a_move() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        legacy_project(conn);
        conn.execute_batch(&format!(
            "INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'one', 1, 1), (2, 'two', 1, 1);
             INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
             VALUES (1, '{KEY}', 'old', '/old', 1), (2, 'pj-a', 'new', '/new', 1);"
        ))
        .unwrap();
        assert_eq!(
            move_all(conn, "pj-a", pool::BATCH),
            Outcome::Held(Held::Workspaces(BTreeSet::from([1, 2])))
        );
        assert_eq!(memories_of(conn, KEY), 2);
    });
}

/// A table added later with a project column must be sorted on purpose:
/// copied to every project of a contested key, moved to its first project
/// only, or left under it.
#[test]
fn every_project_keyed_table_is_sorted_for_a_contested_key() {
    let conn = ContextDb::fresh_in_memory();
    let found: BTreeSet<String> = store::discover(&conn)
        .unwrap()
        .into_iter()
        .map(|table| table.name)
        .collect();
    let sorted: BTreeSet<String> = pool::contested_tables()
        .into_iter()
        .chain(pool::LEFT.iter().copied())
        .map(str::to_owned)
        .collect();
    assert_eq!(found, sorted);
}

#[test]
fn kept_reviews_stay_with_their_original_project_during_moves_and_joins() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        legacy_project(conn);
        conn.execute(
            "INSERT INTO project_removal_reviews (review_digest, project_id, expires_at_ms, groups_json) VALUES
                ('legacy-digest', ?1, 15000, NULL), ('join-digest', 'pj-a', 20000, '[]')",
            [KEY],
        )
        .unwrap();
        assert!(matches!(move_all(conn, "pj-a", 1), Outcome::Done(_)));
        assert_eq!(memories_of(conn, KEY), 0);
        assert_eq!(memories_of(conn, "pj-a"), 2);
    });
    super::joins::apply_project_join_for_test(&db, "pj-a", "pj-fleet");
    db.with_connection(|conn| {
        assert_eq!(memories_of(conn, "pj-a"), 0);
        assert_eq!(memories_of(conn, "pj-fleet"), 2);
        let kept = conn
            .prepare(
                "SELECT review_digest, project_id, expires_at_ms, groups_json
                      FROM project_removal_reviews ORDER BY review_digest",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<(String, String, i64, Option<String>)>>>()
            .unwrap();
        assert_eq!(
            kept,
            [
                (
                    "join-digest".into(),
                    "pj-a".into(),
                    20000,
                    Some("[]".into())
                ),
                ("legacy-digest".into(), KEY.into(), 15000, None),
            ]
        );
        assert!(super::store::keys_with_rows(conn).unwrap().is_empty());
    });
}

#[test]
fn only_a_category_the_project_had_of_its_own_marks_a_moved_memory_for_review() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let own = memory(conn, "pj-a", "An architecture fact pj-a had.", "active");
        conn.execute(
            "UPDATE memories SET category = 'swe:architecture' WHERE id = ?1",
            [own],
        )
        .unwrap();
        let architecture = memory(conn, KEY, "A new architecture fact.", "active");
        conn.execute(
            "UPDATE memories SET category = 'swe:architecture' WHERE id = ?1",
            [architecture],
        )
        .unwrap();
        // Two naming memories, a batch each: the first reaching pj-a doesn't
        // make naming one of pj-a's own categories for the second.
        let first = memory(conn, KEY, "The first naming rule.", "active");
        let second = memory(conn, KEY, "The second naming rule.", "active");
        move_all(conn, "pj-a", 1);
        let review = |id: i64| -> Option<String> {
            conn.query_row(
                "SELECT json_extract(metadata_json, '$.identity_merge_review') FROM memories WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(review(architecture).as_deref(), Some(KEY));
        assert_eq!(review(first), None);
        assert_eq!(review(second), None);
        assert_eq!(review(own), None);
    });
}

/// Tables whose key is the project column itself, or includes it, keep one
/// row per project. A second project that already has its own such row
/// keeps it and takes the larger progress values; the copy must not try to
/// insert a second row under the same key.
#[test]
fn a_copy_merges_into_rows_keyed_by_the_project_the_second_project_already_has() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        for (project, active) in [(KEY, 200), ("pj-b", 100)] {
            for scope in ["memory", "commit"] {
                conn.execute(
                    "INSERT INTO embedding_identity_active (project_path, scope, model_id, last_active_at)
                     VALUES (?1, ?2, 'model-1', ?3)",
                    params![project, scope, active],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO embedding_registrations (project_path, model_id, updated_at)
                 VALUES (?1, 'model-1', ?2)",
                params![project, active],
            )
            .unwrap();
        }

        let outcome = copy_all(conn, &["pj-a", "pj-b"], 100);
        let Outcome::Done(_) = outcome else {
            panic!("the pool was copied: {outcome:?}");
        };

        // The first project takes the originals; the second keeps its own
        // rows, one per key, with the newer activity time.
        let identity = |project: &str| {
            count(conn, "SELECT count(*) FROM embedding_identity_active WHERE project_path = ?1", project)
        };
        assert_eq!(identity(KEY), 0);
        assert_eq!(identity("pj-a"), 2);
        assert_eq!(identity("pj-b"), 2);
        assert_eq!(
            count(conn, "SELECT min(last_active_at) FROM embedding_identity_active WHERE project_path = ?1", "pj-b"),
            200
        );
        let registrations = |project: &str| {
            count(conn, "SELECT count(*) FROM embedding_registrations WHERE project_path = ?1", project)
        };
        assert_eq!(registrations(KEY), 0);
        assert_eq!(registrations("pj-a"), 1);
        assert_eq!(registrations("pj-b"), 1);
        for table in ["embedding_identity_active", "embedding_registrations"] {
            assert!(
                count(conn, &format!("SELECT count(*) FROM identity_merge_log WHERE action = 'copy_merged' AND to_identity = ?1 AND table_name = '{table}'"), "pj-b") > 0,
                "{table}"
            );
        }
    });
}

/// The legacy move is captured for the user's other computers: each memory
/// it moves to the project's id is queued once, its revision raised once
/// ([`crate::replica`]).
#[test]
fn a_move_queues_one_outbox_row_per_moved_memory() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let (live, old) = legacy_project(conn);
        mark_sent(conn);
        let before = state(conn);
        move_all(conn, "pj-a", 2);
        let mut expected = vec![format!("memory:{live}"), format!("memory:{old}")];
        expected.sort();
        assert_eq!(assert_changes_captured(conn, &before), expected);
    });
}
