use super::*;
use crate::search::messages::as_pre_fence_indexer;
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
fn runner_move_refuses_to_finalize_if_a_search_gap_appeared_after_its_read() {
    use crate::search::background::{test_support::Fake, Background};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let req = request(FORWARD);
    let path = fixture.path("context.db");

    // The move holds the source harness and name, but a search gap is keyed
    // by the bare session ID. Another harness can still claim the unused key.
    runner::AFTER_SEARCH_GAP_READ.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let key = SessionRef::new("other-runner", "pi", SOURCE);
            let client = Arc::new(Fake::default());
            client.entries.lock().unwrap().push(entry(1, "other-1"));
            client.seal(1..=1, "missing");
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let index = Background::new(client.clone(), path.clone(), Arc::default());
                    index.mark(&key, client.mark(None));
                    index.idle(&key).await.unwrap();
                });
            assert_eq!(progress(&Connection::open(path).unwrap(), SOURCE).0, 1);
        }));
    });

    let error = fixture.run(&req).unwrap_err();
    assert!(
        error.contains("move_source_changed: the first unreadable search message"),
        "{error}"
    );
    assert_eq!(fixture.fence("opencode2", SOURCE)["state"], "moving");
}

#[tokio::test]
async fn runner_move_restarts_search_at_the_renumbered_gap_floor() {
    use crate::search::background::{test_support::Fake, Background};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let req = request(FORWARD);
    let key = SessionRef::new(RUNNER, "opencode2", SOURCE);
    let client = Arc::new(Fake::default());
    *client.entries.lock().unwrap() = (1..=6).map(|n| entry(n, &format!("oc-{n}"))).collect();
    client.seal(3..=3, "missing");
    let index = Background::new(client.clone(), fixture.path("context.db"), Arc::default());
    let mut mark = client.mark(None);
    mark.limits.page_entries = Some(2);
    index.mark(&key, mark);
    index.idle(&key).await.unwrap();
    drop(index);

    fixture.run(&req).unwrap();

    // The destination adds message 3 before unreadable source message 3,
    // which is now message 4. Catch-up must start at 4, not 3.
    let (last, dirty, _) = progress(&fixture.context(), &req.session.session);
    assert_eq!((last, dirty), (3, 4));
}

fn setup_window() -> Vec<Entry> {
    vec![entry(6, "cc-d.2"), entry(7, "cc-new")]
}

#[tokio::test]
async fn late_search_rewind_and_dirty_floor_follow_the_move() {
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
    as_pre_fence_indexer(|| forget_from(&mut conn, "opencode2", SOURCE, 3)).unwrap();
    conn.execute(
        "UPDATE message_history_index SET dirty_floor_ordinal=3 WHERE session_id=?1",
        [SOURCE],
    )
    .unwrap();

    assert!(fixture.run(&req).unwrap().source_advanced);
    let (last, dirty, _) = progress(&conn, &req.session.session);
    assert_eq!(last, 5, "the rewind must stop at the destination's cut");
    assert_eq!(dirty, 6, "the late dirty floor must start after the cut");
    let (result, reads) = crate::search::background::index_moved_window(
        &mut conn,
        &req.session,
        setup_window(),
        false,
    )
    .await;
    assert!(!result.unwrap());
    assert_eq!(reads, 0, "Setup must not depend on reading below the cut");
    assert_eq!(progress(&conn, &req.session.session).0, 7);
}

#[test]
fn closing_r29_rewind_below_the_cut_then_the_destination_window() {
    use crate::search::messages::{forget_from, index, watermark};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let mut conn = fixture.context();
    let source = (1..=6)
        .map(|o| entry(o, &format!("oc-{o}")))
        .collect::<Vec<_>>();
    index(&mut conn, "opencode2", SOURCE, &source).unwrap();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    as_pre_fence_indexer(|| forget_from(&mut conn, "opencode2", SOURCE, 3)).unwrap();
    let reply = fixture.run(&req).unwrap();
    let target = &req.session.session;
    assert!(reply.source_advanced);
    assert_eq!(fixture.fence(&req.session.harness, target)["cut"], "cc-d");
    index(&mut conn, &req.session.harness, target, &setup_window()).unwrap();
    assert_eq!(
        watermark(&conn, target).unwrap(),
        7,
        "the destination must index its Setup window without the missing entries below the cut"
    );
}

