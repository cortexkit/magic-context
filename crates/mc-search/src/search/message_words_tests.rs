use super::*;
use crate::context_db::ContextDb;
use crate::tool_timing::Stamps;
use rusqlite::params;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use serde_json::json;
use std::cell::Cell;

fn scope(seen: &BTreeMap<i64, String>) -> Scope<'_> {
    Scope {
        harness: "mock",
        session: "main",
        project: Some("garden"),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: 30,
        visible_messages: Some(messages::Visibility::from_whole([(5, "main5".to_owned())])),
        visible_summaries: vec![7],
        seen,
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    }
}

fn store() -> Connection {
    let conn = ContextDb::fresh_in_memory();
    for (chat, ordinal, text) in [
        ("main", 1, "How does hawthorn drainage work in drainage.rs?"),
        ("main", 2, "Hawthorn drainage outlet"),
        ("main", 3, "数据库 查询 记录"),
        ("main", 5, "Hawthorn drainage visible in the view"),
        ("main", 31, "Hawthorn drainage beyond the cutoff"),
        ("old", 2, "Hawthorn under its previous storage name"),
    ] {
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             VALUES(?1,?2,?1||?2,'user',?3)",
            params![chat, ordinal, crate::cjk::cjk_split(text).as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
             VALUES(?1,?2,?3,?4)",
            params![chat, ordinal, conn.last_insert_rowid(), 1_767_225_600_000_i64 + ordinal * 86_400_000],
        ).unwrap();
    }
    conn.execute_batch(
        "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         VALUES(41,'main','mock',7,1,1,'Visible Hawthorn','','Tier one already in the view',0),
               (42,'main','mock',8,2,2,'Hawthorn notes','','Hawthorn at the drainage outlet',0);",
    ).unwrap();
    crate::storage_name::set(&conn, ("mock", "renamed"), &StorageName::own("mock", "old")).unwrap();
    conn
}

thread_local! {
    static WORD_READS: Cell<usize> = const { Cell::new(0) };
}

fn count_word_reads(event: TraceEvent<'_>) {
    let TraceEvent::Stmt(_, sql) = event else {
        return;
    };
    if sql.contains("MATCH")
        && (sql.contains("message_history_fts") || sql.contains("compartments_fts"))
    {
        WORD_READS.set(WORD_READS.get() + 1);
    }
}

fn compare_replies(
    conn: &mut Connection,
    scope: &Scope,
    input: &Value,
    pool: Option<usize>,
    words: MessageWords,
    rereads: bool,
) -> String {
    let baseline = prepare(conn, &mut Default::default(), scope, input, pool).unwrap();
    WORD_READS.set(0);
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_word_reads))
        .unwrap();
    let ahead = prepare_stamped(
        conn,
        &mut Default::default(),
        scope,
        input,
        pool,
        Some(Box::new(|_| Some(words))),
        &mut Stamps::default(),
    )
    .unwrap();
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    assert_eq!(WORD_READS.get() > 0, rereads, "{input}");
    assert_eq!(ahead.candidates(), baseline.candidates(), "{input}");
    let render = |mut prepared: Prepared| {
        let scores: Vec<_> = (0..prepared.candidates().len()).map(|i| i as f64).collect();
        prepared.reorder(&scores);
        reply(scope, prepared)
    };
    let text = render(ahead);
    assert_eq!(text, render(baseline), "{input}");
    text
}

#[test]
fn reading_message_words_ahead_preserves_candidates_and_reply_bytes() {
    let mut conn = store();
    let seen = BTreeMap::new();
    let mut scope = scope(&seen);
    for (chat, query, from, expected) in [
        ("main", "how does hawthorn drainage work", None, "Hawthorn"),
        (
            "main",
            "where did we edit `drainage.rs`",
            None,
            "drainage.rs",
        ),
        ("main", "hawthorn", Some("2026-01-03"), "Hawthorn notes"),
        ("main", "数据库 查询", None, "数据库 查询 记录"),
        (
            "main",
            "hawthorn drainage",
            None,
            "1 raw-message match is visible",
        ),
        ("empty", "hawthorn", None, "No results"),
        ("renamed", "hawthorn", None, "previous storage name"),
    ] {
        scope.session = chat;
        let input = json!({"query":query,"sources":["message"],"from":from,"limit":3});
        for pool in [None, Some(rerank::POOL)] {
            let words = read_message_words(
                &conn,
                &mut Default::default(),
                &scope,
                &input,
                pool.is_some(),
                &mut Stamps::default(),
            )
            .unwrap();
            let answer = compare_replies(&mut conn, &scope, &input, pool, words, false);
            assert!(answer.contains(expected), "{input}: {answer}");
            assert_eq!(answer.starts_with("Found"), chat != "empty", "{answer}");
            assert!(!answer.contains("Visible Hawthorn"), "{answer}");
            assert!(!answer.contains("visible in the view"), "{answer}");
        }
    }
}

#[test]
fn words_from_another_depth_or_storage_name_are_read_again() {
    let mut conn = store();
    let seen = BTreeMap::new();
    let scope = scope(&seen);
    let input = json!({"query":"hawthorn drainage","sources":["message"],"limit":1});
    for (reranked, pool) in [(true, None), (false, Some(rerank::POOL))] {
        let words = read_message_words(
            &conn,
            &mut Default::default(),
            &scope,
            &input,
            reranked,
            &mut Stamps::default(),
        )
        .unwrap();
        compare_replies(&mut conn, &scope, &input, pool, words, true);
    }
    let words = read_message_words(
        &conn,
        &mut Default::default(),
        &scope,
        &input,
        false,
        &mut Stamps::default(),
    )
    .unwrap();
    crate::storage_name::set(&conn, ("mock", "moved"), &StorageName::own("mock", "main")).unwrap();
    let renamed = compare_replies(&mut conn, &scope, &input, None, words, true);
    assert!(!renamed.contains("drainage.rs"), "{renamed}");
}
