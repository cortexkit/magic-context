use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

fn entry(ordinal: u64, mid: &str) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::User,
        ordinal,
        vec![Part::new(
            "text",
            PartBody::Text {
                text: format!("Searchable text for {mid}").into(),
            },
        )],
    )
}

fn progress(conn: &Connection, session: &str) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT last_indexed_ordinal,dirty_floor_ordinal,updated_at FROM message_history_index WHERE session_id=?1",
        [session], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap()
}

#[test]
fn late_search_rewind_and_dirty_floor_follow_the_move() {
    use crate::search::messages::{forget_from, index};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let mut conn = fixture.context();
    let source = (1..=6)
        .map(|ordinal| entry(ordinal, &format!("oc-{ordinal}")))
        .collect::<Vec<_>>();
    index(&mut conn, "opencode2", SOURCE, &source).unwrap();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    forget_from(&mut conn, "opencode2", SOURCE, 3).unwrap();
    conn.execute(
        "UPDATE message_history_index SET dirty_floor_ordinal=3 WHERE session_id=?1",
        [SOURCE],
    )
    .unwrap();

    fixture.run(&req).unwrap();
    let (last, dirty, _) = progress(&conn, &req.session.session);
    // The added result entry belongs to source ordinal 2. Source ordinal 3
    // starts after it, at destination ordinal 4.
    assert_eq!(last, 3, "the planned watermark overwrote the late rewind");
    assert_eq!(dirty, 4, "the late dirty floor was lost");
}

#[test]
fn kept_session_does_not_restore_planned_search_progress() {
    use crate::search::messages::{forget_from, index};
    for (planned, live) in [(4, 6), (6, 4)] {
        let fixture = Fixture::new();
        let mut req = same_id();
        req.session.session = SOURCE.into();
        let mut conn = fixture.context();
        let source = (1..=6)
            .map(|ordinal| entry(ordinal, &format!("oc-{ordinal}")))
            .collect::<Vec<_>>();
        index(&mut conn, "opencode2", SOURCE, &source[..planned]).unwrap();
        CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
        assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
        if planned < live {
            index(&mut conn, "opencode2", SOURCE, &source[planned..]).unwrap();
        } else {
            forget_from(&mut conn, "opencode2", SOURCE, (live + 1) as u64).unwrap();
            conn.execute(
                "UPDATE message_history_index SET dirty_floor_ordinal=5 WHERE session_id=?1",
                [SOURCE],
            )
            .unwrap();
        }
        let at_start = progress(&conn, SOURCE);
        assert_eq!(at_start.0, live as i64);
        let search = |conn: &Connection| {
            ["message_history_fts", "message_fts_rowid_map"].map(|table| {
                rows(
                    conn,
                    &format!("SELECT rowid,* FROM {table} ORDER BY rowid"),
                    &[],
                )
            })
        };
        let before = search(&conn);
        fixture.run(&req).unwrap();
        assert_eq!(
            progress(&conn, SOURCE),
            at_start,
            "the kept search key's live progress was changed"
        );
        assert_eq!(search(&conn), before);
    }
}

#[test]
fn a_dirty_floor_can_create_the_first_progress_row_after_planning() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let conn = fixture.context();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    conn.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at) VALUES (?1,'opencode2',0,3,1)", [SOURCE]).unwrap();
    fixture.run(&req).unwrap();
    assert_eq!(progress(&conn, &req.session.session), (0, 4, 1));
}

#[test]
fn late_search_advance_is_cleaned_before_destination_indexes_the_tail() {
    use crate::search::messages::{index, watermark};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let mut conn = fixture.context();
    let source = (1..=6)
        .map(|ordinal| entry(ordinal, &format!("oc-{ordinal}")))
        .collect::<Vec<_>>();
    index(&mut conn, "opencode2", SOURCE, &source[..4]).unwrap();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    index(&mut conn, "opencode2", SOURCE, &source[3..]).unwrap();
    assert_eq!(watermark(&conn, SOURCE).unwrap(), 6);

    fixture.run(&req).unwrap();
    let target = &req.session.session;
    assert_eq!(watermark(&conn, target).unwrap(), 5);
    let counts = |conn: &Connection, session: &str, ordinal: i64| {
        ["message_history_fts", "message_fts_rowid_map"].map(|table| {
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id=?1 AND message_ordinal=?2"),
                params![session, ordinal],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
    };
    assert_eq!(counts(&conn, SOURCE, 6), [0, 0]);
    assert_eq!(counts(&conn, target, 6), [0, 0]);
    index(
        &mut conn,
        &req.session.harness,
        target,
        &[entry(6, "cc-d.2")],
    )
    .unwrap();
    assert_eq!(watermark(&conn, target).unwrap(), 6);
    assert_eq!(counts(&conn, target, 6), [1, 1], "tail indexed twice");
}
