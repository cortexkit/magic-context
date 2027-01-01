use std::collections::BTreeMap;

use rusqlite::Connection;
use serde_json::json;

use super::super::{prepare, rerank, Hit};
use super::*;
use crate::context_db::ContextDb;

#[test]
fn summary_words_find_three_names_without_leaking_a_chat_that_reuses_a_name() {
    let conn = ContextDb::fresh_in_memory();
    let keep = crate::context_migrations::summary_words_128::keep_key_on_rename();
    let add = |id, session: &str| {
        conn.execute(
            "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES(?1,?2,'mock',?1,0,0,'title','silverbark',0)",
            params![id, session],
        ).unwrap();
    };
    let switch = |from: &str, to: &str| {
        conn.execute(
            &format!("UPDATE compartments SET session_id=?2, {keep} WHERE session_id=?1 AND harness='mock'"),
            params![from, to],
        ).unwrap();
    };
    let seen = BTreeMap::new();
    let found = |session: &str, query: &str| {
        let scope = Scope {
            session,
            ..scope(&seen)
        };
        let mut ids: Vec<_> = search(&conn, &scope, None, query, None, 25)
            .hits
            .into_iter()
            .map(|hit| hit.compartment_id)
            .collect();
        ids.sort_unstable();
        ids
    };

    add(21, "first");
    switch("first", "second");
    add(22, "second");
    switch("second", "third");
    add(23, "third");
    add(24, "first");
    assert_eq!(found("third", "silverbark"), [21, 22, 23]);
    assert_eq!(found("first", "silverbark"), [24]);
    assert!(found("second", "silverbark").is_empty());

    conn.execute_batch("UPDATE compartments SET content='copperbark' WHERE id=21;")
        .unwrap();
    assert_eq!(found("third", "silverbark"), [22, 23]);
    assert_eq!(found("third", "copperbark"), [21]);
    conn.execute_batch("UPDATE compartments SET title='leadbark' WHERE id=21;")
        .unwrap();
    assert_eq!(found("third", "title"), [22, 23]);
    assert_eq!(found("third", "leadbark"), [21]);
    let pages = |token| {
        conn.query_row(
            "SELECT count(*) FROM compartments_fts_data WHERE instr(block, CAST(?1 AS BLOB))>0",
            [token],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert!(pages("copperbark") > 0);
    assert!(pages("leadbark") > 0);
    conn.execute_batch("DELETE FROM compartments WHERE id=21;")
        .unwrap();
    assert!(found("third", "copperbark").is_empty());
    assert!(found("third", "leadbark").is_empty());
    assert_eq!(pages("copperbark"), 0);
    assert_eq!(pages("leadbark"), 0);
    conn.execute_batch("INSERT INTO compartments_fts(compartments_fts) VALUES('integrity-check')")
        .unwrap();
}

fn scope(seen: &BTreeMap<i64, String>) -> Scope<'_> {
    Scope {
        harness: "mock",
        session: "main",
        project: Some("project"),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: 30,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen,
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    }
}

fn message(conn: &Connection, ordinal: i64, text: &str) {
    conn.execute(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                  VALUES('main',?1,'m'||?1,'user',?2)",
        params![ordinal, text],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                  VALUES('main',?1,?2,?3)",
        params![ordinal, conn.last_insert_rowid(), 1000 * ordinal],
    )
    .unwrap();
}

#[test]
fn word_only_summary_absorbs_message_hits_and_reranks_its_own_text() {
    let conn = ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         VALUES(41,'main','mock',7,1,9,'Botany notes','shorter incorrect passage',
           'Hawthorn roots need drainage. This sentence is from the summary.',0);",
    ).unwrap();
    message(&conn, 1, "First message of the range, not a match.");
    message(&conn, 5, "Raw hawthorn transcript excerpt.");
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let mut coverage = Default::default();
    let reply = prepare(
        &conn,
        &mut coverage,
        &scope,
        &json!({"query":"hawthorn", "sources":["message"]}),
        Some(rerank::POOL),
    )
    .unwrap();
    assert_eq!(
        reply.hits.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:41"]
    );
    assert_eq!(
        reply.pool.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:41"]
    );
    assert_eq!(reply.candidates(), ["compartment 41 main @1-9\nBotany notes\nHawthorn roots need drainage. This sentence is from the summary."]);
    let message_only = prepare(
        &conn,
        &mut coverage,
        &scope,
        &json!({"query":"transcript", "sources":["message"]}),
        Some(rerank::POOL),
    )
    .unwrap();
    assert!(matches!(message_only.pool.as_slice(), [Hit::Message(_)]));
    assert!(message_only.candidates()[0].contains("Raw hawthorn transcript excerpt."));

    scope.visible_summaries = vec![7];
    let raw_still_found = prepare(
        &conn,
        &mut coverage,
        &scope,
        &json!({"query":"hawthorn", "sources":["message"]}),
        Some(rerank::POOL),
    )
    .unwrap();
    assert!(matches!(raw_still_found.pool.as_slice(), [Hit::Message(_)]));
}

