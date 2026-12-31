use std::path::Path;
use std::time::{Duration, Instant};

use crate::context_db::ContextDb;
use crate::upkeep::chunks::test_support::{
    compartment, database, drain_for_test, embed_for_test, endpoint, looked, row_dump, CURSOR_STEP,
};
use crate::upkeep::{run_project_scoped, ChunkStop, Plan};

#[tokio::test]
async fn fleet_join_moves_the_chunk_cursor_without_reembedding_current_windows() {
    for keep_cursor in [false, true] {
        let (_dir, db) = database();
        let (provider, inputs) = endpoint(Box::new(|| {})).await;
        let current_count = CURSOR_STEP + 3;
        let owned = || {
            (0..=current_count)
                .map(|i| ("opencode".into(), format!("managed-{i}")))
                .collect()
        };
        let next = compartment(&db, "managed-0", "An old summary the round leaves.");
        let ids: Vec<i64> = (1..=current_count)
            .map(|i| {
                compartment(
                    &db,
                    &format!("managed-{i}"),
                    &format!("Indexed summary {i}."),
                )
            })
            .collect();
        let done = [(ids[0], ids[current_count - 1])];
        let report = drain_for_test(
            &db,
            "project",
            &provider,
            &|| 1,
            &owned,
            (current_count, Duration::from_secs(30)),
            Instant::now,
        )
        .await
        .unwrap();
        assert_eq!(report.summaries, current_count);
        assert_eq!(report.stop, ChunkStop::Budget);
        assert_eq!(looked(&db, "project"), done);
        assert_eq!(inputs.lock().unwrap().len(), current_count);
        inputs.lock().unwrap().clear();

        crate::legacy_projects::joins::apply_project_join_for_test(&db, "project", "pj-joined");
        if keep_cursor {
            assert_eq!(looked(&db, "pj-joined"), done);
            assert_eq!(looked(&db, "project"), []);
        } else {
            db.with_connection(|conn| {
                conn.execute(
                    "DELETE FROM schema_migrations_meta WHERE key = 'ck_mc_chunk_cursor:newest:pj-joined'",
                    [],
                )
            })
            .unwrap();
        }
        let report = embed_for_test(&db, "pj-joined", &provider, &|| 2, &owned)
            .await
            .unwrap();
        let requests = inputs.lock().unwrap();
        assert_eq!(looked(&db, "pj-joined"), [(0, ids[current_count - 1])]);
        assert_eq!(row_dump(&db, next).len(), 1);
        assert_eq!(report.summaries, 1);
        assert_eq!(report.stop, ChunkStop::Done);
        assert_eq!(
            *requests,
            [vec!["History\nAn old summary the round leaves.".to_owned()]]
        );
    }
}

/// With a position on both sides, the joined project looks again at whatever
/// one of the two has not looked at.
#[test]
fn fleet_join_keeps_what_both_chunk_positions_have_looked_at() {
    let position = |looked: &str| format!(r#"{{"model":"m","looked":{looked},"chats":[]}}"#);
    for (old, new) in [("[[9,30]]", "[[20,40]]"), ("[[20,40]]", "[[9,30]]")] {
        let (_dir, db) = database();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations_meta(key, value)
             VALUES ('ck_mc_chunk_cursor:newest:project', ?1), ('ck_mc_chunk_cursor:newest:pj-joined', ?2),
                    ('ck_mc_chunk_cursor:project', '30')",
                [position(old), position(new)],
            )
        })
        .unwrap();
        crate::legacy_projects::joins::apply_project_join_for_test(&db, "project", "pj-joined");
        assert_eq!(looked(&db, "pj-joined"), [(20, 30)]);
        let left: i64 = db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'ck_mc_chunk_cursor:%project'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(left, 0, "nothing is left under the old name");
    }
}

/// A chat that switched harness is embedded from the messages stored under
/// its earlier name, exactly as its twin is.
#[tokio::test]
async fn a_chat_that_switched_harness_is_embedded_as_its_twin() {
    use crate::base_joined_tests::storage_name_chat_tests::{Twins, NOW, PROJECT};
    let twins = Twins::new();
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let mut saved = Vec::new();
    for db in [&twins.moved, &twins.plain] {
        // Once with the coverage check that counts source and map rows.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE message_fts_rowid_map_backfill_state SET completed = 0",
                [],
            )
            .unwrap()
        });
        inputs.lock().unwrap().clear();
        let report = run_project_scoped(
            db,
            PROJECT,
            Path::new("."),
            &Plan {
                memory: false,
                embedding: Some(provider.clone()),
                git: None,
            },
            &|| 1234,
            &|| vec![(NOW.0.into(), NOW.1.into())],
        )
        .await;
        assert_eq!(report.chunk_summaries_embedded, 2);
        let texts = inputs.lock().unwrap().clone();
        assert!(format!("{texts:?}").contains("page 5"), "{texts:?}");
        saved.push((texts, row_dump(db, 1), row_dump(db, 2)));
    }
    assert_eq!(saved[0], saved[1]);
}

/// One upkeep round over the vectors of the chat's `summaries` summaries: how
/// many it embedded, the texts it embedded them from, and the stored rows
/// without their row ids.
pub(crate) async fn embedded(
    db: &ContextDb,
    name: (&str, &str),
    summaries: i64,
) -> (usize, Vec<Vec<String>>, Vec<String>) {
    use crate::base_joined_tests::storage_name_chat_tests::PROJECT;
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let report = run_project_scoped(
        db,
        PROJECT,
        Path::new("."),
        &Plan {
            memory: false,
            embedding: Some(provider),
            git: None,
        },
        &|| 1234,
        &|| vec![(name.0.into(), name.1.into())],
    )
    .await;
    let rows = (1..=summaries)
        .flat_map(|id| row_dump(db, id))
        .map(|row| {
            let mut row: Vec<serde_json::Value> = serde_json::from_str(&row).unwrap();
            row.remove(0);
            // The test provider's id has its port in it.
            if row[8].as_str().unwrap().starts_with("embedding-provider") {
                row[8] = serde_json::Value::Null;
            }
            serde_json::to_string(&row).unwrap()
        })
        .collect();
    let texts = inputs.lock().unwrap().clone();
    (report.chunk_summaries_embedded, texts, rows)
}
