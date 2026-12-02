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
        version,
        i64::from(SCHEMA_VERSION),
        "the newest SHAPES entry must be this build's store version"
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
        i64::from(SCHEMA_VERSION)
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
    let current = i64::from(SCHEMA_VERSION);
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

#[test]
fn describe_formats_write_one_format_per_kind_and_read_from_the_floor() {
    let current = i64::from(SCHEMA_VERSION);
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
            "reads": [format!("mc-agent-data-session/1+context.db/{current}")],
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