#[test]
fn summary_words_use_current_chat_scope_cutoff_dates_and_rendered_tier() {
    let conn = ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,p2,created_at) VALUES
          (41,'main','mock',7,1,2,'Title','commonword in a flat summary',NULL,NULL,0),
          (42,'main','mock',8,3,4,'Title','',NULL,'commonword in a shorter tier',0),
          (43,'main','pi',9,1,2,'Title','','commonword in a different harness',NULL,0),
          (44,'other','mock',7,1,2,'Title','','commonword in a different chat',NULL,0),
          (45,'main','mock',10,31,34,'Title','','commonword beyond cutoff',NULL,0);",
    ).unwrap();
    for ordinal in 1..=4 {
        message(&conn, ordinal, "Different transcript text.");
    }
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let name = crate::storage_name::storage_of(&conn, scope.harness, scope.session)
        .unwrap()
        .unwrap();
    let ids = |scope: &Scope, dates| {
        let mut ids: Vec<_> = search(&conn, scope, Some(&name), "commonword", dates, 25)
            .hits
            .into_iter()
            .map(|hit| hit.compartment_id)
            .collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(ids(&scope, None), [41, 42]);
    assert_eq!(
        ids(
            &scope,
            Some(DateRange {
                from: 3400,
                to: 3800
            })
        ),
        [42]
    );
    scope.visible_summaries = vec![7];
    assert_eq!(ids(&scope, None), [42]);
    let reply = prepare(
        &conn,
        &mut Default::default(),
        &scope,
        &json!({"query":"commonword", "sources":["note"]}),
        Some(rerank::POOL),
    )
    .unwrap();
    assert!(reply.hits.is_empty() && reply.pool.is_empty());
    // A quick session's history is no search source, by meaning or by words.
    conn.execute(
        "INSERT INTO session_meta(harness,session_id,is_subagent) VALUES ('mock','main',?1)",
        [crate::preset::HistorySource::CleanSlate.column_value()],
    )
    .unwrap();
    assert!(ids(&scope, None).is_empty());
}

/// Two summaries match by their words, the first one better. Messages match
/// only in the second one's range.
fn two_summaries(messages: &[i64]) -> Connection {
    let conn = ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at) VALUES
          (41,'main','mock',7,1,9,'Hawthorn','','Hawthorn hawthorn hawthorn.',0),
          (42,'main','mock',8,10,19,'Garden','','A long note about beds, paths and water, with one hawthorn in it.',0);",
    )
    .unwrap();
    for &ordinal in messages {
        message(&conn, ordinal, "Raw hawthorn line.");
    }
    conn
}

#[test]
fn the_visible_best_summary_is_named_first_without_changing_real_rank_or_scores() {
    let conn = two_summaries(&[]);
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         VALUES(43,'main','mock',9,20,29,'Hawthorn','',
                'Hawthorn hawthorn hawthorn hawthorn hawthorn hawthorn hawthorn hawthorn hawthorn hawthorn',0);",
    ).unwrap();
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let input = json!({"query":"hawthorn", "sources":["message"], "limit":2});
    let search =
        |scope: &Scope| prepare(&conn, &mut Default::default(), scope, &input, Some(10)).unwrap();
    let unfiltered = search(&scope);
    assert_eq!(rerank::key(&unfiltered.hits[0]), "compartment:43");
    scope.cutoff = 19;
    let control = search(&scope);
    scope.cutoff = 30;
    scope.visible_summaries = vec![9];
    let mut visible = search(&scope);
    assert_eq!(visible.hits, control.hits);
    assert_eq!(visible.pool, control.pool);
    assert_eq!(visible.candidates(), control.candidates());
    visible.reorder(&[0.1, 0.9]);
    let reply = super::super::reply(&scope, visible);
    assert!(!reply.contains("compartment_id=43"), "{reply}");
    assert!(reply.starts_with("Found 2 results for \"hawthorn\":\n\nAlready in your history above: 20-29 \"Hawthorn\"; ctx_expand(start=20, end=29) opens the messages behind it.\n\n[1] [message]"), "{reply}");
}

