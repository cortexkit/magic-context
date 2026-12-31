use std::sync::Mutex;

use super::{chunks::mail, *};

#[test]
fn importance_keeps_evidence_and_vectors_but_new_text_or_question_drops_the_old_vector() {
    let author = Computer::new("author");
    author.memory("m", "Old release rule.");
    author.sql(
        "INSERT INTO primers (global_id, project_path, question, answer, created_at, updated_at)
                VALUES ('primer', 'p', 'Old question?', 'Answer.', 1, 1)",
    );
    let memory = author.winner("m");
    let primer = author.winner("primer");
    let mut peer = Computer::new("peer");
    peer.merge([memory, primer]);
    peer.sql("INSERT INTO memory_clause_evidence (memory_id, revision, clause_ordinal, text_hash, evidence_json)
                SELECT id, revision, 0, 'old-evidence', '[]' FROM memories;
              INSERT INTO memory_embeddings (memory_id, embedding, model_id)
                SELECT id, x'01', 'model' FROM memories;
              UPDATE primers SET question_embedding = x'02', question_embedding_model_id = 'model'");
    author.sql(
        "UPDATE memories SET importance = 55;
                UPDATE primers SET answer = 'Updated answer.'",
    );
    peer.merge([author.winner("m"), author.winner("primer")]);
    assert_eq!(peer.value::<i64>("SELECT importance FROM memories"), 55);
    assert_eq!(
        peer.value::<String>("SELECT answer FROM primers"),
        "Updated answer."
    );
    assert_eq!(
        peer.value::<String>(
            "SELECT e.text_hash FROM memory_clause_evidence e
                   JOIN memories m ON m.id = e.memory_id AND m.revision = e.revision"
        ),
        "old-evidence"
    );
    assert_eq!(
        peer.value::<Vec<u8>>("SELECT embedding FROM memory_embeddings"),
        [1]
    );
    assert_eq!(
        peer.value::<Vec<u8>>("SELECT question_embedding FROM primers"),
        [2]
    );

    let next_text = "New release rule.";
    author.db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET content = ?1, normalized_hash = ?2",
            params![next_text, normalized_hash(next_text)],
        )
        .unwrap();
    });
    author.sql("UPDATE primers SET question = 'New question?'");
    peer.merge([author.winner("m"), author.winner("primer")]);
    assert_eq!(
        peer.value::<String>("SELECT content FROM memories"),
        next_text
    );
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM memory_embeddings"),
        0
    );
    assert_eq!(
        peer.value::<String>("SELECT question FROM primers"),
        "New question?"
    );
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM primers WHERE question_embedding IS NULL AND question_embedding_model_id IS NULL"), 1);
}

#[test]
fn an_archive_carries_its_prior_permanent_status_into_history_and_the_next_body() {
    let author = Computer::new("author");
    author.memory("m", "Fact.");
    let active = author.winner("m");
    let permanent = edited(&active, |f| {
        f.insert("status".into(), json!("permanent"));
    });
    let archived = edited(&permanent, |f| {
        f.insert("status".into(), json!("archived"));
        f.insert("status_before_archive".into(), json!("permanent"));
    });
    let mut seen = Computer::new("seen");
    seen.merge([active]);
    seen.merge([archived.clone()]);
    assert_eq!(
        seen.value::<String>(
            "SELECT json_extract(before_json, '$.snapshot.status') FROM memory_history"
        ),
        "active"
    );
    seen.db.with_connection(|conn| {
        let id = conn
            .query_row("SELECT id FROM memories", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            memory_writes::person::restored_status(conn, id).unwrap(),
            "permanent"
        );
    });

    let mut first_seen_archived = Computer::new("first-seen-archived");
    first_seen_archived.merge([archived]);
    // Nothing was replaced here, but Restore looks for the earlier status in
    // history. The one entry says so, and that it has no row before it.
    assert_eq!(
        first_seen_archived.value::<String>(
            "SELECT group_concat(COALESCE(json_extract(before_json, '$.snapshot.status'), 'none')
                 || ' ' || json_extract(after_json, '$.statusBeforeArchive')) FROM memory_history"
        ),
        "none permanent"
    );
    first_seen_archived.night("UPDATE memories SET importance = 55", 7);
    let newer = first_seen_archived.winner("m");
    assert_eq!(fields(&newer)["status_before_archive"], "permanent");
    seen.merge([newer.clone()]);
    assert_eq!(seen.winner("m"), newer);
}

