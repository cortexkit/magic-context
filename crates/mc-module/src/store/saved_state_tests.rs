//! A saved state is read, missing, unreadable for now, or damaged for good,
//! and only a missing one may be answered as nothing.

use super::*;
use crate::session::wrapup::Target;

const LONG: usize = 5_000;

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
}

fn key(session: &str) -> SessionRef {
    SessionRef::new("runner", "pi", session)
}

/// A chat with a queued removal, a pending manual summary, and a history head
/// whose text is long enough to be stored apart.
fn state() -> Durable {
    Durable {
        version: 9,
        newest_applied: 8,
        cut: Some(40),
        queued: [("m50".to_owned(), "p".to_owned())].into(),
        wrapup_target: Some(Target {
            until: 60,
            last_mid: "m59".into(),
            switch: false,
        }),
        baseline: Some(Arc::new(Baseline {
            m0: "h".repeat(LONG).into(),
            through_sequence: 3,
            ..Default::default()
        })),
        ..Default::default()
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store.save(&key("s1"), &state()).unwrap();
        Self { dir, store }
    }

    /// Change the file behind the store's back, as a failing disk or another
    /// build would.
    fn sql(&self, sql: &str) {
        Connection::open(self.dir.path().join("sessions.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn set(&self, member: &str, json: &str) {
        self.sql(&format!(
            "UPDATE sessions SET state = json_set(state, '$.{member}', json('{json}'))"
        ));
    }

    fn one<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.store
            .lock()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    fn copies(&self) -> i64 {
        if self.objects("%unreadable%").is_empty() {
            return 0;
        }
        self.one("SELECT count(*) FROM unreadable_states WHERE item = 'state'")
    }

    /// The store's tables and indexes with a name like `pattern`.
    fn objects(&self, pattern: &str) -> Vec<String> {
        self.store
            .lock()
            .prepare(
                "SELECT name FROM sqlite_schema
                  WHERE name LIKE ?1 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map([pattern], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn restored(&self) -> Option<Durable> {
        self.store.restore_state(&key("s1")).unwrap()
    }
}

#[test]
fn only_a_chat_without_a_row_has_no_state() {
    let f = Fixture::new();
    assert_eq!(f.store.read_state(&key("s1")).unwrap(), Some(state()));
    assert_eq!(f.restored(), Some(state()));
    assert_eq!(f.store.read_state(&key("other")).unwrap(), None);
    assert_eq!(f.store.restore_state(&key("other")).unwrap(), None);
    assert!(!f.store.may_have_state(&key("other")));
    assert_eq!(f.copies(), 0);
}

/// The build before this one deletes no chat of a retired agent from a store
/// with a table it does not know. Going back to it must stay possible, so a
/// store no damaged row was found in has exactly the tables that build makes.
#[test]
fn a_store_without_a_damaged_row_has_the_tables_of_the_build_before() {
    let f = Fixture::new();
    f.restored();
    drop(Store::open(&f.dir.path().join("sessions.db")).unwrap());
    let tables: Vec<String> = f
        .store
        .lock()
        .prepare(
            "SELECT name FROM sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        tables,
        [
            "app_read_headers",
            "app_read_message_index",
            "app_read_messages",
            "head_murals",
            "memory_contexts",
            "owner_command_answers",
            "sessions",
            "state_text_refs",
            "state_texts",
            "view_decisions",
        ]
    );
    assert!(f.objects("%unreadable%").is_empty(), "no index either");

    f.sql("UPDATE sessions SET state = 'not JSON'");
    assert_eq!(f.restored(), None);
    assert_eq!(
        f.objects("%unreadable%"),
        ["unreadable_states", "unreadable_states_chat"]
    );
    // This build knows the table, so it goes on deleting retired chats.
    assert!(f.store.unknown_tables().unwrap().is_empty());
}

#[test]
fn a_store_that_cannot_answer_is_neither_empty_nor_damaged() {
    for table in ["sessions", "state_texts"] {
        let f = Fixture::new();
        f.sql(&format!("ALTER TABLE {table} RENAME TO hidden"));
        assert!(
            matches!(f.store.read_state(&key("s1")), Err(LoadError::Unread(_))),
            "{table}"
        );
        f.store.peek_state(&key("s1")).unwrap_err();
        f.store.restore_state(&key("s1")).unwrap_err();
        assert!(f.store.may_have_state(&key("s1")));
        f.sql(&format!("ALTER TABLE hidden RENAME TO {table}"));
        assert_eq!(f.restored(), Some(state()), "{table}");
        assert_eq!(f.copies(), 0, "{table}: nothing was set aside");
    }
}

#[test]
fn only_a_damaged_file_is_known_to_stay_unreadable() {
    let fault = |code| {
        let error = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(store_failed(&error), "{code}: not a fault of the row");
        StoreFault::from(error)
    };
    // SQLITE_CORRUPT, one of its extended codes, and SQLITE_NOTADB.
    for code in [11, 267, 26] {
        assert!(fault(code).damaged, "{code}");
    }
    // Busy, locked, out of memory, read-only, I/O, full.
    for code in [5, 6, 7, 8, 10, 13] {
        assert!(!fault(code).damaged, "{code}");
    }
}

#[test]
fn a_locked_store_is_read_again_later() {
    let f = Fixture::new();
    f.sql("UPDATE sessions SET state = 'not JSON'");
    let writer = Connection::open(f.dir.path().join("sessions.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.store
        .restore_state(&key("s1"))
        .expect_err("the row can't be copied while another writer holds the store");
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(f.one::<String>("SELECT state FROM sessions"), "not JSON");
    assert_eq!(f.restored(), None);
    assert_eq!(f.copies(), 1);
}

#[test]
fn a_row_that_is_no_state_is_kept_byte_for_byte_and_named_once() {
    let damaged: [(&str, &[u8]); 4] = [
        ("'{\"queued\": [[\"m50\"'", b"{\"queued\": [[\"m50\""),
        ("'[]'", b"[]"),
        ("x'fffe00'", &[0xff, 0xfe, 0]),
        ("CAST(x'22ff22' AS TEXT)", &[0x22, 0xff, 0x22]),
    ];
    for (stored, bytes) in damaged {
        let f = Fixture::new();
        f.store.save(&key("s2"), &state()).unwrap();
        f.sql(&format!(
            "UPDATE sessions SET state = {stored} WHERE session = 's1'"
        ));
        assert!(matches!(
            f.store.read_state(&key("s1")),
            Err(LoadError::Undecodable(_))
        ));
        assert_eq!(f.copies(), 0, "reading alone sets nothing aside");
        let ((), log) = crate::test_log::logged(|| {
            assert_eq!(f.restored(), None);
            assert_eq!(f.restored(), None);
        });
        assert_eq!(log.matches("can't be decoded").count(), 1, "{log}");
        assert!(log.contains("session=s1"), "{log}");
        assert!(log.contains("members=state"), "{log}");
        assert_eq!(
            f.one::<Vec<u8>>(
                "SELECT CAST(content AS BLOB) FROM unreadable_states WHERE item = 'state'"
            ),
            bytes
        );
        assert_eq!(f.copies(), 1);
        assert_eq!(
            f.one::<String>("SELECT content FROM unreadable_states WHERE item <> 'state'"),
            "h".repeat(LONG),
            "the text the row refers to is kept with it"
        );
        assert_eq!(f.store.read_state(&key("s1")).unwrap(), None);
        assert_eq!(f.store.read_state(&key("s2")).unwrap(), Some(state()));
    }
}

#[test]
fn a_member_that_cannot_be_decoded_costs_only_itself() {
    let f = Fixture::new();
    f.set("wrapup_target", "\"of another shape\"");
    let before: String = f.one("SELECT state FROM sessions");
    let left = Durable {
        wrapup_target: None,
        marker_possible: true,
        ..state()
    };
    assert_eq!(f.store.peek_state(&key("s1")).unwrap(), Some(left.clone()));
    let (restored, log) = crate::test_log::logged(|| f.restored());
    assert_eq!(restored, Some(left.clone()));
    assert!(log.contains("members=wrapup_target"), "{log}");
    assert!(
        !log.contains("of another shape"),
        "no stored text is logged"
    );
    assert_eq!(f.store.read_state(&key("s1")).unwrap(), Some(left));
    assert_eq!(
        f.one::<String>("SELECT content FROM unreadable_states WHERE item = 'state'"),
        before
    );
    assert!(f
        .one::<String>("SELECT reason FROM unreadable_states WHERE item = 'state'")
        .starts_with("wrapup_target: "));
}

/// A cut and a baseline beside a version that starts again at 0 would let the
/// next view leave out every edit the runner's view has.
#[test]
fn members_that_describe_the_view_are_lost_together() {
    let without_view = Durable {
        version: 0,
        newest_applied: 0,
        cut: None,
        baseline: None,
        marker_possible: true,
        ..state()
    };
    for damage in [
        "UPDATE sessions SET state = json_set(state, '$.cut', 'forty')",
        "UPDATE sessions SET state = json_set(state, '$.version', json('null'))",
        "UPDATE sessions SET state = json_remove(state, '$.version')",
        "DELETE FROM state_texts",
        "UPDATE state_texts SET text = x'ff'",
    ] {
        let f = Fixture::new();
        f.sql(damage);
        assert_eq!(f.restored(), Some(without_view.clone()), "{damage}");
        assert_eq!(f.copies(), 1, "{damage}");
    }
}

#[test]
fn the_kept_copy_outlives_later_saves_and_goes_with_the_chat() {
    let f = Fixture::new();
    f.sql("UPDATE sessions SET state = 'not JSON'");
    f.restored();
    let next = Durable {
        version: 1,
        ..Default::default()
    };
    f.store.save(&key("s1"), &next).unwrap();
    assert_eq!(f.one::<i64>("SELECT count(*) FROM state_texts"), 0);
    assert_eq!(f.one::<i64>("SELECT count(*) FROM unreadable_states"), 2);
    f.store.clear_session(&key("s1")).unwrap();
    assert_eq!(f.one::<i64>("SELECT count(*) FROM unreadable_states"), 0);
}

/// The store remembers the last state it saved, and which texts it wrote, so
/// it need not write them again. Neither is true any more.
#[test]
fn the_same_state_is_written_again_after_its_row_was_set_aside() {
    for damage in [
        "UPDATE sessions SET state = 'not JSON'",
        "DELETE FROM state_texts",
    ] {
        let f = Fixture::new();
        f.sql(damage);
        f.restored();
        f.store.save(&key("s1"), &state()).unwrap();
        assert_eq!(
            f.store.read_state(&key("s1")).unwrap(),
            Some(state()),
            "{damage}"
        );
    }
}

#[test]
fn a_chat_a_move_holds_is_not_changed() {
    let f = Fixture::new();
    f.sql("UPDATE sessions SET state = 'not JSON'");
    f.store.set_save_fence(Box::new(|_| false));
    let error = f.store.restore_state(&key("s1")).unwrap_err();
    assert!(error.why.starts_with(SAVE_FENCED), "{error}");
    assert_eq!(f.copies(), 0);
}

#[test]
fn one_damaged_row_does_not_hide_the_other_chats_wrap_ups() {
    let f = Fixture::new();
    let waiting = Durable {
        wrapup_retry: Some(Default::default()),
        ..state()
    };
    f.store.save(&key("s2"), &waiting).unwrap();
    f.sql("UPDATE sessions SET state = 'not JSON' WHERE session = 's1'");
    assert_eq!(
        Store::saved_wrapups(&f.dir.path().join("sessions.db")).unwrap(),
        [key("s2")]
    );
    // A stop is asked before the row was looked at: it must reach the worker.
    assert!(f.store.may_have_wrapup_target(&key("s1")));
}
