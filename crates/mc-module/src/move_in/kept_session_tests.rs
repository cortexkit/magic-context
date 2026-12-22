use super::*;

#[test]
fn kept_session_id_move_only_lets_the_destination_harness_index() {
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };
    let fixture = Fixture::new();
    let req = kept_session(same_id());
    fixture.run(&req).unwrap();
    let mut conn = fixture.context();
    let entry = |mid, text: &str| {
        Entry::new(
            1,
            mid,
            Role::User,
            1,
            vec![Part::new("text", PartBody::Text { text: text.into() })],
        )
    };
    let index = crate::search::messages::index;
    index(
        &mut conn,
        "opencode2",
        SOURCE,
        &[entry("old", "old worker text")],
    )
    .unwrap();
    assert_eq!(
        crate::search::messages::watermark(&conn, SOURCE).unwrap(),
        0
    );
    index(
        &mut conn,
        &req.session.harness,
        SOURCE,
        &[entry("oc-1", "destination worker text")],
    )
    .unwrap();
    assert_eq!(
        crate::search::messages::watermark(&conn, SOURCE).unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT harness FROM message_history_source WHERE session_id=?1",
            [SOURCE],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        req.session.harness
    );
}

fn kept_session(mut req: MoveRequest) -> MoveRequest {
    req.session.session = SOURCE.into();
    req
}

#[test]
fn review3_control_same_session_translated_move_refuses() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let req = request(include_str!(
        "../../testdata/harness-change-move/refuse-kept-session.json"
    ));
    fixture.refuses_unchanged(&req, "session_id_kept:");
}

#[test]
fn review3_g3_late_reindex_in_a_same_session_move_refuses_before_staging() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/start"));
    fixture.refuses_unchanged(&kept_session(request(FORWARD)), "session_id_kept:");
    assert_eq!(
        CRASH_PHASE.with_borrow_mut(Option::take),
        Some("stage/start")
    );
}

#[test]
fn kept_session_refuses_omitted_added_merged_or_reordered_rows() {
    for kind in [
        "omitted",
        "added",
        "merged",
        "changed ordinal",
        "changed id",
    ] {
        let fixture = Fixture::new();
        let mut req = kept_session(same_id());
        let rows = req.messages.as_mut().unwrap();
        match kind {
            "omitted" => rows[0].entry = None,
            "added" => rows.insert(
                1,
                serde_json::from_value(
                    json!({"entry":2,"source_entry":null,"mid":"results","added":true}),
                )
                .unwrap(),
            ),
            "merged" => {
                rows[1].entry = None;
                rows[1].merged_into = Some(1);
            }
            "changed ordinal" => rows[1].source_entry = Some(Some(3)),
            "changed id" => {
                rows[1].source_mid = Some("oc-2".into());
                rows[1].mid = "different".into();
            }
            _ => unreachable!(),
        }
        fixture.refuses_unchanged(&req, "session_id_kept:");
    }
}

#[test]
fn kept_session_still_checks_saved_search_positions_against_the_list() {
    let fixture = Fixture::new();
    fixture.context().execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,7,99)",[SOURCE]).unwrap();
    fixture.refuses_unchanged(
        &kept_session(same_id()),
        "ordinal_unmapped: message_fts_rowid_map",
    );
}

#[test]
fn review4_kept_session_refuses_unlisted_id_changes() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let mut req = kept_session(same_id());
    let messages = req.messages.as_mut().unwrap();
    // Neither position starts or ends a summary. Only the search index
    // knows the stored message ids that the list silently changed.
    messages[3].mid = "cc-4".into();
    messages[4].mid = "cc-5".into();
    fixture.refuses_unchanged(
        &req,
        "session_id_kept: stored message id differs at position",
    );
}

#[test]
fn kept_session_accepts_a_rename_known_only_to_the_shared_search_rows() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute_batch(
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
            VALUES (20,'oc-synthetic','oc-4',4,'user','legacy text');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
            VALUES ('oc-synthetic',4,20,4);",
    )
    .unwrap();
    let mut req = kept_session(same_id());
    req.messages.as_mut().unwrap()[3].mid = "cc-4".into();
    let shared = || {
        [
            "message_history_fts",
            "message_fts_rowid_map",
            "message_history_source",
        ]
        .map(|table| {
            rows(
                &conn,
                &format!("SELECT rowid,* FROM {table} ORDER BY rowid"),
                &[],
            )
        })
    };
    let before = shared();
    let reply = fixture
        .run(&req)
        .expect("shared search rows without source metadata do not attest the id");
    assert_eq!(shared(), before);
    assert!(!reply.source_advanced && reply.late_source_rows.is_empty());
}

#[test]
fn harness_only_keeps_search_and_map_rowids_including_a_late_replacement() {
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };
    for late in [false, true] {
        let fixture = Fixture::new();
        let mut conn = fixture.context();
        let entry = |text: &str| {
            Entry::new(
                6,
                "oc-6",
                Role::Assistant,
                3,
                vec![Part::new(
                    "part",
                    PartBody::Text {
                        text: text.to_owned().into(),
                    },
                )],
            )
        };
        conn.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,'opencode2',5,1)",[SOURCE]).unwrap();
        crate::search::messages::index(
            &mut conn,
            "opencode2",
            SOURCE,
            &[entry("old indexed answer")],
        )
        .unwrap();
        crate::search::messages::index(
            &mut conn,
            "opencode2",
            "another-chat",
            &[Entry::new(
                1,
                "other-message",
                Role::User,
                4,
                vec![Part::new(
                    "part",
                    PartBody::Text {
                        text: "unrelated search text".into(),
                    },
                )],
            )],
        )
        .unwrap();
        let req = kept_session(same_id());
        if late {
            CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("renumber/compartments"));
            assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
            crate::search::messages::as_pre_fence_indexer(|| {
                crate::search::messages::index(
                    &mut conn,
                    "opencode2",
                    SOURCE,
                    &[entry("late indexed answer")],
                )
            })
            .unwrap();
        }
        let image = |conn: &Connection| {
            ["message_history_fts", "message_fts_rowid_map"]
                .map(|table| rows(conn, &format!("SELECT rowid,* FROM {table}"), &[]))
        };
        let before = image(&conn);
        let moved = fixture.run(&req).unwrap();
        assert_eq!(image(&conn), before);
        assert!(moved.late_source_rows.is_empty() && !moved.source_advanced);
    }
}

#[test]
fn harness_only_move_pairs_free_numbers_and_removes_displaced_text() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
        (11,?1,'oc-1',1,'user','mapped'),(12,?1,'oc-1',1,'user','displaced'),(13,?1,'oc-2',2,'user','recoverable')", [SOURCE]).unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,1,11)",
        [SOURCE],
    )
    .unwrap();
    conn.execute("INSERT INTO message_history_source(session_id,message_id,message_ordinal,harness,source_version,normalized_content_hash,role,updated_at)
        VALUES (?1,'oc-1',1,'opencode2','','','user',0)", [SOURCE]).unwrap();
    fixture.run(&kept_session(same_id())).unwrap();
    let pairs = conn.prepare("SELECT f.rowid,m.fts_rowid FROM message_history_fts f
        LEFT JOIN message_fts_rowid_map m ON m.session_id=f.session_id AND m.message_ordinal=f.message_ordinal
        WHERE f.session_id=?1 ORDER BY f.rowid").unwrap()
        .query_map([SOURCE], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(pairs, [(11, Some(11)), (13, Some(13))]);
}
