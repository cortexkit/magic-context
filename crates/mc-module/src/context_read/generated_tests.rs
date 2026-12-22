use super::*;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;

pub(super) const HARNESS: &str = "opencode";
pub(super) const SAVED: &str = "saved";
pub(super) const UNSAVED: &str = "unsaved";
const MODEL: &str = "anthropic/claude-opus-5-5";

pub(super) struct Generated {
    _dir: tempfile::TempDir,
    pub(super) reader: Reader,
}

impl Generated {
    pub(super) fn new(summary_count: i64, memory_count: i64, saved_count: i64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context.db");
        let store = dir.path().join("sessions.db");
        let db = ContextDb::create_for_tests(&context).unwrap();
        db.with_connection(|conn| {
            let tx = conn.unchecked_transaction().unwrap();
            for session in [SAVED, UNSAVED] {
                tx.execute(
                    "INSERT INTO session_meta (session_id,harness,last_observed_model_key,detected_context_limit) VALUES (?1,?2,?3,200000)",
                    params![session,HARNESS,MODEL],
                ).unwrap();
                tx.execute("INSERT INTO session_projects VALUES (?1,?2,'own',0)", params![session,HARNESS]).unwrap();
            }
            tx.execute_batch("INSERT INTO workspaces(id,name,created_at,updated_at) VALUES(1,'Workspace',0,0);
                INSERT INTO workspace_members VALUES(1,'own','Alpha','/a',0),(1,'other','Beta','/b',0);").unwrap();
            {
                let mut insert = tx.prepare("INSERT INTO memories(id,level,owner_id,source_project_id,category,origin_category,content,normalized_hash,shareable,scope,importance,status,first_seen_at,created_at,updated_at,last_seen_at)
                    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,1,'project',?9,?10,0,0,0,0)").unwrap();
                for id in 1..=memory_count {
                    let (level, owner, source) = if id % 4 == 0 {
                        ("workspace", "1", Some(if id % 8 == 0 { "other" } else { "own" }))
                    } else {
                        ("project", "own", None)
                    };
                    let (category, tag) = if id % 3 == 0 {
                        ("swe:project-rules", "PROJECT_RULES")
                    } else {
                        ("swe:constraints", "CONSTRAINTS")
                    };
                    let body = format!("For parser variant {id}, {}", prose(id, (id % 4 + 1) as usize));
                    insert.execute(params![id,level,owner,source,category,tag,body,format!("hash-{id}"),id%100,if id%31==0 {"permanent"} else {"active"}]).unwrap();
                }
            }
            {
                let mut insert = tx.prepare("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,p2,p3,p4,importance,created_at)
                    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,0)").unwrap();
                for sequence in 0..summary_count {
                    let title = format!("Summary {sequence} of parser work");
                    let full = prose(sequence, 32);
                    let p2 = prose(sequence, 18);
                    let p3 = prose(sequence, 10);
                    let p4 = prose(sequence, 3);
                    for session in [SAVED, UNSAVED] {
                        insert.execute(params![session,HARNESS,sequence,sequence*10+1,sequence*10+10,title,full,full,p2,p3,p4,sequence%100+1]).unwrap();
                    }
                }
            }
            tx.commit().unwrap();
        });
        drop(db);

        let sessions = crate::store::Store::open(&store).unwrap();
        sessions
            .save(
                &SessionRef::new("test", HARNESS, SAVED),
                &crate::store::Durable {
                    compaction: Some((
                        crate::preset::Features::NONE,
                        Conditions::new(
                            ModelRef::new("anthropic", "claude-opus-5-5"),
                            200_000,
                            1_000,
                            ProviderRules::new(SignedParts::None, EditCost::Suffix),
                        ),
                    )),
                    queued: (0..summary_count.min(4_096))
                        .map(|n| (format!("message-{n:016x}"), format!("part-{n:016x}")))
                        .collect(),
                    baseline: Some(Arc::new(head::Baseline {
                        through_sequence: summary_count - 1,
                        summary_items: head::SummaryItems::new(
                            (summary_count - saved_count..summary_count)
                                .map(|id| head::SummaryItem {
                                    compartment_id: id.to_string(),
                                    tier: 1 + (id % 5) as u8,
                                    tokens: 80,
                                })
                                .collect(),
                        ),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .unwrap();
        drop(sessions);
        let mut coding = crate::memory_profile::visibility_tests::coding_context();
        coding.workspace_id = Some("1".into());
        let memory_context = serde_json::to_string(&coding).unwrap();
        let conn = Connection::open(&store).unwrap();
        for session in [SAVED, UNSAVED] {
            conn.execute("INSERT INTO memory_contexts (runner,harness,session,context) VALUES ('test',?1,?2,?3)", params![HARNESS,session,memory_context]).unwrap();
        }
        Self {
            _dir: dir,
            reader: Reader {
                context: Some(context),
                store: Some(store),
                config: Arc::new(crate::pass::Settings::default().into()),
                projects: Default::default(),
                gate: Default::default(),
                packs: Default::default(),
            },
        }
    }

    pub(super) fn fill_sessions_store(&self) {
        let mut connection = Connection::open(self.reader.store.as_deref().unwrap()).unwrap();
        let state = json!({"preset": "head", "padding": prose(0, 105)}).to_string();
        let context: String = connection
            .query_row(
                "SELECT json_set(context, '$.padding', ?1) FROM memory_contexts
             WHERE runner='test' AND harness=?2 AND session=?3",
                params![prose(0, 95), HARNESS, SAVED],
                |row| row.get(0),
            )
            .unwrap();
        let tx = connection.transaction().unwrap();
        for (table, column, payload) in [
            ("sessions", "state", state),
            ("memory_contexts", "context", context),
        ] {
            tx.execute(&format!(
                "WITH RECURSIVE filler(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM filler WHERE n<21000)
                 INSERT INTO {table}(runner,harness,session,{column})
                 SELECT CASE WHEN n<=20960 THEN 'test' ELSE 'runner-' || (n%4) END,
                        ?1, 'filler-' || n, ?2 FROM filler"
            ), params![HARNESS, payload]).unwrap();
        }
        tx.commit().unwrap();
    }
}

fn prose(seed: i64, sentences: usize) -> String {
    const LINES: [&str; 4] = [
        "Review parser configuration and preserve the original token offsets.",
        "Check the reader's workspace mapping before applying the new rule.",
        "A regression test covers the stale record and the fallback lookup.",
        "The response keeps the original title, order, and rendered details.",
    ];
    (0..sentences)
        .map(|i| LINES[(seed as usize + i) % LINES.len()])
        .collect::<Vec<_>>()
        .join(" ")
}