#[test]
fn a_match_in_the_visible_history_alone_is_named_before_any_remark() {
    use mc_db::search_gaps::{self, Gap, Reason};

    let conn = two_summaries(&[]);
    let lost = Gap {
        first: 25,
        through: 25,
        reason: Reason::Missing,
    };
    search_gaps::append(&conn, "main", lost).unwrap();
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    scope.visible_summaries = vec![7, 8];
    let input = json!({"query":"hawthorn", "sources":["message"]});
    let found = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
    let reply = super::super::reply(&scope, found);
    assert!(
        reply.starts_with("No hidden results found for \"hawthorn\".\n\nAlready in your history above: 1-9 \"Hawthorn\""),
        "{reply}"
    );
    assert!(
        reply.contains("can't be searched on this computer"),
        "{reply}"
    );
}

#[test]
fn a_visible_tenth_summary_does_not_get_a_notice_or_displace_any_real_hit() {
    let conn = ContextDb::fresh_in_memory();
    for sequence in 1..=11 {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES('main','mock',?1,?1,?1,'Hawthorn','Hawthorn',0)", [sequence],
        ).unwrap();
    }
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let input = json!({"query":"hawthorn", "sources":["message"], "limit":10});
    let search =
        |scope: &Scope| prepare(&conn, &mut Default::default(), scope, &input, None).unwrap();
    assert_eq!(rerank::key(&search(&scope).hits[9]), "compartment:10");
    scope.visible_summaries = vec![10];
    let prepared = search(&scope);
    assert_eq!(prepared.hits.len(), 10);
    assert_eq!(rerank::key(&prepared.hits[9]), "compartment:11");
    let reply = super::super::reply(&scope, prepared);
    assert!(!reply.contains("Already in your history above:"), "{reply}");
}

#[test]
fn summaries_in_view_take_no_place_from_the_ones_that_are_not() {
    let conn = ContextDb::fresh_in_memory();
    for sequence in 1..=5 {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
             VALUES('main','mock',?1,?1,?1,'Hawthorn','Hawthorn',0)", [sequence],
        ).unwrap();
    }
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    scope.visible_summaries = vec![1, 2, 3];
    // The three best matches are in view, one more than the lane may return.
    let ranks = search(&conn, &scope, None, "hawthorn", None, 2);
    let found: Vec<_> = ranks.hits.iter().map(|hit| hit.start).collect();
    assert_eq!(found, [4, 5]);
}

#[test]
fn no_summary_notice_when_its_unseen_raw_message_is_returned() {
    let conn = two_summaries(&[5]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    scope.visible_summaries = vec![7];
    let prepared = prepare(
        &conn,
        &mut Default::default(),
        &scope,
        &json!({"query":"hawthorn", "sources":["message"]}),
        None,
    )
    .unwrap();
    assert_eq!(prepared.diagnostics.visible_history[0].compartment_id, 41);
    let reply = super::super::reply(&scope, prepared);
    assert!(reply.contains("Raw hawthorn line."), "{reply}");
    assert!(!reply.contains("Already in your history above:"), "{reply}");
}

#[test]
fn the_visible_semantic_match_is_named_in_the_tool_but_absent_from_the_automatic_hint() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    scope.visible_summaries = vec![7];
    for (id, vector) in [(41, [1.0, 0.0]), (42, [0.8, 0.6])] {
        conn.execute("INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
                      SELECT id, session_id, 'project', harness, ?2, start_message, end_message, 'hash', 'model', 2, ?3, 1 FROM compartments WHERE id=?1",
            params![id, crate::chunk_embedding::SUMMARY_WINDOW as i64, crate::embedding::encode(&vector)]).unwrap();
    }
    scope.semantic = Some(super::super::sources::Semantic {
        vector: &[1.0, 0.0],
        model_id: "model",
        chunk_model_id: "model",
    });
    let query = "planting schedule";
    let explicit = prepare(
        &conn,
        &mut Default::default(),
        &scope,
        &json!({"query":query,"sources":["message"]}),
        None,
    )
    .unwrap();
    assert_eq!(
        explicit.hits.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:42"]
    );
    let reply = super::super::reply(&scope, explicit);
    assert!(
        reply.contains("Already in your history above: 1-9 \"Hawthorn\""),
        "{reply}"
    );
    let hits = super::super::auto_hits(&conn, &mut Default::default(), &scope, query);
    assert_eq!(
        hits.iter()
            .map(|(hit, _)| rerank::key(hit))
            .collect::<Vec<_>>(),
        ["compartment:42"]
    );
    let hint = super::super::build_hint(hits, 0.1, query, 0).unwrap();
    assert!(
        hint.contains("Garden")
            && !hint.contains("Hawthorn")
            && !hint.contains("Already in your history above:"),
        "{hint}"
    );
}

