//! Deleting one session's rows from `context.db`.

use std::collections::BTreeMap;

use rusqlite::{params, Connection};

use super::fixture_tests::everything;
use super::fixture_tests::{dump, seed_session, session_tables, store, GONE, HARNESS, OTHER};
use crate::retire::delete::{delete_session, interrupt};
use crate::retire::tables::{Scope, DELETED};

/// Seed the session to retire and another one, three rows each.
fn seeded(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    // As a store that lived through the first plugin versions: the chat's
    // rows of their leftover tables are seeded and go too.
    super::fixture_tests::add_legacy_tables(&conn);
    let refused = seed_session(&conn, GONE, HARNESS, 3);
    let refused_other = seed_session(&conn, OTHER, HARNESS, 3);
    assert!(refused.is_empty(), "{refused:#?}");
    assert!(refused_other.is_empty(), "{refused_other:#?}");
    conn
}

fn mentions(row: &str, session: &str) -> bool {
    row.contains(session)
}

/// Rows that are not the retired session's, by table.
fn others(all: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<String>> {
    all.iter()
        .map(|(table, rows)| {
            (
                table.clone(),
                rows.iter()
                    .filter(|row| !mentions(row, GONE))
                    .cloned()
                    .collect(),
            )
        })
        .collect()
}

/// Tables whose rows the comparison by text can't attribute: the replica's
/// outbox for deleted observations, the classification items whose excerpt
/// is cleared, the links between facts and blocks, and deletion generations
/// that name a project instead of a session (each is checked separately).
const WRITTEN_BY_THE_DELETE: &[&str] = &[
    "replica_outbox",
    "replica_ids",
    "memory_classification_items",
    "memory_fact_block_links",
    "compartments_fts",
    "side_chat_deletion_generations",
];

fn summary_postings(conn: &Connection, session: &str, harness: &str) -> Vec<i64> {
    let scope = crate::context_migrations::summary_search_123::SCOPE
        .replace("%h", "?1")
        .replace("%s", "?2");
    conn.prepare(&format!(
        "SELECT rowid FROM compartments_fts WHERE compartments_fts MATCH ('chat : ' || {scope}) ORDER BY rowid"
    ))
    .unwrap()
    .query_map([harness, session], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn workspace_head_retire_deletes_only_its_owned_memories_and_staged_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let target = everything(HARNESS, GONE);
    let actor = target.agent;
    let key = crate::memory_levels::agent_staging_key(actor);
    conn.execute("INSERT INTO memories(id,level,owner_id,category,origin_category, content,normalized_hash,
        source_agent_id,first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (901,'agent',?1,'swe:architecture','ARCHITECTURE','Retire this one.','h901','another-writer',1,1,1,1),
        (902,'agent','another-agent','swe:architecture','ARCHITECTURE','Keep the other owner.','h902',?1,1,1,1,1),
        (903,'workspace',?1,'swe:architecture','ARCHITECTURE','Keep the workspace.','h903',?1,1,1,1,1),
        (904,'project',?1,'swe:architecture','ARCHITECTURE','Keep the project.','h904',?1,1,1,1,1)", [actor]).unwrap();
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES
        ('agent-publication',?1,'another-chat'), ('legacy-project-publication',?1,'another-chat')",
        [&key],
    )
    .unwrap();
    conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content) VALUES
        (?1,'agent-publication',0,'CONSTRAINTS','Remove this pending fact.'),
        (?1,'legacy-project-publication',0,'CONSTRAINTS','Keep the legacy project fact.')", [&key]).unwrap();
    conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,carrier,state,request_json,started_at) VALUES
        ('agent-attempt',?1,'agent-publication',1,'turn_one','another-chat','ck-mc:mock','published',json_object('agentMemoryOwner',?2),1),
        ('legacy-attempt',?1,'legacy-project-publication',1,'turn_one','another-chat','ck-mc:mock','published','{}',1)", rusqlite::params![key, actor]).unwrap();

    delete_session(&mut conn, target).unwrap();
    let memories = conn
        .prepare("SELECT id FROM memories WHERE id BETWEEN 901 AND 904 ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(memories, [902, 903, 904]);
    let facts = conn
        .prepare("SELECT publication_id FROM memory_pending_facts WHERE project_path = ?1")
        .unwrap()
        .query_map([&key], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(facts, ["legacy-project-publication"]);
    let tombstones: i64 = conn.query_row("SELECT count(*) FROM replica_outbox WHERE kind='memory' AND local_id=901 AND change='delete'", [], |row| row.get(0)).unwrap();
    assert_eq!(
        tombstones, 0,
        "a memory deleted before it was shared needs no tombstone"
    );
}

#[test]
fn converted_retire_overwrites_the_agent_memory_and_chat_observation_versions() {
    use crate::context_db::ContextDb;
    use mc_db::shared_store::{change_over, SqliteStore};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = seeded(dir.path());
    let target = everything(HARNESS, GONE);
    let db = Arc::new(ContextDb::open(&path).unwrap());
    change_over::begin(
        &db,
        change_over::OldStream {
            last_seq: 0,
            gap: true,
        },
    )
    .unwrap();
    while !change_over::convert(&db, 200).unwrap().finished {}
    assert!(change_over::finish(&db).unwrap().is_some());
    let memory = "The retired Fonso's stored memory must be overwritten.";
    let observation = "The retired chat's stored observation must be overwritten.";
    conn.execute("INSERT INTO memories(id,global_id,level,owner_id,category,origin_category,content,normalized_hash,
        first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (901,'retired-memory','agent',?1,'swe:architecture','ARCHITECTURE',?2,'h901',1,1,1,1)", params![target.agent, memory]).unwrap();
    conn.execute(
        "INSERT INTO memory_observations(id,global_id,session_id,project_id,content,created_at)
        VALUES (901,'retired-observation',?1,'pj-retire',?2,1)",
        params![GONE, observation],
    )
    .unwrap();
    SqliteStore::new(db.clone()).settle_local(200).unwrap();
    drop(db);

    let compressed = |id| {
        conn.query_row(
            "SELECT substr(COALESCE(private_body,shared_body),9) FROM shared_rows WHERE id = ?1",
            [id],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap()
    };
    let old_memory = compressed("retired-memory");
    let old_observation = compressed("retired-observation");
    conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    for blob in [&old_memory, &old_observation] {
        assert!(original.windows(blob.len()).any(|raw| raw == blob));
    }
    delete_session(&mut conn, target).unwrap();
    for id in ["retired-memory", "retired-observation"] {
        let rank: Vec<u8> = conn
            .query_row(
                "SELECT COALESCE(private_rank,shared_rank) FROM shared_rows WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rank,
            mc_share::Rank::DELETED.to_sortable(),
            "{id} still has its old version"
        );
    }
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let final_bytes = std::fs::read(path).unwrap();
    for marker in [
        memory.as_bytes(),
        observation.as_bytes(),
        &old_memory,
        &old_observation,
    ] {
        assert!(!final_bytes.windows(marker.len()).any(|raw| raw == marker));
    }
}

#[test]
fn workspace_head_retire_keeps_shared_save_and_historian_records() {
    use crate::memory_levels::{Authority, Owner};
    use crate::memory_writes::{save_at, SaveLevel, Writer};
    use crate::summary::two_pass::applier::{admit, Admission};

    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    crate::memory_profile::visibility::install_sql(&conn).unwrap();
    let target = everything(HARNESS, GONE);
    let actor = target.agent;
    let agent_scope = crate::memory_levels::agent_staging_key(actor);
    let workspace = "wk-retire-test";
    let mut context = crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::NotAnswering,
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    );
    context.profile.state = "resolved".into();
    context.workspace_head = Some(crate::memory_context::WorkspaceHead {
        agent: actor.into(),
        workspace: workspace.into(),
    });
    let authority = Authority::from_context(&context).unwrap();
    let who = Writer {
        harness: HARNESS,
        session: GONE,
        project: "",
        authority: Some(&authority),
        line: None,
    };
    let own = save_at(
        &mut conn,
        &who,
        SaveLevel::Agent,
        "CONSTRAINTS",
        "Private direct save.",
    )
    .unwrap()
    .memory_id
    .unwrap();
    let shared = save_at(
        &mut conn,
        &who,
        SaveLevel::Workspace,
        "CONSTRAINTS",
        "Workspace direct save.",
    )
    .unwrap()
    .memory_id
    .unwrap();
    conn.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('hist-pub',?1,?2)", rusqlite::params![agent_scope, OTHER]).unwrap();
    conn.execute("INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,carrier,state,request_json,started_at) VALUES
        ('hist-stage',?1,'hist-pub',1,'turn_one',?2,'ck-mc:mock','published',json_object('agentMemoryOwner',?3),1)", rusqlite::params![agent_scope, OTHER, actor]).unwrap();
    let workspace_owner = Owner {
        kind: "workspace".into(),
        id: workspace.into(),
    };
    let mut summarize = |index, key: &str, content: &str, owner| {
        let fact_id = conn.query_row("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
            VALUES (?1,'hist-pub',?2,'CONSTRAINTS',?3) RETURNING id", rusqlite::params![agent_scope, index, content], |row| row.get(0)).unwrap();
        let receipt = admit(
            &mut conn,
            &Admission {
                key,
                operation: "new",
                project: &agent_scope,
                category: "CONSTRAINTS",
                content,
                source_session: OTHER,
                memory_enabled: true,
                auto_promote: true,
                conflict_target: None,
                fact_id,
                reservation: None,
                authority: Some(&authority),
                owner,
                expires: None,
                line: None,
            },
        )
        .unwrap();
        assert_eq!(receipt.state, "applied");
        receipt.memory_id.unwrap()
    };
    let summarized_own = summarize(0, "hist-own", "Private summarized fact.", None);
    let summarized_shared = summarize(
        1,
        "hist-shared",
        "Workspace summarized rule.",
        Some(&workspace_owner),
    );
    conn.execute("UPDATE memory_journal SET after_json=json_set(after_json,'$.evidence',
        json('[{\"text\":\"private transcript quote\",\"start\":2}]')) WHERE decision_key='hist-shared'", []).unwrap();
    let evidence = |conn: &Connection| {
        conn.query_row(
        "SELECT json_extract(after_json,'$.evidence') FROM memory_journal WHERE decision_key='hist-shared'",
        [], |row| row.get::<_, String>(0),
    ).unwrap()
    };

    let record = |conn: &Connection, table, id| {
        use rusqlite::OptionalExtension;
        conn.query_row(
            &format!(
                "SELECT project_path, json_extract(receipt_json,'$.agentMemoryOwner') FROM {table}
            WHERE json_valid(receipt_json) AND json_extract(receipt_json,'$.memoryId') = ?1"
            ),
            [id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .unwrap()
    };
    delete_session(&mut conn, target).unwrap();
    assert!(
        evidence(&conn).contains("private transcript quote"),
        "only the source chat's retire scrubs its quote"
    );
    delete_session(&mut conn, everything(HARNESS, OTHER)).unwrap();
    assert_eq!(evidence(&conn), r#"[{"start":2}]"#);
    for table in ["memory_journal", "memory_decision_receipts"] {
        for id in [own, summarized_own] {
            assert_eq!(record(&conn, table, id), None, "{table}: {id}");
        }
        for id in [shared, summarized_shared] {
            assert_eq!(
                record(&conn, table, id),
                Some((workspace.into(), None)),
                "{table}: {id}"
            );
        }
    }
    for id in [shared, summarized_shared] {
        let owner = crate::memory_levels::owner_of(&conn, id).unwrap();
        assert_eq!(
            (owner.kind.as_str(), owner.id.as_str()),
            ("workspace", workspace)
        );
    }
    let source_facts = conn
        .query_row(
            "SELECT count(*) FROM memory_pending_facts WHERE publication_id='hist-pub'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(source_facts, 0);
}

#[test]
fn a_retire_deletes_the_sessions_rows_and_keeps_project_property_and_other_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let before = dump(&conn);
    let other_postings = summary_postings(&conn, OTHER, HARNESS);
    assert_eq!(other_postings.len(), 3);
    assert_eq!(summary_postings(&conn, GONE, HARNESS).len(), 3);
    let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(summary_postings(&conn, OTHER, HARNESS), other_postings);
    assert!(summary_postings(&conn, GONE, HARNESS).is_empty());
    let after = dump(&conn);
    assert!(removed.rows > 0);

    // No session-keyed row of the retired session is left, except the
    // smart note, which belongs to the project.
    for (table, _) in session_tables(&conn) {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        let expected = i64::from(table == "notes");
        assert_eq!(
            left, expected,
            "{table} keeps {left} rows of the retired session"
        );
    }
    let smart: String = conn
        .query_row(
            "SELECT type FROM notes WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(smart, "smart");
    for table in [
        "memory_publications",
        "memory_tool_proposals",
        "memory_fact_blocks",
    ] {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE source_session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    for (table, expected) in [
        ("memory_pending_facts", 4),
        ("memory_fact_block_links", 4),
        ("memory_activity_ledger", 1),
    ] {
        // Only the other session's chain is left.
        assert_eq!(after[table].len(), expected, "{table}: {:?}", after[table]);
    }
    // The memory written in the session, the promoted primer, the receipt
    // and the plugin's move journal stay byte for byte.
    for table in [
        "memories",
        "primers",
        "memory_decision_receipts",
        "migration_pending",
    ] {
        assert_eq!(after[table], before[table], "{table}");
    }
    // The classification row stays, without its chat excerpt.
    let excerpts: Vec<(String, Option<String>)> = conn
        .prepare("SELECT source_session_id, excerpt FROM memory_classification_items ORDER BY 1")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        excerpts,
        [
            (OTHER.to_owned(), Some(format!("excerpt of {OTHER}"))),
            (GONE.to_owned(), None)
        ]
    );
    // Every row of the other session, and every row that names neither,
    // is untouched.
    let (mut kept_before, mut kept_after) = (others(&before), others(&after));
    for table in WRITTEN_BY_THE_DELETE {
        kept_before.remove(*table);
        kept_after.remove(*table);
    }
    assert_eq!(kept_after, kept_before);
    eprintln!(
        "deleted {} rows in {} transactions, longest {:?}",
        removed.rows, removed.transactions, removed.longest
    );
}

#[test]
fn every_deleted_tables_rows_were_seeded_so_the_test_above_proves_them() {
    let dir = tempfile::tempdir().unwrap();
    let conn = seeded(dir.path());
    let mut empty = Vec::new();
    for table in DELETED {
        let sql = match table.scope {
            Scope::Harness(_) | Scope::Session | Scope::MessageText => {
                format!("SELECT count(*) FROM \"{}\" WHERE session_id = ?1", table.name)
            }
            Scope::Publication | Scope::SourceSession => format!(
                "SELECT count(*) FROM \"{}\" WHERE source_session_id = ?1",
                table.name
            ),
            Scope::OfPublication => format!(
                "SELECT count(*) FROM \"{}\" WHERE publication_id = 'pub-' || ?1",
                table.name
            ),
            Scope::FactLink => "SELECT count(*) FROM memory_fact_block_links l
                 JOIN memory_pending_facts f ON f.id = l.fact_id WHERE f.publication_id = 'pub-' || ?1"
                .into(),
        };
        let count: i64 = conn.query_row(&sql, [GONE], |row| row.get(0)).unwrap();
        if count == 0 {
            empty.push(table.name);
        }
    }
    assert!(
        empty.is_empty(),
        "tables with no seeded row of the session: {empty:?}"
    );
}

/// A chat goes whole: its rows under every harness, keyed by the chat id.
#[test]
fn retire_queues_all_copies_of_its_chat_and_nightly_copies_of_its_project() {
    use rusqlite::params;
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    for (chat, project) in [(GONE, "pj-old"), (OTHER, "pj-keep")] {
        seed_session(&conn, chat, HARNESS, 1);
        conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)
                      ON CONFLICT DO UPDATE SET project_path = excluded.project_path", params![chat,HARNESS,project]).unwrap();
        for (session, workload, parent) in [
            (
                format!("{chat}:mc-summary:turn"),
                "summary",
                serde_json::json!({"session":chat,"harness":HARNESS}),
            ),
            (
                format!("mc-dream:{project}:0.0"),
                "dreamer",
                serde_json::Value::Null,
            ),
        ] {
            let fact = serde_json::json!({ "subject":{"kind":"session","session":session,"runner":"test","harness":HARNESS},
                "parent":parent,"workload":workload,"project_id":project });
            conn.execute(
                "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES (?1,?2,?3)",
                params![session, fact.to_string(), crate::memory_writes::now_ms()],
            )
            .unwrap();
        }
    }
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let mut names: Vec<_> = mc_db::side_chats::due(&conn, crate::memory_writes::now_ms(), 20)
        .unwrap()
        .into_iter()
        .map(|release| release.chat.session)
        .collect();
    names.sort_unstable();
    let mut expected = [
        format!("{GONE}:mc-summary:turn"),
        "mc-dream:pj-old:0.0".into(),
    ];
    expected.sort_unstable();
    assert_eq!(names, expected);
    let rows = conn
        .prepare("SELECT owner FROM side_chat_deletion_generations WHERE kind = 'project_nightly'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, ["pj-old"]);
}

#[test]
fn retire_uses_the_first_summarys_project_before_the_chat_has_a_project_binding() {
    use rusqlite::params;
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    // The first summary has sent its prompt but has not written a binding.
    for session in [GONE, OTHER] {
        conn.execute(
            "INSERT INTO session_agent(runner,harness,session,agent_id,role,first_seen_at)
             VALUES ('runner',?1,?2,?3,'head',1)",
            params![HARNESS, session, format!("agent-{session}")],
        )
        .unwrap();
    }
    for (name, project, parent) in [
        (
            format!("{GONE}:mc-summary:turn"),
            Some("pj-first"),
            Some(GONE),
        ),
        ("mc-dream:pj-first:0.0".into(), Some("pj-first"), None),
        ("mc-dream:pj-other:0.0".into(), Some("pj-other"), None),
        (format!("{OTHER}:mc-summary:turn"), None, Some(OTHER)),
    ] {
        let body = serde_json::json!({"subject":{"kind":"session","session":name,"runner":"runner","harness":HARNESS},
            "workload":if parent.is_some(){"summary"} else {"dreamer"}, "project_id":project,
            "parent":parent.map(|session|serde_json::json!({"session":session,"harness":HARNESS}))});
        conn.execute(
            "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES (?1,?2,?3)",
            params![name, body.to_string(), crate::memory_writes::now_ms()],
        )
        .unwrap();
    }
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    delete_session(&mut conn, everything(HARNESS, OTHER)).unwrap();
    let mut actual: Vec<_> = mc_db::side_chats::due(&conn, crate::memory_writes::now_ms(), 10)
        .unwrap()
        .into_iter()
        .map(|release| release.chat.session)
        .collect();
    actual.sort_unstable();
    let mut expected = [
        format!("{GONE}:mc-summary:turn"),
        format!("{OTHER}:mc-summary:turn"),
        "mc-dream:pj-first:0.0".into(),
    ];
    expected.sort_unstable();
    assert_eq!(actual, expected);
    assert_eq!(
        mc_db::side_chats::generation(&conn, mc_db::side_chats::Scope::ProjectNightly("pj-first"))
            .unwrap(),
        1
    );
    assert_eq!(
        mc_db::side_chats::generation(&conn, mc_db::side_chats::Scope::ProjectNightly("pj-other"))
            .unwrap(),
        0
    );
}

#[test]
fn a_delete_removes_the_chat_under_every_harness() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    seed_session(&conn, GONE, HARNESS, 2);
    seed_session(&conn, GONE, "opencode", 2);
    seed_session(&conn, OTHER, HARNESS, 2);
    let before = dump(&conn);
    let other_postings = summary_postings(&conn, OTHER, HARNESS);
    assert_eq!(other_postings.len(), 2);
    assert_eq!(summary_postings(&conn, GONE, HARNESS).len(), 2);
    assert!(!summary_postings(&conn, GONE, "opencode").is_empty());
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(summary_postings(&conn, OTHER, HARNESS), other_postings);
    assert!(summary_postings(&conn, GONE, HARNESS).is_empty());
    assert!(summary_postings(&conn, GONE, "opencode").is_empty());
    for (table, _) in session_tables(&conn) {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1"),
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        // The smart note stays, as project property.
        let expected = i64::from(table == "notes");
        assert_eq!(left, expected, "{table} keeps {left} rows of the chat");
    }
    let after = dump(&conn);
    let (mut kept_before, mut kept_after) = (others(&before), others(&after));
    for table in WRITTEN_BY_THE_DELETE {
        kept_before.remove(*table);
        kept_after.remove(*table);
    }
    assert_eq!(kept_after, kept_before);
}

/// The cuts of [`interrupted_delete_shard`]'s delete, pinned
/// ([`super::index_option_tests::assert_cut_count`]).
const INTERRUPTED_DELETE_CUTS: usize = 110;

/// A delete cut off after any of its write transactions, then run again,
/// ends in exactly the state one uninterrupted run leaves: the cuts of one
/// shard ([`super::index_option_tests::shard_cuts`]).
fn interrupted_delete_shard(shard: usize) {
    // A fixed clock for the write loop, so every run makes the same commits.
    let _clock = crate::move_in::tests::writer::fixed_clock(
        crate::move_in::tests::writer::Clock::Continue,
        1,
    );
    let template = tempfile::tempdir().unwrap();
    let seeded_path = template.path().join("context.db");
    let total = {
        let mut conn = seeded(template.path());
        // Measure on a copy, keep the template untouched.
        drop(conn);
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&seeded_path, copy.path().join("context.db")).unwrap();
        conn =
            crate::context_db::open_connection(&copy.path().join("context.db"), Default::default())
                .unwrap();
        let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        (removed.transactions, dump(&conn))
    };
    let (transactions, expected) = total;
    super::index_option_tests::assert_cut_count(
        "an_interrupted_delete_resumes_to_the_same_end_state",
        transactions,
        INTERRUPTED_DELETE_CUTS,
    );
    let cuts = super::index_option_tests::shard_cuts(INTERRUPTED_DELETE_CUTS, shard);
    let mut spent = super::index_option_tests::CutTimes::default();
    for cut in cuts.clone() {
        let at = std::time::Instant::now();
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&seeded_path, copy.path().join("context.db")).unwrap();
        spent.copy += at.elapsed();
        let at = std::time::Instant::now();
        let mut conn =
            crate::context_db::open_connection(&copy.path().join("context.db"), Default::default())
                .unwrap();
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        interrupt::after(cut);
        // On the fixed clock every run makes the measuring run's commits, so
        // each cut lands inside the delete, the last one included.
        let cut_off = delete_session(&mut conn, everything(HARNESS, GONE));
        interrupt::clear();
        assert_eq!(
            cut_off.err().as_deref(),
            Some("interrupted"),
            "cut after {cut}"
        );
        spent.cut += at.elapsed();
        let at = std::time::Instant::now();
        drop(conn);
        let mut conn =
            crate::context_db::open_connection(&copy.path().join("context.db"), Default::default())
                .unwrap();
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        spent.resume += at.elapsed();
        let at = std::time::Instant::now();
        let mut after = dump(&conn);
        let mut expected = expected.clone();
        // The outbox records when each change was captured; compare what.
        for map in [&mut after, &mut expected] {
            if let Some(rows) = map.get_mut("replica_outbox") {
                *rows = rows
                    .iter()
                    .map(|row| row.split(',').take(4).collect::<Vec<_>>().join(","))
                    .collect();
                rows.sort();
            }
            if let Some(rows) = map.get_mut("replica_ids") {
                *rows = rows
                    .iter()
                    .map(|row| row.split(',').take(3).collect::<Vec<_>>().join(","))
                    .collect();
                rows.sort();
            }
        }
        assert_eq!(after, expected, "cut after {cut} of {transactions}");
        spent.compare += at.elapsed();
    }
    // The last shard also cuts after one commit more than the delete has
    // cuts: that delete must run to its end, which proves the pinned count
    // is every cut there is.
    if cuts.end == INTERRUPTED_DELETE_CUTS + 1 {
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&seeded_path, copy.path().join("context.db")).unwrap();
        let mut conn =
            crate::context_db::open_connection(&copy.path().join("context.db"), Default::default())
                .unwrap();
        interrupt::after(cuts.end);
        let ran = delete_session(&mut conn, everything(HARNESS, GONE));
        interrupt::clear();
        assert!(
            ran.is_ok(),
            "the delete has more cuts than the {INTERRUPTED_DELETE_CUTS} pinned: {ran:?}"
        );
    }
    spent.print("delete_tests", cuts.len());
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_1() {
    interrupted_delete_shard(1);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_2() {
    interrupted_delete_shard(2);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_3() {
    interrupted_delete_shard(3);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_4() {
    interrupted_delete_shard(4);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_5() {
    interrupted_delete_shard(5);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_6() {
    interrupted_delete_shard(6);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_7() {
    interrupted_delete_shard(7);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_8() {
    interrupted_delete_shard(8);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_9() {
    interrupted_delete_shard(9);
}

#[test]
fn an_interrupted_delete_resumes_to_the_same_end_state_10() {
    interrupted_delete_shard(10);
}

#[test]
fn an_empty_chat_id_or_agent_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(delete_session(&mut conn, everything(HARNESS, "")).is_err());
    assert!(delete_session(&mut conn, everything(HARNESS, "  ")).is_err());
    let no_agent = crate::retire::delete::Target {
        agent: " ",
        ..everything(HARNESS, GONE)
    };
    assert!(delete_session(&mut conn, no_agent).is_err());
}

/// Every observation of the session goes, read by the review or not, and
/// each one this computer shared queues exactly one delete for the user's
/// other computers. Copies from other computers (empty session id) and
/// other sessions' observations stay.
#[test]
fn observations_go_and_each_shared_one_queues_one_delete() {
    for capturing in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        conn.execute(
            "INSERT INTO memory_observations (content, session_id, created_at) VALUES ('from another computer', '', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE memory_observations SET global_id = 'g-' || id WHERE session_id <> ''",
            [],
        )
        .unwrap();
        if !capturing {
            // A store whose replica triggers are gone deletes plainly.
            let triggers: Vec<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'memory_observations'")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for trigger in triggers {
                conn.execute_batch(&format!("DROP TRIGGER \"{trigger}\""))
                    .unwrap();
            }
        }
        let outbox = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM replica_outbox WHERE kind = 'observation' AND change = 'delete'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let before = outbox(&conn);
        let gone: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_observations WHERE session_id = ?1",
                [GONE],
                |row| row.get(0),
            )
            .unwrap();
        let others: i64 = conn
            .query_row(
                "SELECT count(*) FROM memory_observations WHERE session_id = ?1",
                [OTHER],
                |row| row.get(0),
            )
            .unwrap();
        assert!(gone >= 2 && others >= 2);
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        let left: Vec<String> = conn
            .prepare("SELECT session_id FROM memory_observations ORDER BY session_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut expected = vec![String::new()];
        expected.extend(std::iter::repeat_n(OTHER.to_owned(), others as usize));
        assert_eq!(left, expected, "capturing: {capturing}");
        assert_eq!(outbox(&conn) - before, if capturing { gone } else { 0 });
    }
}

#[test]
fn project_removal_chat_deleter_does_not_remove_observations_or_candidates() {
    for project_removal in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let count = |conn: &rusqlite::Connection, table| {
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id = ?1"),
                [GONE],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let observations = count(&conn, "memory_observations");
        let candidates = count(&conn, "primer_candidates");
        assert!(observations > 0);
        assert!(candidates > 0);
        if project_removal {
            crate::retire::delete::erase_project_chat(&mut conn, GONE, HARNESS.into()).unwrap();
        } else {
            crate::retire::delete::erase_chat(&mut conn, GONE, HARNESS.into(), None).unwrap();
        }
        assert_eq!(
            count(&conn, "memory_observations"),
            if project_removal { observations } else { 0 }
        );
        assert_eq!(
            count(&conn, "primer_candidates"),
            if project_removal { candidates } else { 0 }
        );
    }
}

#[test]
fn project_removal_preserves_chat_ownership_stamps() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let stamps = [
        ("head-runner", "agent-head", "head"),
        ("other-runner", "agent-delegate", "delegated"),
    ];
    for (runner, agent, role) in stamps {
        conn.execute(
            "INSERT INTO session_agent (runner,harness,session,agent_id,role,first_seen_at) VALUES (?1,?2,?3,?4,?5,1)",
            params![runner, HARNESS, GONE, agent, role],
        ).unwrap();
    }
    crate::retire::delete::erase_project_chat(&mut conn, GONE, HARNESS.into()).unwrap();
    let kept: Vec<(String, String, String)> = conn.prepare(
        "SELECT runner, agent_id, role FROM session_agent WHERE harness = ?1 AND session = ?2 ORDER BY runner",
    ).unwrap().query_map(params![HARNESS, GONE], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
     .unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        kept,
        stamps.map(|(runner, agent, role)| (runner.to_owned(), agent.to_owned(), role.to_owned()))
    );
}

/// How many outbox rows the observations of one session queue.
#[test]
fn two_thousand_observations_queue_two_thousand_outbox_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
         INSERT INTO memory_observations (content, session_id, created_at, global_id)
         SELECT 'observed ' || i, ?1, 1, 'g-' || i FROM n",
        [GONE],
    )
    .unwrap();
    let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let queued: i64 = conn
        .query_row(
            "SELECT count(*) FROM replica_outbox WHERE kind = 'observation' AND change = 'delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    eprintln!(
        "2,000 observations: {queued} outbox deletes queued in {} transactions, longest {:?}",
        removed.transactions, removed.longest
    );
    assert_eq!(queued, 2000);
}

/// A head with 200,000 tags and 50,000 searchable messages, deleted while
/// another session writes the same store: the longest write transaction of
/// the delete, and the longest the other writer waited for the lock.
#[test]
#[ignore = "large-store measurement: run by name with --ignored"]
fn a_large_session_delete_reports_its_longest_transaction_and_another_writers_longest_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store(dir.path());
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
         INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         SELECT ?1, ?2, 'msg-' || i, 'message', i, 100 FROM n",
        rusqlite::params![GONE, HARNESS],
    )
    .unwrap();
    super::fixture_tests::seed_messages(&conn, GONE, HARNESS, 50_000);
    conn.execute(
        "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, watermark_rowid, completed, updated_at) VALUES (1, 0, 1, 0)",
        [],
    )
    .unwrap();
    drop(conn);

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let other = {
        let (path, stop) = (path.clone(), std::sync::Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut conn = Connection::open(&path).unwrap();
            // Retry every millisecond, so the wait measured is the time the
            // lock was held, not SQLite's growing back-off between tries.
            fn retry(tries: i32) -> bool {
                std::thread::sleep(std::time::Duration::from_millis(1));
                tries < 10_000
            }
            conn.busy_handler(Some(retry)).unwrap();
            let mut longest = std::time::Duration::ZERO;
            let mut writes = 0u64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let started = std::time::Instant::now();
                conn.execute(
                    "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                     VALUES ('ses_busy', 'pi', ?1, 'message', ?2, 1)",
                    rusqlite::params![format!("m{writes}"), writes as i64],
                )
                .unwrap();
                longest = longest.max(started.elapsed());
                writes += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            (longest, writes)
        })
    };
    let mut conn = crate::context_db::open_connection(&path, Default::default()).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(120))
        .unwrap();
    let started = std::time::Instant::now();
    let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let elapsed = started.elapsed();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let (waited, writes) = other.join().unwrap();
    eprintln!(
        "Large delete: {} rows in {elapsed:?}, {} transactions, longest transaction {:?} ({}); \
         the other writer made {writes} writes, longest {waited:?} (mover's window {:?})",
        removed.rows,
        removed.transactions,
        removed.longest,
        removed.longest_phase,
        crate::move_batches::write_window()
    );
    assert!(removed.rows >= 300_000, "{}", removed.rows);
}
