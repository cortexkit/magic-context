use super::*;
use crate::context_db::ContextDb;

const KIND: &str = "pi-session";

fn fresh_store() -> (tempfile::TempDir, rusqlite::Connection) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&db).unwrap());
    let conn = rusqlite::Connection::open(&db).unwrap();
    (dir, conn)
}

/// The guard for a migration that touches a carried table: a fresh store's
/// shape must be the newest entry's. When this fails, either write an
/// upgrade step for snapshot rows of the older shape (with a recorded
/// snapshot of that version as its test), or add this build's version with
/// the new digest. The second leaves every archive written before it
/// unrestorable here, and is the product owner's decision.
#[test]
fn a_fresh_store_has_the_shape_of_the_newest_entry() {
    let (_dir, conn) = fresh_store();
    let (version, digest) = *SHAPES.last().unwrap();
    assert_eq!(
        version, WIRE_SCHEMA_VERSION,
        "the newest SHAPES entry must be this build's carried format"
    );
    let found = shape_digest(&conn).unwrap();
    assert_eq!(
        found,
        digest,
        "the tables a move carries changed shape at store version {version}:\n{}",
        shape_text(&conn).unwrap()
    );
}

/// Raising the floor makes every archive written below it unrestorable, so
/// a change to it must be deliberate and visible in review.
#[test]
fn the_floor_is_store_version_113() {
    assert_eq!(
        SHAPES.first().map(|(version, _)| *version),
        Some(113),
        "raising the floor makes older archives unrestorable; only the product owner decides that"
    );
    assert!(
        SHAPES.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "SHAPES lists each version once, oldest first"
    );
    assert!(all_versions_since_floor_are_readable(
        SHAPES,
        WIRE_SCHEMA_VERSION
    ));
}

#[test]
fn the_shape_text_names_every_carried_table_and_how_each_column_moves() {
    let (_dir, conn) = fresh_store();
    let text = shape_text(&conn).unwrap();
    for table in super::super::moved::MOVED {
        assert!(
            text.contains(&format!("table {}\n", table.name)),
            "{}",
            table.name
        );
        for column in table.columns {
            if table.name == "compartments" && column.name == "words_key" {
                assert!(!column.mark.carried());
                assert!(!text.contains("words_key"));
                continue;
            }
            assert!(
                text.contains(&format!("column {}|", column.name)),
                "{}.{}",
                table.name,
                column.name
            );
        }
    }
    assert!(text.contains("|reassigned reservation\n"));
    assert!(text.contains("|carried=true|value\n"));
}

#[test]
fn an_older_version_installs_only_with_the_current_shape() {
    let current = WIRE_SCHEMA_VERSION;
    let same = "same-shape";
    let shapes = [
        (current - 2, "other-shape"),
        (current - 1, same),
        (current, same),
    ];
    assert!(readable_in(&shapes, current));
    assert!(readable_in(&shapes, current - 1));
    assert!(!readable_in(&shapes, current - 2));
    assert!(!readable_in(&shapes, current - 3), "below the floor");
    assert!(!readable_in(&shapes, current + 1), "newer than this build");
    assert!(
        !readable_in(&[(current, same), (current + 1, same)], current + 1),
        "a newer version never installs, whatever its shape"
    );
    assert!(readable_in(&[], current), "its own version always installs");
    assert!(!readable_in(&[(current - 1, same)], current - 1));
}

/// A store at version 113 carries a chat's tables exactly as this build's
/// does, but for the list of numbers that 122 added after them. That is why
/// [`SHAPES`] lists every version before 122 with 113's digest, and why the
/// one upgrade step only has to add no list. When a later migration changes
/// a carried table, this test fails: then either list the new version with
/// its new digest and write a conversion for snapshot rows of the older
/// shape (with a recorded snapshot of that version as its test), or raise
/// the floor, which leaves older archives unrestorable and is the product
/// owner's decision.
#[test]
fn store_122_carries_a_chats_tables_as_store_113_did_and_its_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let at_113 = crate::context_migrations::tests_114::store_at_113(&dir.path().join("113.db"));
    assert_eq!(
        crate::context_db::live_schema_version(&at_113).unwrap(),
        113
    );
    let (_fresh_dir, fresh) = fresh_store();
    let old = shape_text(&at_113).unwrap();
    let now = shape_text(&fresh).unwrap();
    let added = now
        .strip_prefix(&old)
        .unwrap_or_else(|| panic!("a table that 113 carried changed:\n113:\n{old}\nnow:\n{now}"));
    assert!(
        added.starts_with(&format!("table {}\n", crate::moved_numbers::TABLE)),
        "{added}"
    );
    assert_eq!(added.matches("\ntable ").count(), 1, "one table: {added}");
    let digest = shape_digest(&at_113).unwrap();
    assert!(SHAPES
        .iter()
        .all(|(version, listed)| (*version < crate::moved_numbers::SINCE) == (*listed == digest)));
    assert_eq!(
        UPGRADES,
        [(digest.as_str(), shape_digest(&fresh).unwrap().as_str())]
    );
}

#[test]
fn describe_formats_write_one_format_per_kind_and_read_from_the_floor() {
    let current = WIRE_SCHEMA_VERSION;
    let kinds = vec![KIND.to_owned(), "broca-session".to_owned()];
    let declared = formats(&kinds);
    let wire = serde_json::to_value(&declared).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "writes": {
                "broca-session": format!("mc-agent-data-session/1+context.db/{current}"),
                KIND: format!("mc-agent-data-session/1+context.db/{current}"),
            },
            "reads": [
                "mc-agent-data-session/1+context.db/113",
                "mc-agent-data-session/1+context.db/114",
                "mc-agent-data-session/1+context.db/115",
                "mc-agent-data-session/1+context.db/116",
                "mc-agent-data-session/1+context.db/117",
                "mc-agent-data-session/1+context.db/118",
                "mc-agent-data-session/1+context.db/119",
                "mc-agent-data-session/1+context.db/120",
                "mc-agent-data-session/1+context.db/121",
                "mc-agent-data-session/1+context.db/122",
                "mc-agent-data-session/1+context.db/123",
                "mc-agent-data-session/1+context.db/124",
                format!("mc-agent-data-session/1+context.db/{current}"),
            ],
        })
    );

    let _shapes = TestShapes::set(vec![
        (current - 2, "same"),
        (current - 1, "other"),
        (current, "same"),
    ]);
    let declared = serde_json::to_value(formats(&kinds)).unwrap();
    assert_eq!(
        declared["reads"],
        serde_json::json!([format(current - 2), format(current)])
    );
    assert!(readable(current - 2));
    assert!(!readable(current - 1));
}
