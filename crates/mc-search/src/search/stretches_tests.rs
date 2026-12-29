use std::collections::BTreeMap;

use rusqlite::{params, Connection};
use serde_json::json;

use crate::context_db::ContextDb;
use crate::search::{collect, parse, prepare, rerank, ChunkHit, Hit, Prepared, Scope};

use super::Stretches;

fn scope(seen: &BTreeMap<i64, String>) -> Scope<'_> {
    Scope {
        harness: "mock",
        session: "main",
        project: Some("garden"),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen,
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    }
}

fn fixture() -> Connection {
    let conn = ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
         VALUES ('main','mock',1,1,6,'Circuit changes','Checklist completed',0),
                ('main','mock',2,40,41,'First repair','Record of the repair',0),
                ('main','mock',3,80,81,'Second repair','Record of the repair',0);",
    ).unwrap();
    for ordinal in 1..=5 {
        message(&conn, ordinal, "lantern sweep");
        conn.execute(
            "INSERT INTO notes(id,content,session_id,anchor_ordinal,created_at,updated_at,harness)
                      VALUES(?1,'lantern sweep','main',?1,?2,0,'mock')",
            params![ordinal, 1_000],
        )
        .unwrap();
    }
    conn
}

fn message(conn: &Connection, ordinal: i64, body: &str) {
    conn.execute(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                  VALUES('main',?1,'m'||?1,'user',?2)",
        params![ordinal, body],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                  VALUES('main',?1,?2,?3)",
        params![ordinal, conn.last_insert_rowid(), ordinal * 1000],
    )
    .unwrap();
}

fn ids(prepared: &Prepared) -> Vec<String> {
    prepared.hits.iter().map(rerank::key).collect()
}

#[test]
fn all_five_notes_and_only_two_of_five_messages_are_kept_without_rescoring() {
    let conn = fixture();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"lantern sweep", "sources":["message", "note"], "limit":10});
    let request = parse(&input).unwrap();
    let unfiltered = collect(
        &conn,
        &mut Default::default(),
        &scope,
        &request,
        true,
        &mut Default::default(),
        Some(&mut Default::default()),
        None,
        &mut Default::default(),
        &|| false,
    )
    .unwrap();
    assert_eq!(unfiltered.len(), 10);
    let expected: Vec<_> = unfiltered
        .into_iter()
        .filter(|hit| {
            matches!(hit, Hit::Note(_))
                || matches!(hit, Hit::Message(message) if message.number <= 2)
        })
        .collect();
    let mut prepared = prepare(&conn, &mut Default::default(), &scope, &input, Some(10)).unwrap();
    assert_eq!(expected.len(), 7);
    assert_eq!(prepared.hits, expected);
    assert_eq!(
        prepared.pool.len(),
        10,
        "the reranker still scores the same candidates"
    );
    let expected: Vec<_> = prepared
        .pool
        .iter()
        .rev()
        .filter(|hit| {
            matches!(hit, Hit::Note(_))
                || matches!(hit, Hit::Message(message) if message.number >= 4)
        })
        .cloned()
        .collect();
    assert_eq!(expected.len(), 7);
    prepared.reorder(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0]);
    assert_eq!(prepared.hits, expected);
}

#[test]
fn messages_from_other_stretches_fill_the_places_freed_by_the_cap() {
    let conn = fixture();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    message(&conn, 40, "lantern sweep");
    message(&conn, 80, "lantern sweep");
    let input = json!({"query":"lantern sweep", "sources":["message"], "limit":4});
    let prepared = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
    assert_eq!(
        ids(&prepared),
        ["message:m1", "message:m2", "message:m40", "message:m80"]
    );
}

#[test]
fn a_full_busy_stretch_window_widens_to_fill_the_last_slot() {
    let conn = busy_stretch(25, 40);
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"lantern sweep", "sources":["message"], "limit":3});
    let mut prepared = prepare(&conn, &mut Default::default(), &scope, &input, Some(3)).unwrap();
    assert_eq!(ids(&prepared), ["message:m1", "message:m2", "message:m40"]);
    assert_eq!(prepared.candidates().len(), 3);
    assert_eq!(
        prepared.pool.iter().map(rerank::key).collect::<Vec<_>>(),
        ["message:m1", "message:m2", "message:m3"]
    );
    prepared.reorder(&[0.1, 0.3, 0.2]);
    assert_eq!(ids(&prepared), ["message:m2", "message:m3", "message:m40"]);
}

