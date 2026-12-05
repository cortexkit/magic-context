use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

#[path = "legacy_fts_tests.rs"]
mod legacy_fts_tests;

fn indexed_fixture(sizes: &[usize]) -> (Fixture, MoveRequest) {
    let fixture = Fixture::new();
    let mut conn = fixture.context();
    conn.execute_batch("DELETE FROM compartments;
        CREATE TRIGGER stable_generation AFTER INSERT ON compartment_history_versions BEGIN
            UPDATE compartment_history_versions SET generation='fixture-generation' WHERE session_id=NEW.session_id;
        END;").unwrap();
    let n = sizes.len();
    conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
        VALUES (?1,'opencode2',1,1,?2,'m1',?3,'Summary','Details','Details',1)",
        params![SOURCE, n as i64, format!("m{n}")]).unwrap();
    let entries = sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| {
            let ordinal = i as u64 + 1;
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                Role::User,
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "é".repeat(size / 2).into(),
                    },
                )],
            )
        })
        .collect::<Vec<_>>();
    crate::search::messages::index(&mut conn, "opencode2", SOURCE, &entries).unwrap();
    drop(conn);

    let mut request: Value = serde_json::from_str(FORWARD).unwrap();
    request["messages"] = json!((1..=n)
        .map(|i| json!({"entry":i,"source_entry":i,"mid":format!("m{i}")}))
        .collect::<Vec<_>>());
    request["newest"]["ordinal"] = n.into();
    request["newest"]["mid"] = format!("m{n}").into();
    (fixture, serde_json::from_value(request).unwrap())
}

fn saved_fts_units(fixture: &Fixture) -> Vec<usize> {
    let conn = fixture.context();
    let key = crate::move_in::runner::progress_key("opencode2", SOURCE);
    let progress = crate::move_batches::record(&conn, &key).unwrap().unwrap();
    (0..progress["batches"].as_u64().unwrap() as usize)
        .filter_map(|index| {
            let unit = crate::move_batches::saved_unit_json(&conn, &key, index);
            if unit["phase"] != crate::move_batches::FTS_PHASE {
                return None;
            }
            assert_eq!(
                unit.as_object().unwrap().len(),
                2,
                "saved units contain only phase and writes"
            );
            Some(unit["writes"].as_array().unwrap().len())
        })
        .collect()
}

fn staged_move(fixture: &Fixture, request: &MoveRequest) {
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture
        .run(request)
        .unwrap_err()
        .starts_with(MOVE_INCOMPLETE));
}

fn finish_and_measure(fixture: &Fixture, request: &MoveRequest) -> (Moved, Vec<(usize, usize)>) {
    let recorder = crate::search_write_timing::record();
    let moved = fixture.run(request).unwrap();
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    let transactions = recorder
        .take()
        .into_iter()
        .map(|sample| (sample.rows, sample.text_bytes))
        .collect();
    (moved, transactions)
}

fn same_finished_move(got: (&Fixture, &Moved), uncapped: (&Fixture, &Moved)) {
    assert_eq!(
        serde_json::to_value(got.1).unwrap(),
        serde_json::to_value(uncapped.1).unwrap()
    );
    for db in ["context.db", "sessions.db"] {
        let got = Connection::open(got.0.path(db)).unwrap();
        let expected = Connection::open(uncapped.0.path(db)).unwrap();
        let mut inventory = got.prepare("SELECT name,wr FROM pragma_table_list WHERE schema='main' AND type<>'shadow' ORDER BY name").unwrap();
        let progress = crate::move_in::runner::progress_key("opencode2", SOURCE);
        for table in inventory
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .unwrap()
        {
            let (table, keyed) = table.unwrap();
            let sql = if table == "schema_migrations_meta" {
                // How many saved units a plan has, and the step counter, depend on where
                // the text limit split the plan, not on the finished chat.
                assert_eq!(
                    crate::move_batches::record(&got, &progress)
                        .unwrap()
                        .unwrap()["state"],
                    "done"
                );
                "SELECT key,CASE WHEN key=?1 THEN json_remove(value,'$.batches','$.next') ELSE value END FROM schema_migrations_meta".into()
            } else {
                let id = if keyed { "" } else { "rowid," };
                format!("SELECT {id}* FROM {}", crate::move_batches::quoted(&table))
            };
            let args: &[&dyn rusqlite::ToSql] = if table == "schema_migrations_meta" {
                &[&progress]
            } else {
                &[]
            };
            assert!(
                rows(&got, &sql, args) == rows(&expected, &sql, args),
                "logical rows differ in {db}.{table}"
            );
        }
    }
}

#[test]
fn mover_caps_fts_replay_and_preserves_the_uncapped_finished_move() {
    let _clock = writer::fixed_clock(writer::Clock::Continue, 64);
    let (source, req) =
        indexed_fixture(&[140_000, 140_000, 300_000, 90_000, 175_000, 100, 100_000]);
    let uncapped = Fixture::from_bytes(&source.bytes());
    let expected = crate::move_batches::as_uncapped_text_mover(|| uncapped.run(&req).unwrap());
    staged_move(&source, &req);
    assert_eq!(
        saved_fts_units(&source),
        [1, 1, 1, 1, 2, 1],
        "planned FTS unit text budget"
    );
    let (moved, transactions) = finish_and_measure(&source, &req);
    assert_eq!(
        transactions,
        [
            (1, 140_000),
            (1, 140_000),
            (1, 300_000),
            (1, 90_000),
            (2, 175_100),
            (1, 100_000)
        ],
        "mover replay text budget"
    );
    same_finished_move((&source, &moved), (&uncapped, &expected));
}

#[test]
fn mover_resumes_old_row_cut_fts_units_without_a_format_change() {
    let _clock = writer::fixed_clock(writer::Clock::Continue, 64);
    let (source, req) = indexed_fixture(&[12_000; 34]);
    let uncapped = Fixture::from_bytes(&source.bytes());
    let expected = crate::move_batches::as_uncapped_text_mover(|| uncapped.run(&req).unwrap());
    crate::move_batches::as_uncapped_text_mover(|| staged_move(&source, &req));
    assert_eq!(saved_fts_units(&source), [32, 2]);
    let (moved, transactions) = finish_and_measure(&source, &req);
    assert_eq!(
        transactions,
        [(32, 384_000), (2, 24_000)],
        "an older oversized unit must run alone"
    );
    same_finished_move((&source, &moved), (&uncapped, &expected));
}