fn found(conn: &Connection) -> Vec<String> {
    let seen = BTreeMap::new();
    let input = json!({"query":"hawthorn", "sources":["message"]});
    prepare(conn, &mut Default::default(), &scope(&seen), &input, None)
        .unwrap()
        .hits
        .iter()
        .map(rerank::key)
        .collect()
}

#[test]
fn dated_search_uses_only_timed_messages_inside_each_summary() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    // Neither summary has a timed boundary. Only the first has any timed
    // messages; the next summary cannot borrow their day.
    message(&conn, 4, "Interior message with other words.");
    message(&conn, 5, "Another interior message.");
    conn.execute(
        "UPDATE message_fts_rowid_map SET message_time_ms = 86401000 WHERE message_ordinal = 5",
        [],
    )
    .unwrap();
    let search = |scope: &Scope, query| {
        prepare(&conn, &mut Default::default(), scope, &query, None)
            .unwrap()
            .hits
            .iter()
            .map(rerank::key)
            .collect::<Vec<_>>()
    };
    let mut query = json!({"query":"hawthorn", "sources":["message"]});
    assert_eq!(
        search(&scope, query.clone()),
        ["compartment:41", "compartment:42"]
    );
    query["from"] = json!("1970-01-02");
    query["to"] = json!("1970-01-02");
    assert_eq!(search(&scope, query.clone()), ["compartment:41"]);

    let vector = [1.0_f32, 0.0];
    conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
         VALUES(41,'main','project','mock',0,1,9,'first','model',2,?1,1),
               (42,'main','project','mock',0,10,19,'second','model',2,?1,1)",
        [crate::embedding::encode(&vector)],
    ).unwrap();
    scope.semantic = Some(super::super::sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    });
    query["query"] = json!("unmatched");
    assert_eq!(search(&scope, query), ["compartment:41"]);
}

#[test]
fn summary_dates_ignore_timed_rows_from_outside_the_storage_harness() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let storage = StorageName::own("previous", "main");
    message(
        &conn,
        5,
        "Inside the range, but stored by a different harness.",
    );
    conn.execute("INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,normalized_content_hash,role,harness,updated_at)
      VALUES('main','m5',5,'d','h','user','mock',0)", []).unwrap();
    let dates = Some(DateRange {
        from: 4500,
        to: 5500,
    });
    assert!(search(&conn, &scope, Some(&storage), "hawthorn", dates, 10)
        .hits
        .is_empty());
    conn.execute(
        "UPDATE message_history_source SET harness='previous' WHERE session_id='main'",
        [],
    )
    .unwrap();
    let own = search(&conn, &scope, Some(&storage), "hawthorn", dates, 10);
    assert_eq!(
        own.hits
            .iter()
            .map(|hit| hit.compartment_id)
            .collect::<Vec<_>>(),
        [41]
    );
}