#[test]
fn two_wider_windows_are_enough_to_stop_looking_for_another_stretch() {
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"lantern sweep", "sources":["message"], "limit":3});
    let depth = parse(&input).unwrap().tier();
    for (busy, expected) in [(depth * 4, 3), (depth * 16, 2)] {
        let conn = busy_stretch(busy as i64, busy as i64 + 20);
        let result = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
        assert_eq!(result.results(), expected, "busy stretch size {busy}");
    }
}

fn busy_stretch(last: i64, next: i64) -> Connection {
    let conn = fixture();
    conn.execute(
        "DELETE FROM compartments WHERE session_id='main' AND sequence > 1",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE compartments SET end_message=?1 WHERE session_id='main' AND sequence=1",
        [last],
    )
    .unwrap();
    for ordinal in (6..=last).chain([next]) {
        message(&conn, ordinal, "lantern sweep");
    }
    conn
}

#[test]
fn quoted_messages_can_all_be_returned_from_one_stretch() {
    let conn = fixture();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"\"lantern sweep\"", "sources":["message"], "limit":5});
    let prepared = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
    assert_eq!(
        ids(&prepared),
        [
            "message:m1",
            "message:m2",
            "message:m3",
            "message:m4",
            "message:m5"
        ]
    );
}

#[test]
fn a_bounded_date_filter_inside_one_summary_can_return_all_five_messages() {
    let conn = fixture();
    message(&conn, 6, "Something unrelated");
    conn.execute_batch(
        "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at,dirty_floor_ordinal)
         VALUES('main','mock',6,0,0);",
    ).unwrap();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let mut input = json!({"query":"lantern sweep", "sources":["message"], "limit":5,
        "from":"1970-01-01T00:00:01Z", "to":"1970-01-01T00:00:06Z"});
    let search = |input: &serde_json::Value| {
        prepare(&conn, &mut Default::default(), &scope, input, None).unwrap()
    };
    assert_eq!(
        ids(&search(&input)),
        [
            "message:m1",
            "message:m2",
            "message:m3",
            "message:m4",
            "message:m5"
        ]
    );
    input.as_object_mut().unwrap().remove("to");
    assert_eq!(ids(&search(&input)), ["message:m1", "message:m2"]);
}

#[test]
fn uncovered_messages_less_than_twenty_apart_share_one_stretch() {
    let conn = ContextDb::fresh_in_memory();
    for ordinal in [1, 20, 39, 59, 79] {
        message(&conn, ordinal, "lantern sweep");
    }
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"lantern", "sources":["message"], "limit":5});
    let prepared = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
    assert_eq!(
        ids(&prepared),
        ["message:m1", "message:m20", "message:m59", "message:m79"]
    );
}

#[test]
fn a_message_window_shares_the_cap_but_the_summary_itself_does_not() {
    let conn = fixture();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"\"lantern sweep\"", "sources":["message"], "limit":5});
    let all = prepare(&conn, &mut Default::default(), &scope, &input, None).unwrap();
    let chunk = |message_window| {
        Hit::Chunk(ChunkHit {
            compartment_id: 1,
            title: "Circuit changes".into(),
            start: 1,
            end: 6,
            window: (1, 6),
            score: 0.8,
            match_type: "semantic",
            snippet: None,
            message_window,
        })
    };
    let input = json!({"query":"lantern sweep", "sources":["message"], "limit":5});
    let request = parse(&input).unwrap();
    let select = |first| {
        let hits: Vec<_> = std::iter::once(first).chain(all.hits.clone()).collect();
        Stretches::for_results(&conn, &scope, &request, &hits, &[]).select(hits, request.limit())
    };
    assert_eq!(
        select(chunk(false)),
        [chunk(false), all.hits[0].clone(), all.hits[1].clone()]
    );
    assert_eq!(select(chunk(true)), [chunk(true), all.hits[0].clone()]);
}
