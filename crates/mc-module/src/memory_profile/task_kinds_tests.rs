use std::collections::BTreeSet;

use serde_json::json;

use super::*;

fn kinds(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// memory-base brings the user memory review; memory-swe 1.3.1 brings the
/// keeper in place of mapping and verification.
const BUNDLED: [&str; 10] = [
    "classify-memories",
    "compress-cues",
    "curate",
    "curate-workspace",
    "keeper",
    "lift-workspace",
    "maintain-docs",
    "reflect-events",
    "refresh-primers",
    "review-user-memories",
];

#[test]
fn the_bundled_packs_declare_the_keeper_and_not_mapping_or_verification() {
    assert_eq!(bundled_task_kinds(), kinds(&BUNDLED));
}

#[test]
fn a_task_declared_off_is_not_counted() {
    let body = json!({"tasks": [
        {"id": "x:curate", "kind": "curate", "enabled": true},
        {"id": "x:verify", "kind": "verify", "enabled": false},
        {"id": "x:keeper", "kind": "keeper"},
    ]});
    assert_eq!(
        enabled_kinds(&body).collect::<BTreeSet<_>>(),
        kinds(&["curate", "keeper"])
    );
}

#[test]
fn installed_kinds_are_the_bundled_ones_until_an_install_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    assert_eq!(db.with_connection(|conn| recorded(conn)), None);
    assert_eq!(installed_task_kinds(&db), kinds(&BUNDLED));
    // A recorded install adds its kinds; the bundled ones stay, since a
    // project that chose no pack still runs them.
    db.with_connection(|conn| record(conn, &kinds(&["verify", "curate"])))
        .unwrap();
    let mut expected = kinds(&BUNDLED);
    expected.insert("verify".to_owned());
    assert_eq!(installed_task_kinds(&db), expected);
    // The next record replaces the one before.
    db.with_connection(|conn| record(conn, &BTreeSet::new()))
        .unwrap();
    assert_eq!(installed_task_kinds(&db), kinds(&BUNDLED));
}

#[test]
fn an_unreadable_record_falls_back_to_the_bundled_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, 'not json')",
            [RECORD_KEY],
        )
    })
    .unwrap();
    assert_eq!(installed_task_kinds(&db), kinds(&BUNDLED));
}
