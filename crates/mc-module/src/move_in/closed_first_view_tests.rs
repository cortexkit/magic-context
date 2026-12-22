//! The bytes of a closed move's answer, first view included, for chats whose
//! summaries take their dates from messages before and after the border, from
//! the nearest message where one has no time, and from split and merged ones.
//! They were saved when a move still renamed every stored row.

use super::*;

fn dated(total: u64, border: u64, written: u64, applied: u64, untimed: &[u64]) -> ClosedFixture {
    let fixture = ClosedFixture::new(total, border, written, applied);
    let conn = fixture.context();
    conn.execute_batch(
        "UPDATE message_fts_rowid_map SET message_time_ms=1700000000000+message_ordinal*86400000;
         INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             SELECT session_id,harness,0,1,1,'m1','m1','Opening','Said hello','Said hello',1 FROM compartments WHERE sequence=1;
         UPDATE compartments SET start_message=2,start_message_id='m2' WHERE sequence=1;",
    )
    .unwrap();
    for (index, number) in untimed.iter().enumerate() {
        let change = if index % 2 == 0 {
            "UPDATE message_fts_rowid_map SET message_time_ms=NULL WHERE message_ordinal=?1"
        } else {
            "DELETE FROM message_fts_rowid_map WHERE message_ordinal=?1"
        };
        conn.execute(change, [*number as i64]).unwrap();
    }
    conn.execute(
        "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,?2,?3,1)",
        params![SOURCE, FROM, total as i64],
    )
    .unwrap();
    fixture
}

fn answers() -> Value {
    let mut out = serde_json::Map::new();
    let mut add = |name: &str, fixture: ClosedFixture, list: Value| {
        let list = parse(&list);
        let checked = fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{name}: {:?}", checked.details);
        let moved = fixture.run(&list, RUNNER).unwrap();
        out.insert(name.into(), json!(moved));
    };
    add("same", dated(12, 4, 9, 4, &[]), list_json(12, 4, 4));
    add(
        "same_untimed",
        dated(12, 4, 9, 6, &[1, 2, 4, 5, 9]),
        list_json(12, 4, 6),
    );
    add(
        "only_closed_times",
        dated(8, 4, 7, 4, &[5, 6, 7, 8]),
        list_json(8, 4, 4),
    );
    add(
        "only_late_times",
        dated(8, 4, 7, 4, &[1, 2, 3, 4]),
        list_json(8, 4, 4),
    );
    let mut merged = list_json(9, 3, 3);
    merged["newest"] = json!(Cursor::new(8, "d8", "digest"));
    merged["messages"] = json!([
        row(4, "d4", vec![source(4), source(5)]),
        row(5, "added", vec![]),
        row(6, "d6", vec![source(6)]),
        row(7, "d7", vec![source(7), source(8)]),
        row(8, "d8", vec![source(9)]),
    ]);
    for (name, untimed) in [("merged", vec![]), ("merged_untimed", vec![4, 7])] {
        add(name, dated(9, 3, 8, 3, &untimed), merged.clone());
    }
    Value::Object(out)
}

#[test]
fn a_closed_move_answers_the_bytes_it_answered_while_it_renamed_rows() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/closed-first-view/answers.json");
    let answers = answers();
    if let Some(path) = std::env::var_os("MC_WRITE_CLOSED_FIRST_VIEW") {
        std::fs::write(path, serde_json::to_string_pretty(&answers).unwrap() + "\n").unwrap();
        return;
    }
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for (name, answer) in answers.as_object().unwrap() {
        assert_eq!(answer.to_string(), saved[name].to_string(), "{name}");
    }
    assert_eq!(saved.as_object().unwrap().len(), 6);
}