#[test]
fn search_does_not_hide_an_indexed_message_at_a_reused_ordinal() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    message(&conn, 25, "Wisteria words in the stored message.");
    let query = json!({"query":"wisteria", "sources":["message"]});
    let search = |scope: &Scope| {
        let prepared = prepare(&conn, &mut Default::default(), scope, &query, None).unwrap();
        super::super::render_reply(None, scope, prepared, "")
    };
    scope.visible_messages = Some(super::super::messages::Visibility::from_whole([(
        25,
        "new-id".into(),
    )]));
    let not_the_same = search(&scope);
    assert!(
        not_the_same.contains("ordinal=25") && !not_the_same.contains("already in your context"),
        "{not_the_same}"
    );
    scope.visible_messages = Some(super::super::messages::Visibility::from_whole([(
        25,
        "m25".into(),
    )]));
    let same = search(&scope);
    assert!(
        !same.contains("ordinal=25")
            && same.contains("1 raw-message match is visible in the applied view"),
        "{same}"
    );
}

#[test]
fn meaning_search_only_ranks_summaries_of_the_requested_harness() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let vector = [1.0_f32, 0.0];
    conn.execute("INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
      VALUES(41,'main','project','mock',0,1,9,'hash','model',2,?1,1)", [crate::embedding::encode(&vector)]).unwrap();
    scope.semantic = Some(super::super::sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    });
    let query = json!({"query":"unmatched", "sources":["message"]});
    let search =
        |scope: &Scope| prepare(&conn, &mut Default::default(), scope, &query, Some(10)).unwrap();
    assert_eq!(
        search(&scope)
            .hits
            .iter()
            .map(rerank::key)
            .collect::<Vec<_>>(),
        ["compartment:41"]
    );
    scope.harness = "pi";
    let reply = search(&scope);
    assert!(reply.hits.is_empty() && reply.candidates().is_empty());

    conn.execute(
        "UPDATE compartment_chunk_embeddings SET harness='pi' WHERE compartment_id=41",
        [],
    )
    .unwrap();
    // The embedding now claims pi, but its summary does not.
    assert!(search(&scope).hits.is_empty());
    scope.harness = "mock";
    // A summary in the right harness does not admit a foreign embedding.
    assert!(search(&scope).hits.is_empty());

    conn.execute(
        "UPDATE compartment_chunk_embeddings SET harness='mock' WHERE compartment_id=41",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE compartments SET session_id='elsewhere' WHERE id=41",
        [],
    )
    .unwrap();
    assert!(
        search(&scope).hits.is_empty(),
        "the summary must belong to this chat too"
    );
}

#[test]
fn a_partial_message_matching_on_both_sides_is_not_counted_as_already_visible() {
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };

    let conn = ContextDb::fresh_in_memory();
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    let hidden = "Wisteria roots need dry soil.";
    let shown = "Wisteria flowers hang from the trellis.";
    message(&conn, 1, &format!("{hidden} / {shown}"));
    let words = |id, text: &str| Part::new(id, PartBody::Text { text: text.into() });
    let entry = Entry::new(
        1,
        "m1",
        Role::User,
        1000,
        vec![words("hidden", hidden), words("shown", shown)],
    );
    let mut visibility = super::super::messages::Visibility::default();
    visibility.record(&entry, |part| part.id == "hidden");
    scope.visible_messages = Some(visibility);
    let search = |query| {
        let input = json!({"query":query,"sources":["message"]});
        let prepared = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
        super::super::render_reply(None, &scope, prepared, "")
    };

    let both = search("wisteria");
    assert!(both.contains(hidden) && !both.contains(shown), "{both}");
    assert!(!both.contains("already in your context"), "{both}");
    let visible_only = search("trellis");
    assert!(
        visible_only.contains("1 raw-message match is visible")
            && !visible_only.contains("ordinal=1"),
        "{visible_only}"
    );
}

#[test]
fn a_summary_vector_cannot_send_an_ambiguous_chat_index_to_the_reranker() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    message(
        &conn,
        5,
        "Foreign transcript words not present in the summary.",
    );
    let vector = [1.0_f32, 0.0];
    conn.execute("INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
      VALUES(41,'main','project','mock',0,1,9,'hash','model',2,?1,1)", [crate::embedding::encode(&vector)]).unwrap();
    scope.semantic = Some(super::super::sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    });
    let search = || {
        prepare(
            &conn,
            &mut Default::default(),
            &scope,
            &json!({"query":"unmatched", "sources":["message"]}),
            Some(rerank::POOL),
        )
        .unwrap()
    };
    let owned = search();
    assert_eq!(owned.candidates().len(), 1);
    assert!(owned.candidates()[0].contains("Foreign transcript words"));

    conn.execute("INSERT INTO message_history_index
      (session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at) VALUES('main','pi',5,0,0)", []).unwrap();
    let ambiguous = search();
    assert_eq!(
        ambiguous.hits.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:41"]
    );
    assert!(
        ambiguous
            .candidates()
            .iter()
            .all(|text| !text.contains("Foreign transcript words")),
        "{:?}",
        ambiguous.candidates()
    );
}