#[test]
fn a_late_dirty_floor_after_the_cut_and_a_planned_earlier_floor_are_preserved() {
    use crate::search::messages::index;
    for (planned, live, expected) in [(0, 6, 6), (3, 2, 4)] {
        let fixture = Fixture::new();
        let req = request(FORWARD);
        let mut conn = fixture.context();
        let source = (1..=6)
            .map(|o| entry(o, &format!("oc-{o}")))
            .collect::<Vec<_>>();
        index(&mut conn, "opencode2", SOURCE, &source).unwrap();
        let set_floor = |conn: &Connection, floor: i64| {
            conn.execute(
                "UPDATE message_history_index SET dirty_floor_ordinal=?1 WHERE session_id=?2",
                params![floor, SOURCE],
            )
            .unwrap();
        };
        set_floor(&conn, planned);
        CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
        assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
        set_floor(&conn, live);
        fixture.run(&req).unwrap();
        assert_eq!(
            progress(&conn, &req.session.session).1,
            expected,
            "planned floor {planned}, live floor {live}"
        );
    }
}

#[tokio::test]
async fn a_planned_gap_below_the_cut_still_catches_up_when_the_runner_serves_it() {
    use crate::search::messages::{index, watermark};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let mut conn = fixture.context();
    let source = (1..=2)
        .map(|o| entry(o, &format!("oc-{o}")))
        .collect::<Vec<_>>();
    index(&mut conn, "opencode2", SOURCE, &source).unwrap();
    fixture.run(&req).unwrap();
    assert_eq!(watermark(&conn, &req.session.session).unwrap(), 3);
    let (result, reads) = crate::search::background::index_moved_window(
        &mut conn,
        &req.session,
        setup_window(),
        true,
    )
    .await;
    assert!(!result.unwrap());
    assert_eq!(reads, 1);
    assert_eq!(watermark(&conn, &req.session.session).unwrap(), 7);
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
            as_pre_fence_indexer(|| index(&mut conn, "opencode2", SOURCE, &source[planned..]))
                .unwrap();
        } else {
            as_pre_fence_indexer(|| forget_from(&mut conn, "opencode2", SOURCE, (live + 1) as u64))
                .unwrap();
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
    let reply = fixture.run(&req).unwrap();
    assert_eq!(progress(&conn, &req.session.session), (0, 6, 1));
    assert!(
        !reply.source_advanced,
        "no planned search-content write missed"
    );
}

#[tokio::test]
async fn a_chat_first_indexed_during_the_move_reindexes_without_reporting_advancement() {
    use crate::search::messages::{index, watermark};
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let mut conn = fixture.context();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    let source = (1..=6)
        .map(|o| entry(o, &format!("oc-{o}")))
        .collect::<Vec<_>>();
    as_pre_fence_indexer(|| index(&mut conn, "opencode2", SOURCE, &source)).unwrap();
    assert_eq!(watermark(&conn, SOURCE).unwrap(), 6);
    let reply = fixture.run(&req).unwrap();
    assert!(!reply.source_advanced && reply.late_source_rows.is_empty());
    for table in [
        "message_history_fts",
        "message_fts_rowid_map",
        "message_history_source",
    ] {
        assert!(
            rows(
                &conn,
                &format!("SELECT rowid FROM {table} WHERE session_id=?1"),
                &[&SOURCE]
            )
            .is_empty(),
            "late source rows remain in {table}"
        );
    }
    assert_eq!(watermark(&conn, &req.session.session).unwrap(), 0);
    let (result, reads) = crate::search::background::index_moved_window(
        &mut conn,
        &req.session,
        setup_window(),
        true,
    )
    .await;
    assert!(!result.unwrap());
    assert_eq!(reads, 1);
    assert_eq!(watermark(&conn, &req.session.session).unwrap(), 7);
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
    as_pre_fence_indexer(|| index(&mut conn, "opencode2", SOURCE, &source[3..])).unwrap();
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
