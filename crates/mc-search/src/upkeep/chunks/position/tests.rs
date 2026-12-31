use super::*;
use crate::upkeep::chunks::test_support::database;

fn position(looked: &[(i64, i64)], chats: &[&str]) -> Position {
    Position {
        looked: looked.to_vec(),
        chats: chats.iter().map(|chat| (*chat).to_owned()).collect(),
    }
}

fn put(conn: &Connection, project: &str, model: &str, looked: &[(i64, i64)], chats: &[&str]) {
    position(looked, chats).store(conn, project, model).unwrap();
}

/// The next id is always the highest one not looked at, so the stretches grow
/// down and join, and a newer id starts one of its own.
#[test]
fn stretches_grow_down_and_join() {
    let mut position = Position::default();
    assert_eq!(position.gaps(), [(0, i64::MAX)]);
    for (id, looked) in [
        (90, vec![(90, 90)]),
        (70, vec![(70, 90)]),
        (120, vec![(120, 120), (70, 90)]),
        (100, vec![(100, 120), (70, 90)]),
        (80, vec![(100, 120), (70, 90)]),
        (60, vec![(60, 120)]),
        (130, vec![(130, 130), (60, 120)]),
    ] {
        position.look(id);
        assert_eq!(position.looked, looked, "after {id}");
    }
    assert_eq!(position.gaps(), [(130, i64::MAX), (120, 130), (0, 60)]);
    position.finish();
    assert_eq!(position.looked, [(0, 130)]);
    assert_eq!(position.gaps(), [(130, i64::MAX)]);
}

#[test]
fn the_number_of_stretches_is_bounded_and_the_oldest_go_first() {
    let mut position = Position::default();
    for id in 1..=100 {
        position.look(id * 2);
    }
    assert_eq!(position.looked.len(), STRETCHES);
    assert_eq!(position.looked[0], (200, 200));
}

#[test]
fn a_position_is_read_back_only_for_its_own_model() {
    let (_dir, db) = database();
    db.with_connection(|conn| {
        put(conn, "p", "model", &[(5, 9)], &["chat"]);
        assert_eq!(
            Position::read(conn, "p", "model").unwrap(),
            position(&[(5, 9)], &["chat"])
        );
        assert!(Position::read(conn, "p", "other").unwrap().is_new());
        assert!(Position::read(conn, "q", "model").unwrap().is_new());
        conn.execute("UPDATE schema_migrations_meta SET value = '12'", [])
            .unwrap();
        assert!(Position::read(conn, "p", "model").unwrap().is_new());
    });
}

/// What one of two joined projects has not looked at stays to be looked at.
#[test]
fn a_join_keeps_only_what_both_projects_have_looked_at() {
    let (_dir, db) = database();
    db.with_connection(|conn| {
        put(conn, "from", "m", &[(50, 90), (10, 30)], &["a"]);
        put(conn, "to", "m", &[(70, 100), (20, 60)], &["b"]);
        move_chunk_cursor(conn, "from", "to").unwrap();
        assert_eq!(
            Position::read(conn, "to", "m").unwrap(),
            position(&[(70, 90), (50, 60), (20, 30)], &["a", "b"])
        );
        assert!(stored(conn, "from").unwrap().is_none());
        // Nothing left to move: the target keeps what it has.
        move_chunk_cursor(conn, "from", "to").unwrap();
        assert!(!Position::read(conn, "to", "m").unwrap().is_new());

        // Two models: nobody knows what the target's has not looked at.
        put(conn, "from", "other", &[(1, 9)], &["c"]);
        move_chunk_cursor(conn, "from", "to").unwrap();
        assert!(stored(conn, "to").unwrap().is_none());
        assert!(stored(conn, "from").unwrap().is_none());
    });
}
