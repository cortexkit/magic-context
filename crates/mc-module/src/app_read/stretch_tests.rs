use super::*;
use crate::app_read::head as read;
use crate::summary::stretch::{guard_history_stretch_fingerprints, history_stretches};

fn sql(session: &Session, statements: &str) {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute_batch(statements))
        .unwrap();
}

fn folded_session(dir: &std::path::Path) -> (Session, Settings) {
    folded_session_with_validity(dir, true)
}

fn folded_session_with_validity(dir: &std::path::Path, valid: bool) -> (Session, Settings) {
    let mut session = session();
    session.index_ready = true;
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.join("context.db")).unwrap(),
    ));
    session.project = Some(Project {
        id: "project".into(),
        root: dir.to_string_lossy().into(),
    });
    let settings = Settings {
        memory_enabled: false,
        history_budget_percentage: 0.008,
        ..Settings::default()
    };
    sql(
        &session,
        "WITH RECURSIVE sequences(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM sequences WHERE n<144)
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
           start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, created_at)
         SELECT 'incremental', 'test', n, n, n, 'm'||n, 'm'||n, 'Work '||n, 'Summary',
           'Recent work earns the budget and keeps the useful details.',
           'Recent work earns the budget.', 'Budget review.', 'Reviewed.',
           CASE WHEN n<=28 THEN 1 ELSE 80 END, 1
         FROM sequences;
         INSERT INTO history_stretches (session_id, harness, stretch_index, first_sequence,
           last_sequence, first_message, last_message, members, input_tokens, input_fingerprint,
           created_at, p2, p4)
         VALUES ('incremental', 'test', 1, 1, 14, 1, 14, 14, 35000, 'stale-input', 1,
           'The first stretch kept the request prefix stable.', 'Kept the prefix stable.');",
    );
    if !valid {
        sql(&session, "UPDATE compartments SET importance = 95 WHERE sequence = 1");
    }
    session.load_summaries();
    if valid {
        let summaries = session.summary_rows().unwrap();
        let input = crate::summary::stretch::writer_input(&summaries[..14]);
        let fingerprint = crate::summary::stretch::fingerprint(&input);
        session.db.as_ref().unwrap().with_connection(|conn| {
            conn.execute("UPDATE history_stretches SET input_fingerprint = ?1", [fingerprint]).unwrap();
        });
    }
    session.fold_due = true;
    let ops = session.render_head(&settings);
    let view = session.seal_unchecked(ops);
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&view.applied()), &[]);
    let baseline = session.baseline.as_ref().unwrap();
    assert_eq!(baseline.printed_stretches.len(), usize::from(valid));
    assert!(!baseline.summary_items.is_empty());
    (session, settings)
}

fn append_delta(session: &mut Session, settings: &Settings) {
    sql(
        session,
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
           start_message_id, end_message_id, title, content, p1, importance, created_at)
         VALUES ('incremental', 'test', 145, 145, 145, 'm145', 'm145', 'New work',
           'Added the delta.', 'Added the delta.', 90, 1);",
    );
    session.load_summaries();
    let ops = session.render_flushed_head_for_test(settings);
    let view = session.seal(ops, &[]).unwrap();
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&view.applied()), &[]);
}

fn read_head(session: &mut Session) -> Value {
    let update = session.app_update();
    read::read(&session.app_materialize(), Some(&update.head)).unwrap()
}

fn history_section(outline: &Value, slot: usize) -> &Value {
    outline["messages"][slot]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|section| section["kind"] == "history")
        .unwrap()
}

#[test]
fn app_read_head_lists_the_printed_stretches_only_in_the_frozen_history() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = folded_session(dir.path());
    append_delta(&mut session, &settings);

    let outline = read_head(&mut session);
    let baseline = session.baseline.as_ref().unwrap();
    let saved = &baseline.printed_stretches[0];
    let history = history_section(&outline, 0);
    let items = history["items"].as_array().unwrap();
    assert_eq!(items[0], json!({
        "kind":"stretch", "stretch_index":1, "first_message":1, "last_message":14,
        "form":saved.level, "tokens":saved.tokens
    }));
    let summaries: Vec<_> = baseline
        .summary_items
        .iter()
        .filter(|item| item.compartment_id != "145")
        .collect();
    assert_eq!(json!(&items[1..]), json!(summaries));
    assert!(summaries.iter().all(|item| item.compartment_id.parse::<i64>().unwrap() > 14));
    let delta = &history_section(&outline, 1)["items"];
    assert_eq!(delta.as_array().unwrap().len(), 1);
    assert_eq!(delta[0]["compartment_id"], "145");
    assert!(delta[0].get("kind").is_none());

    assert!(baseline.m0.contains("## 1-14"));
}