#[test]
fn a_visible_summary_cannot_take_a_meaning_search_slot_but_its_raw_passage_can() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    scope.visible_summaries = vec![7];
    let vector = [1.0_f32, 0.0];
    let insert = |window: i64| {
        conn.execute("INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
          VALUES(41,'main','project','mock',?2,1,9,'hash','model',2,?1,1)",
          params![crate::embedding::encode(&vector), window]).unwrap();
    };
    insert(crate::chunk_embedding::SUMMARY_WINDOW as i64);
    scope.semantic = Some(super::super::sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    });
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };
    message(&conn, 4, "Unseen wisteria. Visible rhododendron.");
    message(&conn, 5, "Visible magnolia.");
    let words = |id, text: &str| Part::new(id, PartBody::Text { text: text.into() });
    let entry = Entry::new(
        4,
        "m4",
        Role::User,
        4000,
        vec![
            words("hidden", "Unseen wisteria."),
            words("shown", "Visible rhododendron."),
        ],
    );
    let mut visibility = super::super::messages::Visibility::from_whole([(5, "m5".into())]);
    // A message whose only other part was never sent is seen as a whole.
    let mut never_sent = words("never-sent", "A failed fragment.");
    never_sent.omitted = true;
    let parts = vec![words("shown", "Visible magnolia."), never_sent];
    visibility.record(&Entry::new(6, "m6", Role::User, 6000, parts), |_| false);
    assert_eq!(visibility.whole.get(&6).map(String::as_str), Some("m6"));
    visibility.record(&entry, |part| part.id != "shown");
    scope.visible_messages = Some(visibility);
    let search = |query| prepare(&conn, &mut Default::default(), &scope, &query, Some(10)).unwrap();
    let result = search(json!({"query":"hawthorn", "sources":["message"], "limit":1}));
    assert_eq!(
        result.hits.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:42"]
    );
    assert_eq!(
        result.pool.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:42"]
    );

    insert(0);
    let raw = search(json!({"query":"unmatched", "sources":["message"]}));
    assert_eq!(
        raw.hits.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:41"]
    );
    let passage = &raw.candidates()[0];
    assert!(passage.contains("Unseen wisteria."), "{passage}");
    assert!(
        !passage.contains("Visible rhododendron.") && !passage.contains("Visible magnolia."),
        "{passage}"
    );
}

#[test]
fn history_is_ranked_by_words_and_messages_together() {
    assert_eq!(
        found(&two_summaries(&[])),
        ["compartment:41", "compartment:42"]
    );
    // The best message hit lifts the second summary over the first, although
    // the first one's own words score higher.
    assert_eq!(
        found(&two_summaries(&[12])),
        ["compartment:42", "compartment:41"]
    );
}

/// However many messages of one summary match, they lift it once: a long
/// stretch would otherwise win by its length.
#[test]
fn many_messages_of_one_summary_lift_it_once() {
    let conn = two_summaries(&[3, 11, 12, 13, 14, 15]);
    let seen = BTreeMap::new();
    let name = crate::storage_name::storage_of(&conn, "mock", "main").unwrap();
    let words = search(&conn, &scope(&seen), name.as_ref(), "hawthorn", None, 25);
    let messages = [3, 11, 12, 13, 14, 15]
        .into_iter()
        .enumerate()
        .map(|(rank, number)| super::super::MessageHit {
            number,
            message_id: format!("m{number}"),
            role: "user".into(),
            content: "Raw hawthorn line.".into(),
            score: 1.0 - rank as f64 / 10.0,
        })
        .collect();
    let ranked = super::super::fuse_history(messages, &words.hits, Vec::new(), 10);
    assert_eq!(
        ranked.iter().map(rerank::key).collect::<Vec<_>>(),
        ["compartment:41", "compartment:42"]
    );
}

