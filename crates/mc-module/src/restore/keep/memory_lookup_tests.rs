use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use super::*;

fn stores() -> Connection {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch(
        "ATTACH DATABASE ':memory:' AS import_source;
         CREATE TABLE import_source.memories AS SELECT * FROM main.memories WHERE 0;",
    )
    .unwrap();
    conn.execute(
        "CREATE UNIQUE INDEX import_source.test_id ON memories(id)",
        [],
    )
    .unwrap();
    conn
}

#[test]
fn duplicate_lookup_work_per_miss_does_not_grow_with_the_project() {
    let mut conn = stores();
    conn.execute_batch(
        "INSERT INTO import_source.memories (id, level, owner_id, category, content, normalized_hash)
         VALUES (1,'project','project','swe:architecture','new','new');",
    )
    .unwrap();
    let mut samples = Vec::new();
    for (from, to) in [(1, 1000), (1001, 2000)] {
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM n WHERE i<?2)
             INSERT INTO main.memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                 importance,first_seen_at,created_at,updated_at,last_seen_at)
             SELECT i,'project','project','swe:architecture','ARCHITECTURE','fact '||i,'hash '||i,65,1,2,3,4 FROM n",
            [from, to],
        ).unwrap();
        let lookup = Lookup::load(&conn).unwrap();
        let steps = Arc::new(AtomicU64::new(0));
        let counter = steps.clone();
        conn.progress_handler(
            100,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        for _ in 0..100 {
            assert_eq!(lookup.existing(&conn, 1).unwrap(), None);
        }
        conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        samples.push(steps.load(Ordering::Relaxed));
    }
    assert!(samples[0] > 0, "SQLite steps were not counted");
    assert!(
        samples[1] <= samples[0] + 1,
        "SQLite step samples: {samples:?}"
    );
}

#[test]
fn an_unreadable_hash_candidate_is_not_a_match() {
    let conn = stores();
    conn.execute_batch(
        "INSERT INTO main.memories(id,level,owner_id,category,origin_category,content,normalized_hash,
             first_seen_at,created_at,updated_at,last_seen_at,status)
         VALUES (1,'project','project','swe:architecture','ARCHITECTURE',CAST(x'ff' AS TEXT),'normal',1,1,1,1,'active');
         INSERT INTO import_source.memories(id,level,owner_id,category,content,normalized_hash)
         VALUES (2,'project','project','swe:architecture','Readable text','normal');",
    ).unwrap();
    assert_eq!(
        Lookup::load(&conn).unwrap().existing(&conn, 2).unwrap(),
        None
    );
}

#[test]
fn duplicate_lookup_prefers_live_exact_text_and_sees_new_copies() {
    let conn = stores();
    conn.execute_batch(
        "INSERT INTO main.memories(id,level,owner_id,category,origin_category,content,normalized_hash,
             first_seen_at,created_at,updated_at,last_seen_at,status) VALUES
             (1,'project','unrelated','swe:architecture','ARCHITECTURE','Same text','normal',1,1,1,1,'active'),
             (2,'workspace','project','swe:architecture','ARCHITECTURE','Same text','normal',1,1,1,1,'active'),
             (3,'project','project','swe:constraint','CONSTRAINTS','Same text','normal',1,1,1,1,'active'),
             (4,'project','project','swe:architecture','ARCHITECTURE','Same text','archived',1,1,1,1,'archived'),
             (5,'project','project','swe:architecture','ARCHITECTURE','Same  text','normal',1,1,1,1,'active'),
             (6,'project','project','swe:architecture','ARCHITECTURE','Same text','older hash',1,1,1,1,'active');
         INSERT INTO import_source.memories (id, level, owner_id, category, content, normalized_hash) VALUES
             (10,'project','project','swe:architecture','Same text','normal'),
             (11,'project','project','swe:architecture','same text','normal'),
             (12,'project','project','swe:architecture','New text','new');",
    ).unwrap();
    let mut lookup = Lookup::load(&conn).unwrap();
    assert_eq!(lookup.existing(&conn, 10).unwrap(), Some(6));
    assert_eq!(lookup.existing(&conn, 11).unwrap(), Some(5));
    assert_eq!(lookup.existing(&conn, 12).unwrap(), None);
    conn.execute_batch(
        "INSERT INTO main.memories(id,level,owner_id,category,origin_category,content,normalized_hash,
             first_seen_at,created_at,updated_at,last_seen_at) VALUES
             (7,'project','project','swe:architecture','ARCHITECTURE','New text','different hash',1,1,1,1);",
    ).unwrap();
    lookup.add(&conn, 7).unwrap();
    assert_eq!(lookup.existing(&conn, 12).unwrap(), Some(7));
}