#[test]
fn an_incoming_status_only_change_updates_the_own_status_of_a_row_set_aside() {
    let author = Computer::new("author");
    author.memory("a", "One fact.");
    author.memory("z", "Other fact.");
    let a = author.winner("a");
    let z = edited(&author.winner("z"), |f| {
        f.insert("content".into(), fields(&a)["content"].clone());
        f.insert(
            "normalized_hash".into(),
            fields(&a)["normalized_hash"].clone(),
        );
    });
    let mut peer = Computer::new("peer");
    peer.merge([a.clone(), z.clone()]);
    assert_eq!(
        peer.value::<String>(
            "SELECT m.global_id FROM memories m JOIN replica_derived d ON d.local_id = m.id"
        ),
        "z"
    );
    let no_longer_holds_fact = edited(&a, |f| {
        f.insert("status".into(), json!("archived"));
    });
    let permanent = edited(&z, |f| {
        f.insert("status".into(), json!("permanent"));
    });
    peer.merge([no_longer_holds_fact, permanent.clone()]);
    assert_eq!(
        peer.value::<String>("SELECT status FROM memories WHERE global_id = 'z'"),
        "permanent"
    );
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM replica_derived"), 0);
    assert_eq!(peer.rebuild(&permanent), *fields(&permanent));
}

#[test]
fn retracting_a_conflict_removes_the_peer_link_without_retracting_other_edges() {
    let author = Computer::new("author");
    let a = author.memory("a", "First fact.");
    let b = author.memory("b", "Second fact.");
    let c = author.memory("c", "Third fact.");
    author.sql(&format!(
        "INSERT INTO memory_conflict_links (left_id, right_id, decision_key)
                         VALUES ({a}, {b}, 'retract'), ({b}, {c}, 'keep')"
    ));
    let mut peer = Computer::new("peer");
    peer.merge([author.winner("a"), author.winner("b"), author.winner("c")]);
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM memory_conflict_links"),
        2
    );
    author.sql("DELETE FROM memory_conflict_links WHERE decision_key = 'retract'");
    let newer = author.winner("a");
    assert_eq!(fields(&newer)["conflicts"], json!([]));
    peer.merge([newer.clone()]);
    assert_eq!(
        peer.value::<String>("SELECT decision_key FROM memory_conflict_links"),
        "keep"
    );
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM memory_conflict_links"),
        1
    );
    assert_eq!(peer.rebuild(&newer), *fields(&newer));
}

#[test]
fn incoming_memory_primer_and_observation_notify_their_app_scopes_after_commit() {
    use crate::context_db::Change;

    let author = Computer::new("author");
    author.memory("memory", "Fact.");
    author.sql(
        "INSERT INTO primers (global_id, project_path, question, answer, created_at, updated_at)
                VALUES ('primer', 'q', 'Question?', 'Answer.', 1, 1);
                INSERT INTO memory_observations (global_id, content, session_id, created_at)
                VALUES ('observation', 'Noticed a fact.', 's1', 1)",
    );
    let mut peer = Computer::new("peer");
    let path = peer.db.path.clone();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let observed = notices.clone();
    peer.db.notify(move |change| {
        let reader = ContextDb::diagnostics_reader(&path).unwrap();
        let total: i64 = reader
            .query_row(
                "SELECT (SELECT count(*) FROM memories) +
                (SELECT count(*) FROM primers) + (SELECT count(*) FROM memory_observations)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(total, 3);
        observed.lock().unwrap().push(change);
    });
    let message = mail(
        ["memory", "primer", "observation"]
            .map(|id| author.winner(id))
            .to_vec(),
    );
    peer.store.apply(message.clone()).unwrap();
    peer.store.apply(message).unwrap();
    let notices = notices.lock().unwrap();
    assert_eq!(notices.len(), 3);
    for scope in [
        Change::project_memories("p"),
        Change::project_memories("q"),
        Change::global_memories(),
    ] {
        assert!(notices.contains(&scope));
    }
}