/// The hint that Magic Context adds by itself comes from the messages and the
/// meaning, as before. A word in a summary alone would add one too often.
#[test]
fn the_automatic_hint_does_not_read_the_words_of_summaries() {
    let conn = two_summaries(&[]);
    let seen = BTreeMap::new();
    let hits = super::super::auto_hits_until(
        &conn,
        &mut Default::default(),
        &scope(&seen),
        "hawthorn",
        &|| false,
    )
    .unwrap();
    assert!(hits.is_empty(), "{} hits", hits.len());
}

#[test]
fn summary_query_drives_from_fts_to_compartment_primary_key() {
    let conn = ContextDb::fresh_in_memory();
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", statement()))
        .unwrap()
        .query_map(
            params![
                "mock",
                "main",
                "commonword",
                25,
                "main",
                30,
                1000,
                9000,
                "mock",
            ],
            |row| row.get(3),
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    eprintln!("summary word query: {plan:?}");
    assert!(plan
        .iter()
        .any(|line| line.contains("compartments_fts VIRTUAL TABLE INDEX")));
    assert!(plan
        .iter()
        .any(|line| line.contains("SEARCH c USING INTEGER PRIMARY KEY")));
    assert!(!plan.iter().any(|line| line.starts_with("SCAN c ")));
    assert_eq!(
        plan.iter()
            .filter(|line| line.contains("SEARCH map USING")
                && line.contains("session_id=? AND message_ordinal>? AND message_ordinal<?"))
            .count(),
        2,
        "both date bounds must seek within the indexed summary range: {plan:?}"
    );
}

/// The title alone doesn't tell an agent whether the summary holds the answer.
#[test]
fn a_summary_found_by_its_words_shows_the_passage_that_holds_them() {
    let conn = ContextDb::fresh_in_memory();
    let filler = "The team went through ordinary garden work that day. ".repeat(30);
    conn.execute(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         VALUES(51,'main','mock',7,1,9,'Botany notes','',?1,0)",
        [format!("{filler}The hawthorn cuttings were rooted with a willow extract. {filler}")],
    )
    .unwrap();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    for pool in [None, Some(rerank::POOL)] {
        let mut found = prepare(
            &conn,
            &mut Default::default(),
            &scope,
            &json!({"query":"how were the hawthorn cuttings rooted", "sources":["message"]}),
            pool,
        )
        .unwrap();
        if pool.is_some() {
            found.reorder(&[0.9]);
        }
        let answer = super::super::reply(&scope, found);
        assert!(
            answer.contains("title=Botany notes\nSnippet: …"),
            "{answer}"
        );
        assert!(answer.contains("rooted with a willow extract"), "{answer}");
        assert!(answer.len() < 1_000, "{answer}");
    }
}

#[test]
fn passages_are_added_only_where_no_message_speaks_and_the_text_is_readable() {
    let conn = ContextDb::fresh_in_memory();
    let long = "Roots need drainage. ".repeat(60);
    for (id, session, text) in [
        (61, "main", long.as_str()),
        (62, "other", "Another chat's text."),
        (63, "main", ""),
    ] {
        conn.execute(
            "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
             VALUES(?1,?2,'mock',?1,1,9,'Title','',?3,0)",
            params![id, session, text],
        )
        .unwrap();
    }
    let hit = |id, snippet: Option<&str>| {
        Hit::Chunk(ChunkHit {
            compartment_id: id,
            title: "Title".into(),
            start: 1,
            end: 9,
            window: (1, 9),
            message_window: false,
            score: 0.5,
            match_type: "semantic",
            snippet: snippet.map(str::to_owned),
        })
    };
    let mut hits = [
        hit(61, None),
        hit(61, Some("A message's own words.")),
        hit(62, None),
        hit(63, None),
    ];
    add_passages(&conn, "main", "nothing in common", &mut hits);
    let snippets: Vec<_> = hits
        .iter()
        .map(|hit| match hit {
            Hit::Chunk(chunk) => chunk.snippet.as_deref(),
            _ => unreachable!(),
        })
        .collect();
    let start = snippets[0].expect("found by meaning alone: the start of its text");
    assert!(start.starts_with("Roots need drainage.") && start.ends_with('…'));
    // One less when the cut falls on a space.
    assert!((PASSAGE_LIMIT - 1..=PASSAGE_LIMIT).contains(&text::utf16_len(start)));
    assert_eq!(snippets[1], Some("A message's own words."));
    assert_eq!(snippets[2..], [None, None]);
}