#[test]
fn app_read_head_replays_its_attribution_after_text_writes_and_fingerprint_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = folded_session(dir.path());
    let old = read_head(&mut session);
    assert_eq!(history_section(&old, 0)["items"][0]["kind"], "stretch");

    sql(
        &session,
        "INSERT INTO history_stretches (session_id, harness, stretch_index, first_sequence,
           last_sequence, first_message, last_message, members, input_tokens, input_fingerprint,
           created_at, p2, p4)
         VALUES ('incremental', 'test', 2, 15, 28, 15, 28, 14, 35000, 'new-input', 2,
           'A newly written narrative.', 'New narrative.');",
    );
    assert_eq!(read_head(&mut session), old);

    sql(&session, "UPDATE compartments SET p2 = 'Corrected input' WHERE sequence = 1");

    let db = session.db.as_ref().unwrap();
    let harness = &session.key.harness;
    let id = &session.key.session;
    assert!(guard_history_stretch_fingerprints(db, harness, id).unwrap());
    assert!(history_stretches(db, harness, id).unwrap().is_empty());
    assert_eq!(read_head(&mut session), old);
}

#[test]
fn app_reads_do_not_attribute_a_stretch_with_stale_input() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = folded_session_with_validity(dir.path(), false);
    let outline = read_head(&mut session);
    let history = history_section(&outline, 0)["items"].as_array().unwrap();
    assert!(history.iter().all(|item| item["kind"] != "stretch"));
    assert!(history.iter().any(|item| item["compartment_id"] == "1"));
    assert!(!session.baseline.as_ref().unwrap().m0.contains("Kept the prefix stable"));
    let tokens = session.app_update().header.breakdown.to_value();
    assert!(tokens["items"].as_array().unwrap().iter().all(|item| item["item"] != "stretch"));
}

#[test]
fn app_read_breakdown_rebuilds_printed_stretch_items_when_the_view_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = folded_session(dir.path());
    let first = session.app_update().header;
    let applied = first.breakdown.to_value();
    let items = applied["items"].as_array().unwrap();
    let index = items.iter().position(|item| item["item"] == "user_profile").unwrap() + 1;
    let baseline = session.baseline.as_ref().unwrap();
    let saved = &baseline.printed_stretches[0];
    assert_eq!(items[index], json!({
        "item":"stretch", "stretch_index":1, "first_message":1, "last_message":14,
        "form":saved.level, "tokens":saved.tokens, "source":"counted"
    }));
    assert!(items.len() > index + 1);
    assert!(items[index + 1..].iter().all(|item| item["item"] == "summary"));

    // Change only the saved attribution, not the summary list or head bytes.
    let mut next = baseline.as_ref().clone();
    let tokens = saved.tokens + 7;
    Arc::make_mut(&mut next.printed_stretches)[0].tokens = tokens;
    assert!(next.summary_items.same(&baseline.summary_items));
    session.next_baseline = Some(Arc::new(next));
    let view = session.seal_unchecked(vec![]);
    session.accept(view.clone());
    let pending = session.app_update().header;
    assert_eq!(pending.breakdown.to_value(), applied);
    assert!(first.breakdown.shares_summaries(&pending.breakdown));

    session.settle_unconfirmed(Some(&view.applied()), &[]);
    let confirmed = session.app_update().header;
    let mut expected = applied;
    expected["items"][index]["tokens"] = json!(tokens);
    assert_eq!(confirmed.breakdown.to_value(), expected);
    assert!(Arc::ptr_eq(&confirmed, &session.app_update().header));
}

#[test]
fn ctx_search_can_return_a_summary_covered_by_a_printed_stretch() {
    let dir = tempfile::tempdir().unwrap();
    let (session, settings) = folded_session(dir.path());
    let vector = [1.0, 0.0];
    let db = session.db.as_ref().unwrap();
    let id: i64 = db.with_connection(|conn| {
        let id = conn.query_row(
            "SELECT id FROM compartments WHERE session_id='incremental' AND harness='test' AND sequence=8",
            [],
            |row| row.get(0),
        ).unwrap();
        conn.execute(
            "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path,
               harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
             VALUES (?1, 'incremental', 'project', 'test', 0, 8, 8, 'hash', 'model', 2, ?2, 1)",
            rusqlite::params![id, crate::embedding::encode(&vector)],
        ).unwrap();
        id
    });
    let empty = std::collections::BTreeMap::new();
    // Supply the query's embedding locally; the tool uses the same scope and retrieval.
    let mut scope = session.search_scope(&settings, &empty);
    scope.semantic = Some(crate::search::sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    });
    let input = json!({"query":"budget review","sources":["message"]});
    let answer = db.with_connection(|conn| crate::search::run(conn, &scope, &input)).unwrap();
    assert!(answer.contains(&format!("compartment_id={id} range=8-8")), "{answer}");
}

impl Session {
    pub(crate) fn app_sample_stretch_update() -> crate::app_read::Update {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = folded_session(dir.path());
        append_delta(&mut session, &settings);
        session.app_update()
    }
}
