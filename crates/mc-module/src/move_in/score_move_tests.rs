use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn enter(fixture: &Fixture, request: &MoveRequest, phase: &'static str) {
    CRASH_PHASE.with_borrow_mut(|crash| *crash = Some(phase));
    assert!(fixture
        .run(request)
        .unwrap_err()
        .starts_with(MOVE_INCOMPLETE));
}

fn late_selection(conn: &Connection, revision: i64) -> rusqlite::Result<usize> {
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.execute("INSERT INTO compartment_score_selections(session_id,compartment_id,sequence,revision_id,origin)
        VALUES (?1,1,3,?2,'undo')",params![SOURCE,revision])
}

fn check_foreign_keys(conn: &Connection) {
    assert!(rows(conn, "PRAGMA foreign_key_check", &[]).is_empty());
}

fn selections(conn: &Connection, owner: &str) -> Vec<(i64, Option<i64>, String)> {
    conn.prepare("SELECT sequence,revision_id,origin FROM compartment_score_selections WHERE session_id=?1 ORDER BY sequence").unwrap()
        .query_map([owner],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap()
}

#[test]
fn late_score_selection_before_parent_batch_moves_with_its_revision() {
    let fixture = Fixture::new();
    fixture.score();
    let req = request(FORWARD);
    enter(&fixture, &req, "stage/ready");
    let conn = fixture.context();
    late_selection(&conn, 1).unwrap();
    let captured = selections(&conn, SOURCE);
    let reply = fixture.run(&req).unwrap();
    assert_eq!(selections(&conn, "cc-synthetic"), captured);
    assert!(selections(&conn, SOURCE).is_empty());
    check_foreign_keys(&conn);
    assert_eq!(
        reply.late_source_rows.get("compartment_score_selections"),
        Some(&1)
    );
    assert!(!reply.source_advanced);
    let repeated = fixture.run(&req).unwrap();
    assert_eq!(
        serde_json::to_vec(&repeated).unwrap(),
        serde_json::to_vec(&reply).unwrap()
    );
}

#[test]
fn late_score_selection_after_parent_batch_is_refused_by_the_store() {
    let fixture = Fixture::new();
    fixture.score();
    let req = request(FORWARD);
    enter(&fixture, &req, "rekey/compartment_scores");
    let conn = fixture.context();
    let refused = late_selection(&conn, 1).unwrap_err();
    assert!(
        matches!(refused,rusqlite::Error::SqliteFailure(error,_) if error.extended_code==rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
        "{refused}"
    );
    assert_eq!(selections(&conn, "cc-synthetic").len(), 2);
    assert!(selections(&conn, SOURCE).is_empty());
    assert!(fixture.run(&req).unwrap().late_source_rows.is_empty());
    check_foreign_keys(&conn);
}

#[test]
fn late_new_score_revision_and_selection_keep_their_old_name() {
    let fixture = Fixture::new();
    fixture.score();
    let req = request(FORWARD);
    enter(&fixture, &req, "rekey/compartments");
    let conn = fixture.context();
    let owner: String = conn
        .query_row(
            "SELECT session_id FROM compartments WHERE id=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, "cc-synthetic");
    conn.execute_batch("PRAGMA foreign_keys=ON;
        INSERT INTO compartment_score_revisions(id,session_id,compartment_id,source_identity,old_importance,new_importance,rubric_version,prompt_hash,model,seed_ids,job_id,batch_id,attempt_id,completed_at,reason)
        VALUES (2,'oc-synthetic',1,'late-identity',60,70,1,'prompt','model','[]','job','batch','late-attempt',2,'late score');").unwrap();
    late_selection(&conn, 2).unwrap();
    let reply = fixture.run(&req).unwrap();
    assert!(reply.source_advanced);
    assert_eq!(
        reply.late_source_rows.get("compartment_score_revisions"),
        Some(&1)
    );
    assert_eq!(
        reply.late_source_rows.get("compartment_score_selections"),
        Some(&1)
    );
    assert_eq!(selections(&conn, SOURCE), [(3, Some(2), "undo".into())]);
    assert_eq!(selections(&conn, "cc-synthetic").len(), 2);
    check_foreign_keys(&conn);
}

#[test]
fn late_score_selection_on_a_shared_session_remains_valid() {
    let fixture = Fixture::new();
    fixture.score();
    let mut req = same_id();
    req.session.session = SOURCE.into();
    enter(&fixture, &req, "stage/ready");
    let conn = fixture.context();
    late_selection(&conn, 1).unwrap();
    let before = selections(&conn, SOURCE);
    assert!(fixture.run(&req).unwrap().late_source_rows.is_empty());
    assert_eq!(selections(&conn, SOURCE), before);
    check_foreign_keys(&conn);
}

#[test]
fn mover_foreign_keys_have_a_late_writer_policy() {
    let conn = ContextDb::fresh_in_memory();
    let mut touched: BTreeSet<_> = runner::tables(&conn)
        .unwrap()
        .into_iter()
        .map(|(table, _, _)| table)
        .collect();
    touched.extend(
        [
            "rescore_items",
            "memory_fact_block_links",
            "primers",
            "schema_migrations_meta",
        ]
        .map(str::to_owned),
    );
    let policy = BTreeMap::from([
        ("compartment_score_selections(revision_id,session_id,compartment_id) -> compartment_score_revisions(id,session_id,compartment_id)",
            "Replay reads current children inside the parent's batch and deletes/reinserts them with that parent."),
        ("memory_embeddings(memory_id) -> memories(id)","The memory's referenced id does not move."),
        ("memory_verifications(memory_id) -> memories(id)","Verification evidence continues to refer to the unchanged memory id."),
        ("compartment_chunk_embeddings(compartment_id) -> compartments(id)","The summary's referenced id does not move."),
        ("memory_fact_blocks(publication_id) -> memory_publications(publication_id)","The publication's referenced key does not move."),
        ("memory_pending_facts(publication_id) -> memory_publications(publication_id)","The publication's referenced key does not move."),
        ("memory_fact_block_links(fact_id) -> memory_pending_facts(id)","The fact's referenced id does not move."),
        ("memory_fact_block_links(block_id) -> memory_fact_blocks(id)","Turn one inserts all links in its one commit. Its already-committed publication cannot append links to a block the mover consolidates."),
        ("rescore_items(job_id) -> rescore_jobs(id)","The parent job does not move."),
        ("rescore_items(batch_id) -> rescore_batches(id)","The parent batch does not move."),
        ("rescore_items(attempt_id) -> rescore_attempts(id)","The parent attempt does not move."),
    ]);
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut actual = BTreeSet::new();
    for child in tables {
        type Relation = (String, Vec<(String, String)>);
        let rows=conn.prepare("SELECT id,\"table\",\"from\",\"to\" FROM pragma_foreign_key_list(?1) ORDER BY id,seq").unwrap()
            .query_map([&child],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,row.get::<_,String>(3)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        let mut keys = BTreeMap::<i64, Relation>::new();
        for (fk, parent, from, to) in rows {
            keys.entry(fk)
                .or_insert_with(|| (parent, Vec::new()))
                .1
                .push((from, to));
        }
        for (parent, columns) in keys.into_values() {
            if !touched.contains(&child) && !touched.contains(&parent) {
                continue;
            }
            let (from, to): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
            actual.insert(format!(
                "{child}({}) -> {parent}({})",
                from.join(","),
                to.join(",")
            ));
        }
    }
    let documented: BTreeSet<_> = policy.keys().map(|key| (*key).to_owned()).collect();
    assert_eq!(
        actual, documented,
        "every foreign key touching moved data needs a policy for late children"
    );
}
