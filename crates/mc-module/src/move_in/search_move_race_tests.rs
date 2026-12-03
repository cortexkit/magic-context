use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

fn message(ordinal: u64, mid: &str, text: &str) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::User,
        3,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: text.to_owned().into(),
            },
        )],
    )
}

fn index(conn: &mut Connection, session: &str, ordinal: u64, mid: &str, text: &str) {
    crate::search::messages::index(conn, "opencode2", session, &[message(ordinal, mid, text)])
        .unwrap();
}

fn watermark(conn: &Connection, ordinal: i64) {
    conn.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,'opencode2',?2,1)
        ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal=excluded.last_indexed_ordinal",params![SOURCE,ordinal]).unwrap();
}

fn run_to_start(fixture: &Fixture, req: &MoveRequest) {
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(req).unwrap_err().starts_with(MOVE_INCOMPLETE));
}

#[test]
fn review3_rowid_reuse_reaches_another_chat() {
    assert_reused_row_is_not_written(5, "oc-5", false);
}

#[test]
fn survivor_rowid_reuse_cannot_overwrite_another_chat_or_attach_its_map() {
    assert_reused_row_is_not_written(6, "oc-6", true);
}

fn assert_reused_row_is_not_written(ordinal: u64, mid: &str, survivor: bool) {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let mut conn = fixture.context();
    watermark(&conn, 5);
    if survivor {
        index(&mut conn, SOURCE, 6, mid, "newest reply");
    }
    let freed: i64 = conn
        .query_row(
            "SELECT rowid FROM message_history_fts WHERE session_id=?1 AND message_id=?2",
            params![SOURCE, mid],
            |row| row.get(0),
        )
        .unwrap();
    let req = request(FORWARD);
    run_to_start(&fixture, &req);
    index(&mut conn, SOURCE, ordinal, mid, "");
    // The vanished row was the highest FTS rowid, so the first entry of
    // the other chat takes that rowid and the second advances past it.
    index(&mut conn, "another-chat", 1, "z-1", "zebra one");
    index(&mut conn, "another-chat", 2, "z-2", "zebra two");
    let reused:i64=conn.query_row("SELECT rowid FROM message_history_fts WHERE session_id='another-chat' AND message_id='z-1'",[], |row| row.get(0)).unwrap();
    assert_eq!(reused, freed);
    let image = |conn: &Connection| {
        [
            "message_history_fts",
            "message_fts_rowid_map",
            "message_history_source",
        ]
        .map(|table| {
            rows(
                conn,
                &format!("SELECT rowid,* FROM {table} WHERE session_id='another-chat'"),
                &[],
            )
        })
    };
    let before = image(&conn);
    fixture.run(&req).unwrap();
    assert_eq!(image(&conn), before);
    let dangling: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_fts_rowid_map m
        LEFT JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id
        WHERE m.session_id='cc-synthetic' AND f.rowid IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        dangling, 0,
        "a destination map must not point at another chat's FTS row"
    );
}
