use std::collections::BTreeMap;

use rusqlite::Connection;
use serde_json::json;

use super::super::{prepare, rerank, Hit};
use super::*;
use crate::{
    context_db::ContextDb,
    summary::head::{SummaryItem, SummaryItems},
};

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
        visible_summaries: None,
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

    let shown = SummaryItems::new(vec![SummaryItem {
        compartment_id: "7".into(),
        tier: 1,
        tokens: 10,
    }]);
    scope.visible_summaries = Some(&shown);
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
    let items = SummaryItems::new(vec![
        SummaryItem {
            compartment_id: "7".into(),
            tier: 1,
            tokens: 10,
        },
        SummaryItem {
            compartment_id: "8".into(),
            tier: 5,
            tokens: 4,
        },
    ]);
    scope.visible_summaries = Some(&items);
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
                "[]",
                "main",
                30,
                None::<i64>,
                None::<i64>,
                25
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
}
